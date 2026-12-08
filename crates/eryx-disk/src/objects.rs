//! Where a disk's bytes are kept: objects under the SHA-256 of their bytes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use sha2::{Digest, Sha256};

/// The SHA-256 of an object's bytes, which is also its name.
pub type Hash = [u8; 32];

/// The hash that stands for "no chunk here" in a manifest.
pub(crate) const HOLE: Hash = [0; 32];

/// The SHA-256 of `data`.
pub(crate) fn hash(data: &[u8]) -> Hash {
    Sha256::digest(data).into()
}

/// Why an object could not be fetched or stored. Never carries an object's
/// contents.
#[derive(Debug, thiserror::Error)]
pub enum ObjectError {
    /// The store has no object of that hash.
    #[error("no such object")]
    NotFound,
    /// The store failed; the message says how.
    #[error("object store: {0}")]
    Failed(String),
}

/// What a batch of objects is about to be used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Access {
    /// They will be fetched.
    Get,
    /// They will be stored.
    Put,
}

/// An object that is about to be fetched or stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectRef {
    /// The SHA-256 of its bytes, which is also its name.
    pub hash: Hash,
    /// How many bytes it holds, for one about to be stored. Zero for one
    /// about to be fetched: only the store knows how long that is.
    pub len: u64,
}

impl ObjectRef {
    /// An object about to be fetched.
    #[must_use]
    pub fn to_get(hash: Hash) -> Self {
        Self { hash, len: 0 }
    }

    /// An object about to be stored, with these bytes.
    #[must_use]
    pub fn to_put(hash: Hash, data: &[u8]) -> Self {
        Self {
            hash,
            len: data.len() as u64,
        }
    }
}

/// Bytes under their SHA-256. An object never changes once stored.
///
/// Callers check what `get` returns against the hash, so a store that hands
/// out the wrong bytes is detected, not trusted.
#[async_trait::async_trait]
pub trait ObjectStore: Send + Sync + 'static {
    /// The object whose hash is `hash`.
    async fn get(&self, hash: &Hash) -> Result<Bytes, ObjectError>;

    /// Store `data`, whose hash is `hash`.
    async fn put(&self, hash: &Hash, data: Bytes) -> Result<(), ObjectError>;

    /// These objects are about to be fetched or stored.
    ///
    /// A store that does better with a batch than one object at a time
    /// learns of it here. The default, and every store in this crate, does
    /// nothing.
    async fn prepare(&self, _access: Access, _objects: &[ObjectRef]) -> Result<(), ObjectError> {
        Ok(())
    }
}

/// Objects in memory, for tests. Counts what is asked of it.
#[derive(Debug, Default)]
pub struct MemoryObjects {
    objects: Mutex<HashMap<Hash, Bytes>>,
    gets: AtomicU64,
    puts: AtomicU64,
    prepares: AtomicU64,
}

impl MemoryObjects {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many objects were fetched.
    #[must_use]
    pub fn gets(&self) -> u64 {
        self.gets.load(Ordering::Relaxed)
    }

    /// How many objects were stored, counting ones already there.
    #[must_use]
    pub fn puts(&self) -> u64 {
        self.puts.load(Ordering::Relaxed)
    }

    /// How many batches were announced with [`ObjectStore::prepare`].
    #[must_use]
    pub fn prepares(&self) -> u64 {
        self.prepares.load(Ordering::Relaxed)
    }

    /// How many objects the store holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether the store holds nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Whether the store holds an object of this hash.
    #[must_use]
    pub fn contains(&self, hash: &Hash) -> bool {
        self.lock().contains_key(hash)
    }

    /// The hashes of the objects the store holds.
    #[must_use]
    pub fn hashes(&self) -> Vec<Hash> {
        self.lock().keys().copied().collect()
    }

    /// Drop an object, as a collector would. Returns whether it was there.
    pub fn remove(&self, hash: &Hash) -> bool {
        self.lock().remove(hash).is_some()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Hash, Bytes>> {
        // The map holds no invariant a panic could break.
        self.objects.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[async_trait::async_trait]
impl ObjectStore for MemoryObjects {
    async fn get(&self, hash: &Hash) -> Result<Bytes, ObjectError> {
        self.gets.fetch_add(1, Ordering::Relaxed);
        self.lock().get(hash).cloned().ok_or(ObjectError::NotFound)
    }

    async fn put(&self, hash: &Hash, data: Bytes) -> Result<(), ObjectError> {
        self.puts.fetch_add(1, Ordering::Relaxed);
        self.lock().entry(*hash).or_insert(data);
        Ok(())
    }

    async fn prepare(&self, _access: Access, _objects: &[ObjectRef]) -> Result<(), ObjectError> {
        self.prepares.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

/// Objects as files in a directory, each named by its hash in lowercase hex.
///
/// A file whose name starts with `.` is one being written and is not an
/// object.
#[derive(Debug)]
pub struct DirObjects {
    dir: PathBuf,
}

impl DirObjects {
    /// Objects in `dir`, which is created if it doesn't exist.
    ///
    /// # Errors
    ///
    /// If the directory can't be created.
    pub fn new(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }
}

#[async_trait::async_trait]
impl ObjectStore for DirObjects {
    async fn get(&self, hash: &Hash) -> Result<Bytes, ObjectError> {
        match tokio::fs::read(self.dir.join(hex::encode(hash))).await {
            Ok(data) => Ok(data.into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ObjectError::NotFound),
            Err(e) => Err(ObjectError::Failed(format!("read: {}", e.kind()))),
        }
    }

    async fn put(&self, hash: &Hash, data: Bytes) -> Result<(), ObjectError> {
        let path = self.dir.join(hex::encode(hash));
        // Objects never change, so one already there is not written again.
        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Ok(());
        }
        write_atomic(&path, &data)
            .await
            .map_err(|e| ObjectError::Failed(format!("write: {}", e.kind())))
    }
}

/// Write `data` to `path` so that a reader sees all of it or no file: to a
/// temporary name beside it, then renamed.
pub(crate) async fn write_atomic(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        ".{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = path.with_file_name(name);
    if let Err(e) = tokio::fs::write(&tmp, data).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dir_objects_round_trip_and_keep_what_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let store = DirObjects::new(dir.path().join("objects")).unwrap();
        let data = Bytes::from_static(b"some bytes");
        let h = hash(&data);

        assert!(matches!(store.get(&h).await, Err(ObjectError::NotFound)));
        store.put(&h, data.clone()).await.unwrap();
        assert_eq!(store.get(&h).await.unwrap(), data);

        // The file is named by the hash, and nothing else is left behind.
        let names: Vec<String> = std::fs::read_dir(dir.path().join("objects"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, [hex::encode(h)]);

        // An object already there is not rewritten, whatever is offered.
        store.put(&h, Bytes::from_static(b"other")).await.unwrap();
        assert_eq!(store.get(&h).await.unwrap(), data);
    }

    #[tokio::test]
    async fn memory_objects_count_requests() {
        let store = MemoryObjects::new();
        let data = Bytes::from_static(b"x");
        let h = hash(&data);
        store.put(&h, data.clone()).await.unwrap();
        store.put(&h, data.clone()).await.unwrap();
        assert_eq!(store.get(&h).await.unwrap(), data);
        store
            .prepare(Access::Get, &[ObjectRef::to_get(h)])
            .await
            .unwrap();
        assert_eq!((store.puts(), store.gets(), store.prepares()), (2, 1, 1));
        assert_eq!(store.len(), 1);
        assert!(store.remove(&h));
        assert!(store.is_empty());
    }
}
