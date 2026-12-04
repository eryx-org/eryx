//! A local copy of objects.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;

use bytes::Bytes;

use crate::objects::{Hash, write_atomic};

/// A local, bounded cache of objects in a directory.
///
/// It can be deleted at any time: everything in it is a copy. It can't serve
/// the wrong bytes, since what it reads is checked against the hash asked
/// for. Its files are named by hash, so nothing in it has a name a sandbox
/// chose. Give each tenant its own directory if one must not learn, from how
/// fast a write is, that another already stored the same bytes.
#[derive(Debug)]
pub struct Cache {
    dir: PathBuf,
    max_bytes: u64,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    /// Size and age of each object known to be in the directory.
    entries: HashMap<Hash, (u64, u64)>,
    /// The same objects by age, oldest first.
    by_age: BTreeMap<u64, Hash>,
    used: u64,
    clock: u64,
}

impl State {
    /// Note that `hash` (of `size` bytes) is in the directory and was just
    /// used.
    fn touch(&mut self, hash: Hash, size: u64) {
        self.clock += 1;
        match self.entries.insert(hash, (size, self.clock)) {
            Some((old_size, old_age)) => {
                self.by_age.remove(&old_age);
                self.used = self.used - old_size + size;
            }
            None => self.used += size,
        }
        self.by_age.insert(self.clock, hash);
    }

    fn forget(&mut self, hash: &Hash) {
        if let Some((size, age)) = self.entries.remove(hash) {
            self.by_age.remove(&age);
            self.used -= size;
        }
    }

    /// Forget the least recently used objects until what is left fits in
    /// `max_bytes`, and return them for their files to be removed.
    fn evict(&mut self, max_bytes: u64) -> Vec<Hash> {
        let mut gone = Vec::new();
        while self.used > max_bytes {
            let Some((_, oldest)) = self.by_age.pop_first() else {
                break;
            };
            if let Some((size, _)) = self.entries.remove(&oldest) {
                self.used -= size;
            }
            gone.push(oldest);
        }
        gone
    }
}

impl Cache {
    /// A cache in `dir` holding at most `max_bytes`. The directory is created
    /// if it doesn't exist, and what is already in it is kept, oldest first
    /// out.
    ///
    /// # Errors
    ///
    /// If the directory can't be created or read.
    pub fn new(dir: impl Into<PathBuf>, max_bytes: u64) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let Some(hash) = entry.file_name().to_str().and_then(parse_name) else {
                continue;
            };
            let Ok(meta) = entry.metadata() else { continue };
            let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            found.push((modified, hash, meta.len()));
        }
        found.sort();
        let mut state = State::default();
        for (_, hash, size) in found {
            state.touch(hash, size);
        }
        for hash in state.evict(max_bytes) {
            let _ = std::fs::remove_file(dir.join(hex::encode(hash)));
        }
        Ok(Self {
            dir,
            max_bytes,
            state: Mutex::new(state),
        })
    }

    /// The object, only if the bytes on disk still hash to `hash`. A file
    /// that doesn't (corrupt or cut short) is removed and counts as a miss.
    pub async fn get(&self, hash: &Hash) -> Option<Bytes> {
        let path = self.dir.join(hex::encode(hash));
        let data = tokio::fs::read(&path).await.ok()?;
        if crate::objects::hash(&data) != *hash {
            self.state().forget(hash);
            let _ = tokio::fs::remove_file(&path).await;
            return None;
        }
        self.state().touch(*hash, data.len() as u64);
        Some(data.into())
    }

    /// Keep a copy of `data`, whose hash is `hash`. Best effort: a failure to
    /// write is not reported, since the cache is only a copy.
    pub async fn insert(&self, hash: &Hash, data: &[u8]) {
        debug_assert_eq!(crate::objects::hash(data), *hash);
        if self.state().entries.contains_key(hash) {
            return;
        }
        if write_atomic(&self.dir.join(hex::encode(hash)), data)
            .await
            .is_err()
        {
            return;
        }
        let gone = {
            let mut state = self.state();
            state.touch(*hash, data.len() as u64);
            state.evict(self.max_bytes)
        };
        for hash in gone {
            let _ = tokio::fs::remove_file(self.dir.join(hex::encode(hash))).await;
        }
    }

    /// Whether the cache believes it holds the object, without reading it.
    #[must_use]
    pub fn contains(&self, hash: &Hash) -> bool {
        self.state().entries.contains_key(hash)
    }

    /// Bytes the cache holds.
    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        self.state().used
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        // Every update leaves the bookkeeping consistent before it can panic,
        // and a wrong count only makes eviction early or late.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The hash a cache file's name stands for, if it is one.
fn parse_name(name: &str) -> Option<Hash> {
    let mut out = Hash::default();
    (name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| hex::decode_to_slice(name, &mut out).ok())
        .flatten()
        .map(|()| out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::objects::hash;

    #[tokio::test]
    async fn serves_what_it_was_given_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path(), 1 << 20).unwrap();
        let data = b"chunk bytes".to_vec();
        let h = hash(&data);

        assert!(cache.get(&h).await.is_none());
        cache.insert(&h, &data).await;
        assert_eq!(cache.get(&h).await.unwrap(), &data[..]);
        assert_eq!(cache.used_bytes(), data.len() as u64);
    }

    #[tokio::test]
    async fn refuses_a_file_that_no_longer_matches_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path(), 1 << 20).unwrap();
        let data = b"chunk bytes".to_vec();
        let h = hash(&data);
        cache.insert(&h, &data).await;
        let path = dir.path().join(hex::encode(h));

        // Altered in place: a miss, and the file is gone.
        std::fs::write(&path, b"chunk bytez").unwrap();
        assert!(cache.get(&h).await.is_none());
        assert!(!path.exists());
        assert_eq!(cache.used_bytes(), 0);

        // Cut short: the same.
        cache.insert(&h, &data).await;
        std::fs::write(&path, &data[..4]).unwrap();
        assert!(cache.get(&h).await.is_none());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn evicts_the_least_recently_used() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path(), 25).unwrap();
        let objects: Vec<Vec<u8>> = (0..3u8).map(|i| vec![i; 10]).collect();
        let hashes: Vec<Hash> = objects.iter().map(|o| hash(o)).collect();

        cache.insert(&hashes[0], &objects[0]).await;
        cache.insert(&hashes[1], &objects[1]).await;
        // Using the first makes the second the oldest.
        assert!(cache.get(&hashes[0]).await.is_some());
        cache.insert(&hashes[2], &objects[2]).await;

        assert!(cache.get(&hashes[1]).await.is_none());
        assert!(cache.get(&hashes[0]).await.is_some());
        assert!(cache.get(&hashes[2]).await.is_some());
        assert_eq!(cache.used_bytes(), 20);
    }

    #[tokio::test]
    async fn keeps_what_a_directory_already_holds() {
        let dir = tempfile::tempdir().unwrap();
        let data = b"kept across restarts".to_vec();
        let h = hash(&data);
        Cache::new(dir.path(), 1 << 20)
            .unwrap()
            .insert(&h, &data)
            .await;
        std::fs::write(dir.path().join("not-an-object"), b"x").unwrap();

        let cache = Cache::new(dir.path(), 1 << 20).unwrap();
        assert_eq!(cache.used_bytes(), data.len() as u64);
        assert_eq!(cache.get(&h).await.unwrap(), &data[..]);

        // Reopened smaller than what it holds, it drops it.
        drop(cache);
        let cache = Cache::new(dir.path(), 4).unwrap();
        assert_eq!(cache.used_bytes(), 0);
        assert!(cache.get(&h).await.is_none());
    }
}
