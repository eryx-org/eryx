//! A disk version: which object holds each chunk.

use futures::StreamExt as _;

use crate::device::Geometry;
use crate::disk::DiskError;
use crate::objects::{Access, HOLE, Hash, ObjectRef, ObjectStore, hash};

const MAGIC: &[u8; 4] = b"EDM1";
/// Chunk indexes one page covers.
pub(crate) const PAGE: usize = 1024;
const ROOT_HEADER: usize = 16;
const HASH: usize = 32;
/// Pages fetched or stored at once.
const PARALLEL: usize = 32;

/// An object's bytes with their hash.
type Named = (Hash, Vec<u8>);

/// A disk version: which object holds each chunk. Written and read by the
/// host only; a sandbox never sees it.
///
/// The format is in the [crate documentation](crate#manifest-format).
#[derive(Debug, Clone)]
pub struct Manifest {
    geometry: Geometry,
    /// The hashes of each page's chunks; `None` for a page that never held
    /// any, so a large empty disk costs nothing.
    pages: Vec<Option<Box<[Hash]>>>,
    /// The hash each page was loaded from, so storing the manifest again
    /// sends only the pages that changed. `HOLE` for a page not loaded.
    loaded: Vec<Hash>,
}

/// The largest version a disk opens: [`DiskOptions::max_geometry`] and
/// [`DiskOptions::max_bytes`], checked on a version's root before anything
/// else of it is fetched.
///
/// [`DiskOptions::max_geometry`]: crate::DiskOptions::max_geometry
/// [`DiskOptions::max_bytes`]: crate::DiskOptions::max_bytes
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Limit {
    pub(crate) geometry: Option<Geometry>,
    pub(crate) bytes: Option<u64>,
}

impl Limit {
    /// Whether a version of `geometry` is larger than this allows.
    fn refuses(&self, geometry: Geometry) -> bool {
        let too_many = self.geometry.is_some_and(|limit| {
            geometry.chunk_max > limit.chunk_max || geometry.chunk_count > limit.chunk_count
        });
        let too_big = self.bytes.is_some_and(|limit| {
            u64::from(geometry.chunk_count) * u64::from(geometry.chunk_max) > limit
        });
        too_many || too_big
    }
}

impl Manifest {
    /// The version of a disk that holds nothing.
    #[must_use]
    pub fn empty(geometry: Geometry) -> Self {
        let pages = (geometry.chunk_count as usize).div_ceil(PAGE);
        Self {
            geometry,
            pages: vec![None; pages],
            loaded: vec![HOLE; pages],
        }
    }

    /// The version whose root object is `root`.
    ///
    /// # Errors
    ///
    /// [`DiskError::BadManifest`] if an object is not a manifest's,
    /// [`DiskError::Mismatch`] if the store returned bytes that don't hash
    /// to what was asked for, or the store's own error.
    pub async fn load(objects: &dyn ObjectStore, root: &Hash) -> Result<Self, DiskError> {
        Self::load_within(objects, root, Limit::default()).await
    }

    /// [`load`](Self::load), refusing a version larger than `limit` before
    /// any of its pages is fetched.
    pub(crate) async fn load_within(
        objects: &dyn ObjectStore,
        root: &Hash,
        limit: Limit,
    ) -> Result<Self, DiskError> {
        let data = fetch(objects, root).await?;
        if data.len() < ROOT_HEADER || &data[..4] != MAGIC || data[12..16] != [0; 4] {
            return Err(DiskError::BadManifest);
        }
        let geometry = Geometry {
            chunk_max: le32(&data[4..8]),
            chunk_count: le32(&data[8..12]),
        };
        if limit.refuses(geometry) {
            return Err(DiskError::TooLarge(geometry));
        }
        // The length must be exactly what the chunk count calls for. Checked
        // before anything is sized by the count, so a wrong count allocates
        // no more than the root's own length.
        let pages = (geometry.chunk_count as usize).div_ceil(PAGE);
        if geometry.chunk_max == 0 || data.len() != ROOT_HEADER + HASH * pages {
            return Err(DiskError::BadManifest);
        }
        let mut manifest = Self::empty(geometry);
        for (slot, page) in manifest
            .loaded
            .iter_mut()
            .zip(data[ROOT_HEADER..].as_chunks::<HASH>().0)
        {
            *slot = *page;
        }

        // The pages are independent objects: fetch them together.
        let wanted: Vec<(usize, Hash)> = manifest
            .loaded
            .iter()
            .enumerate()
            .filter(|(_, h)| **h != HOLE)
            .map(|(i, h)| (i, *h))
            .collect();
        let pages: Vec<ObjectRef> = wanted.iter().map(|(_, h)| ObjectRef::to_get(*h)).collect();
        objects.prepare(Access::Get, &pages).await?;
        let mut fetched = futures::stream::iter(wanted)
            .map(|(i, h)| async move { fetch(objects, &h).await.map(|data| (i, data)) })
            .buffer_unordered(PARALLEL);
        while let Some(page) = fetched.next().await {
            let (i, data) = page?;
            if data.len() != HASH * manifest.page_len(i) {
                return Err(DiskError::BadManifest);
            }
            manifest.pages[i] = Some(data.as_chunks::<HASH>().0.into());
        }
        Ok(manifest)
    }

    /// Store the manifest: its pages that aren't already stored, then its
    /// root. Returns the root's hash, which names the version.
    ///
    /// # Errors
    ///
    /// The store's error.
    pub async fn store(&self, objects: &dyn ObjectStore) -> Result<Hash, DiskError> {
        Ok(self.store_counted(objects).await?.0)
    }

    /// [`store`](Self::store), also returning how many objects were sent.
    pub(crate) async fn store_counted(
        &self,
        objects: &dyn ObjectStore,
    ) -> Result<(Hash, u64), DiskError> {
        let (root, pages) = self.encode();
        let root_hash = hash(&root);
        let send: Vec<Named> = pages
            .into_iter()
            .enumerate()
            .filter_map(|(i, page)| page.filter(|(h, _)| *h != self.loaded[i]))
            .collect();
        let sent = send.len() as u64 + 1;
        let mut objects_sent: Vec<ObjectRef> = send
            .iter()
            .map(|(h, data)| ObjectRef::to_put(*h, data))
            .collect();
        objects_sent.push(ObjectRef::to_put(root_hash, &root));
        objects.prepare(Access::Put, &objects_sent).await?;
        let mut stored = futures::stream::iter(send)
            .map(|(h, data)| async move { objects.put(&h, data.into()).await })
            .buffer_unordered(PARALLEL);
        while let Some(result) = stored.next().await {
            result?;
        }
        drop(stored);
        // The root last: nothing names a version before all of it is there.
        objects.put(&root_hash, root.into()).await?;
        Ok((root_hash, sent))
    }

    /// Most bytes a chunk may hold, and how many chunks the disk has.
    #[must_use]
    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// The hash of the chunk at `index`, or `None` if it has none or the
    /// index is not in the disk.
    #[must_use]
    pub fn chunk(&self, index: u32) -> Option<Hash> {
        let index = index as usize;
        let page = self.pages.get(index / PAGE)?.as_ref()?;
        page.get(index % PAGE).copied().filter(|h| *h != HOLE)
    }

    /// The index and hash of every chunk the version has.
    pub fn chunks(&self) -> impl Iterator<Item = (u32, Hash)> + '_ {
        self.pages.iter().enumerate().flat_map(|(i, page)| {
            page.iter().flat_map(move |page| {
                page.iter()
                    .enumerate()
                    .filter(|(_, h)| **h != HOLE)
                    .map(move |(j, h)| ((i * PAGE + j) as u32, *h))
            })
        })
    }

    /// Every object this version needs: its root, its pages and its chunks.
    /// For a caller's garbage collection: mark these, delete what is
    /// unmarked and old enough.
    ///
    /// This encodes and hashes the manifest to learn the root and the pages,
    /// which costs 32 bytes of hashing per chunk index in use.
    pub fn objects(&self) -> impl Iterator<Item = Hash> + '_ {
        let (root, pages) = self.encode();
        std::iter::once(hash(&root))
            .chain(pages.into_iter().flatten().map(|(h, _)| h))
            .chain(self.chunks().map(|(_, h)| h))
    }

    /// Whether both versions hold the same chunk at every index.
    #[must_use]
    pub fn same_chunks(&self, other: &Manifest) -> bool {
        self.geometry == other.geometry
            && self
                .pages
                .iter()
                .zip(&other.pages)
                .all(|(a, b)| match (a, b) {
                    (Some(a), Some(b)) => a == b,
                    (Some(page), None) | (None, Some(page)) => page.iter().all(|h| *h == HOLE),
                    (None, None) => true,
                })
    }

    /// How many indexes differ between the two versions.
    pub(crate) fn differences(&self, other: &Manifest) -> usize {
        (0..self.geometry.chunk_count.max(other.geometry.chunk_count))
            .step_by(PAGE)
            .map(|first| {
                let i = first as usize / PAGE;
                match (self.pages.get(i), other.pages.get(i)) {
                    (Some(None), Some(None)) => 0,
                    _ => (first..first.saturating_add(PAGE as u32))
                        .filter(|index| self.chunk(*index) != other.chunk(*index))
                        .count(),
                }
            })
            .sum()
    }

    /// Set or clear the chunk at `index`, which must be in the disk.
    pub(crate) fn set(&mut self, index: u32, chunk: Option<Hash>) {
        if index >= self.geometry.chunk_count {
            return;
        }
        let index = index as usize;
        let len = self.page_len(index / PAGE);
        let Some(slot) = self.pages.get_mut(index / PAGE) else {
            return;
        };
        match (slot.as_mut(), chunk) {
            (Some(page), chunk) => page[index % PAGE] = chunk.unwrap_or(HOLE),
            (None, Some(chunk)) => {
                let mut page = vec![HOLE; len].into_boxed_slice();
                page[index % PAGE] = chunk;
                *slot = Some(page);
            }
            (None, None) => {}
        }
    }

    /// How many indexes page `i` covers: 1,024, or what is left for the last.
    fn page_len(&self, i: usize) -> usize {
        (self.geometry.chunk_count as usize - i * PAGE).min(PAGE)
    }

    /// The root object, and each page's hash and object, `None` for a page
    /// with no chunks.
    fn encode(&self) -> (Vec<u8>, Vec<Option<Named>>) {
        let mut root = Vec::with_capacity(ROOT_HEADER + HASH * self.pages.len());
        root.extend_from_slice(MAGIC);
        root.extend_from_slice(&self.geometry.chunk_max.to_le_bytes());
        root.extend_from_slice(&self.geometry.chunk_count.to_le_bytes());
        root.extend_from_slice(&[0; 4]);
        let pages: Vec<Option<Named>> = self
            .pages
            .iter()
            .map(|page| {
                let page = page.as_ref().filter(|p| p.iter().any(|h| *h != HOLE))?;
                let data = page.concat();
                Some((hash(&data), data))
            })
            .collect();
        for page in &pages {
            root.extend_from_slice(page.as_ref().map_or(&HOLE, |(h, _)| h));
        }
        (root, pages)
    }
}

fn le32(bytes: &[u8]) -> u32 {
    let mut out = [0; 4];
    out.copy_from_slice(bytes);
    u32::from_le_bytes(out)
}

/// Fetch an object and check it is the one asked for.
pub(crate) async fn fetch(
    objects: &dyn ObjectStore,
    wanted: &Hash,
) -> Result<bytes::Bytes, DiskError> {
    let data = objects.get(wanted).await?;
    if hash(&data) != *wanted {
        return Err(DiskError::Mismatch);
    }
    Ok(data)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::objects::MemoryObjects;

    fn h(n: u32) -> Hash {
        hash(&n.to_le_bytes())
    }

    #[tokio::test]
    async fn round_trips_with_holes_and_a_short_last_page() {
        let geometry = Geometry {
            chunk_max: 4096,
            chunk_count: 2 * PAGE as u32 + 5,
        };
        let mut manifest = Manifest::empty(geometry);
        // The second page stays empty; the last one is five indexes long.
        for index in [0, 7, PAGE as u32 - 1, 2 * PAGE as u32, 2 * PAGE as u32 + 4] {
            manifest.set(index, Some(h(index)));
        }
        manifest.set(7, None);

        let objects = MemoryObjects::new();
        let root = manifest.store(&objects).await.unwrap();
        // Two pages and the root: the empty page is not an object.
        assert_eq!(objects.len(), 3);

        let loaded = Manifest::load(&objects, &root).await.unwrap();
        assert_eq!(loaded.geometry(), geometry);
        assert!(loaded.same_chunks(&manifest));
        assert_eq!(loaded.chunk(0), Some(h(0)));
        assert_eq!(loaded.chunk(7), None);
        assert_eq!(loaded.chunk(PAGE as u32), None);
        assert_eq!(
            loaded.chunk(2 * PAGE as u32 + 4),
            Some(h(2 * PAGE as u32 + 4))
        );
        assert_eq!(loaded.chunk(2 * PAGE as u32 + 5), None);
        assert_eq!(loaded.chunks().count(), 4);

        // The byte format, which other programs read.
        let bytes = objects.get(&root).await.unwrap();
        assert_eq!(&bytes[..4], b"EDM1");
        assert_eq!(&bytes[4..8], &4096u32.to_le_bytes());
        assert_eq!(&bytes[8..12], &(2 * PAGE as u32 + 5).to_le_bytes());
        assert_eq!(&bytes[12..16], &[0; 4]);
        assert_eq!(bytes.len(), 16 + 3 * 32);
        assert_eq!(&bytes[16 + 32..16 + 64], &HOLE);
        let last = objects
            .get(&bytes[16 + 64..].try_into().unwrap())
            .await
            .unwrap();
        assert_eq!(last.len(), 5 * 32);
        assert_eq!(&last[..32], &h(2 * PAGE as u32));
        assert_eq!(&last[32..64], &HOLE);

        // Everything the version needs, for a collector.
        let mut needed: Vec<Hash> = loaded.objects().collect();
        needed.sort();
        let mut expected = objects.hashes();
        expected.extend(manifest.chunks().map(|(_, h)| h));
        expected.sort();
        assert_eq!(needed, expected);
    }

    #[tokio::test]
    async fn storing_again_sends_only_changed_pages() {
        let geometry = Geometry {
            chunk_max: 4096,
            chunk_count: 3 * PAGE as u32,
        };
        let mut manifest = Manifest::empty(geometry);
        for index in [1, PAGE as u32 + 1, 2 * PAGE as u32 + 1] {
            manifest.set(index, Some(h(index)));
        }
        let objects = MemoryObjects::new();
        let root = manifest.store(&objects).await.unwrap();
        assert_eq!(objects.puts(), 4);

        let mut loaded = Manifest::load(&objects, &root).await.unwrap();
        loaded.set(PAGE as u32 + 2, Some(h(9)));
        let (next, sent) = loaded.store_counted(&objects).await.unwrap();
        assert_ne!(next, root);
        assert_eq!(sent, 2, "one page and the root");
        assert_eq!(objects.puts(), 6);
        assert_eq!(loaded.differences(&manifest), 1);
    }

    #[tokio::test]
    async fn an_empty_disk_is_one_object() {
        let objects = MemoryObjects::new();
        let manifest = Manifest::empty(Geometry {
            chunk_max: 1,
            chunk_count: 5000,
        });
        let root = manifest.store(&objects).await.unwrap();
        assert_eq!(objects.len(), 1);
        let loaded = Manifest::load(&objects, &root).await.unwrap();
        assert_eq!(loaded.chunks().count(), 0);
        assert!(loaded.same_chunks(&manifest));
    }

    #[tokio::test]
    async fn refuses_what_is_not_a_manifest() {
        let objects = MemoryObjects::new();
        let mut manifest = Manifest::empty(Geometry {
            chunk_max: 4096,
            chunk_count: PAGE as u32 + 3,
        });
        manifest.set(0, Some(h(0)));
        manifest.set(PAGE as u32, Some(h(1)));
        let root = manifest.store(&objects).await.unwrap();
        let good = objects.get(&root).await.unwrap().to_vec();

        let load = async |bytes: Vec<u8>| {
            let name = hash(&bytes);
            objects.put(&name, bytes.into()).await.unwrap();
            Manifest::load(&objects, &name).await
        };
        let bad = |result: Result<Manifest, DiskError>| {
            assert!(matches!(result, Err(DiskError::BadManifest)), "{result:?}");
        };

        bad(load(b"GVM".to_vec()).await);
        let mut magic = good.clone();
        magic[3] = b'2';
        bad(load(magic).await);
        let mut reserved = good.clone();
        reserved[12] = 1;
        bad(load(reserved).await);
        let mut no_bytes = good.clone();
        no_bytes[4..8].fill(0);
        bad(load(no_bytes).await);
        // A chunk count the page list doesn't match, either way.
        let mut count = good.clone();
        count[8..12].copy_from_slice(&(PAGE as u32).to_le_bytes());
        bad(load(count).await);
        let mut count = good.clone();
        count[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        bad(load(count).await);
        bad(load(good[..good.len() - 1].to_vec()).await);
        let mut long = good.clone();
        long.extend_from_slice(&[0; 32]);
        bad(load(long).await);

        // A page of the wrong length: cut short, too long, not whole hashes.
        let first_page: Hash = good[16..48].try_into().unwrap();
        let page = objects.get(&first_page).await.unwrap().to_vec();
        for wrong in [
            page[..page.len() - 32].to_vec(),
            [page.clone(), vec![0; 32]].concat(),
            page[..page.len() - 1].to_vec(),
        ] {
            let name = hash(&wrong);
            objects.put(&name, wrong.into()).await.unwrap();
            let mut root = good.clone();
            root[16..48].copy_from_slice(&name);
            bad(load(root).await);
        }

        // A page the store has lost is the store's error, not a bad manifest.
        assert!(objects.remove(&first_page));
        assert!(matches!(
            Manifest::load(&objects, &root).await,
            Err(DiskError::Object(crate::ObjectError::NotFound))
        ));
    }

    #[tokio::test]
    async fn refuses_bytes_that_do_not_match_their_hash() {
        /// A store that answers every request with the same bytes.
        struct Liar(bytes::Bytes);

        #[async_trait::async_trait]
        impl ObjectStore for Liar {
            async fn get(&self, _: &Hash) -> Result<bytes::Bytes, crate::ObjectError> {
                Ok(self.0.clone())
            }
            async fn put(&self, _: &Hash, _: bytes::Bytes) -> Result<(), crate::ObjectError> {
                Ok(())
            }
        }

        let objects = MemoryObjects::new();
        let root = Manifest::empty(Geometry {
            chunk_max: 1,
            chunk_count: 1,
        })
        .store(&objects)
        .await
        .unwrap();
        let liar = Liar(objects.get(&root).await.unwrap());
        assert!(Manifest::load(&liar, &root).await.is_ok());
        assert!(matches!(
            Manifest::load(&liar, &h(1)).await,
            Err(DiskError::Mismatch)
        ));
    }
}
