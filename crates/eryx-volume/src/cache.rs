//! A local copy of objects.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use sha2::{Digest, Sha256};

use crate::objects::{Hash, write_atomic};

/// What a cached object's file is called: its hash, or for a
/// [scope](Cache::scope)'s, a hash of the scope and it.
type Name = [u8; 32];

/// A local, bounded cache of objects in a directory.
///
/// It can be deleted at any time: everything in it is a copy. It can't serve
/// the wrong bytes, since what it reads is checked against the hash asked
/// for. Its files are named by hash, so nothing in it has a name a sandbox
/// chose.
///
/// A cache holds whatever was put in it, for whoever asks by hash. Where one
/// tenant must not get another's objects from it, or learn from how fast a
/// read is that another holds the same bytes, give each a
/// [`scope`](Self::scope).
#[derive(Debug)]
pub struct Cache {
    shared: Arc<Shared>,
    /// What tells this view's objects from every other's.
    scope: Option<[u8; 32]>,
}

/// The directory, and what is known to be in it.
#[derive(Debug)]
struct Shared {
    dir: PathBuf,
    max_bytes: u64,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    /// Size and age of each object known to be in the directory.
    entries: HashMap<Name, (u64, u64)>,
    /// The same objects by age, oldest first.
    by_age: BTreeMap<u64, Name>,
    used: u64,
    clock: u64,
}

impl State {
    /// Note that `name` (of `size` bytes) is in the directory and was just
    /// used.
    fn touch(&mut self, name: Name, size: u64) {
        self.clock += 1;
        match self.entries.insert(name, (size, self.clock)) {
            Some((old_size, old_age)) => {
                self.by_age.remove(&old_age);
                self.used = self.used - old_size + size;
            }
            None => self.used += size,
        }
        self.by_age.insert(self.clock, name);
    }

    fn forget(&mut self, name: &Name) {
        if let Some((size, age)) = self.entries.remove(name) {
            self.by_age.remove(&age);
            self.used -= size;
        }
    }

    /// Forget the least recently used objects until what is left fits in
    /// `max_bytes`, and return them for their files to be removed.
    fn evict(&mut self, max_bytes: u64) -> Vec<Name> {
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
            let Some(name) = entry.file_name().to_str().and_then(parse_name) else {
                continue;
            };
            let Ok(meta) = entry.metadata() else { continue };
            let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            found.push((modified, name, meta.len()));
        }
        found.sort();
        let mut state = State::default();
        for (_, name, size) in found {
            state.touch(name, size);
        }
        for name in state.evict(max_bytes) {
            let _ = std::fs::remove_file(dir.join(hex::encode(name)));
        }
        Ok(Self {
            shared: Arc::new(Shared {
                dir,
                max_bytes,
                state: Mutex::new(state),
            }),
            scope: None,
        })
    }

    /// A view of this cache for `key`: the same directory and the same
    /// bound, but it finds only what a view for the same key put there.
    ///
    /// Views for different keys share nothing, not even the fact that both
    /// hold the same bytes: an object's file is named by a hash of the key
    /// and the object's own. The key is the caller's: a tenant, a volume.
    #[must_use]
    pub fn scope(&self, key: &[u8]) -> Self {
        Self {
            shared: self.shared.clone(),
            scope: Some(Sha256::digest(key).into()),
        }
    }

    /// What the object's file is called in this view.
    fn name(&self, hash: &Hash) -> Name {
        match &self.scope {
            None => *hash,
            Some(scope) => Sha256::new()
                .chain_update(scope)
                .chain_update(hash)
                .finalize()
                .into(),
        }
    }

    /// The object, only if the bytes on disk still hash to `hash`. A file
    /// that doesn't (corrupt or cut short) is removed and counts as a miss.
    pub async fn get(&self, hash: &Hash) -> Option<Bytes> {
        let name = self.name(hash);
        let path = self.shared.dir.join(hex::encode(name));
        let data = tokio::fs::read(&path).await.ok()?;
        if crate::objects::hash(&data) != *hash {
            self.state().forget(&name);
            let _ = tokio::fs::remove_file(&path).await;
            return None;
        }
        self.state().touch(name, data.len() as u64);
        Some(data.into())
    }

    /// Keep a copy of `data`, whose hash is `hash`. Best effort: a failure to
    /// write is not reported, since the cache is only a copy.
    pub async fn insert(&self, hash: &Hash, data: &[u8]) {
        debug_assert_eq!(crate::objects::hash(data), *hash);
        let name = self.name(hash);
        if self.state().entries.contains_key(&name) {
            return;
        }
        if write_atomic(&self.shared.dir.join(hex::encode(name)), data)
            .await
            .is_err()
        {
            return;
        }
        let gone = {
            let mut state = self.state();
            state.touch(name, data.len() as u64);
            state.evict(self.shared.max_bytes)
        };
        for name in gone {
            let _ = tokio::fs::remove_file(self.shared.dir.join(hex::encode(name))).await;
        }
    }

    /// Whether the cache believes it holds the object, without reading it.
    #[must_use]
    pub fn contains(&self, hash: &Hash) -> bool {
        self.state().entries.contains_key(&self.name(hash))
    }

    /// Bytes the cache holds, in every view of it.
    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        self.state().used
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        // Every update leaves the bookkeeping consistent before it can panic,
        // and a wrong count only makes eviction early or late.
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A cache file's name, if it is one: 32 bytes in lowercase hex.
fn parse_name(name: &str) -> Option<Name> {
    let mut out = Name::default();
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

    /// Two tenants with the same bytes share one directory and one bound,
    /// and nothing else.
    #[tokio::test]
    async fn scopes_share_the_bound_and_not_the_objects() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path(), 25).unwrap();
        let (one, two) = (cache.scope(b"tenant 1"), cache.scope(b"tenant 2"));
        let data = vec![7u8; 10];
        let h = hash(&data);

        one.insert(&h, &data).await;
        assert!(one.contains(&h));
        assert_eq!(one.get(&h).await.unwrap(), &data[..]);
        // The other tenant has no such object, nor has the cache itself,
        // and no file is named by the object's hash.
        assert!(!two.contains(&h) && two.get(&h).await.is_none());
        assert!(!cache.contains(&h) && cache.get(&h).await.is_none());
        assert!(!dir.path().join(hex::encode(h)).exists());

        // Its own copy is another file, counted against the same bound.
        two.insert(&h, &data).await;
        assert_eq!(cache.used_bytes(), 20);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        // One more is one too many: the least recently used goes, whoever's.
        assert!(one.get(&h).await.is_some());
        let other = vec![8u8; 10];
        two.insert(&hash(&other), &other).await;
        assert!(one.contains(&h) && !two.contains(&h));
        assert_eq!(cache.used_bytes(), 20);

        // The same key finds the same objects, in a cache opened again too.
        assert!(cache.scope(b"tenant 1").get(&h).await.is_some());
        drop((one, two, cache));
        let cache = Cache::new(dir.path(), 25).unwrap();
        assert_eq!(cache.scope(b"tenant 1").get(&h).await.unwrap(), &data[..]);
        assert!(cache.scope(b"tenant 3").get(&h).await.is_none());
    }
}
