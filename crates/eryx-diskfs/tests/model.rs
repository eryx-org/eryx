//! The filesystem against a model of one: the same random operations on
//! both, and every answer compared. In between, the disk is synced,
//! remounted, or cut off at its last flush, as a run that stops without
//! warning leaves it.
//!
//! The model follows no symbolic links, so the links made here all lead
//! nowhere: the filesystem's own tests cover following them.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashMap};

use eryx_diskfs::{Errno, Fs, Geometry, Kind, MemoryChunks, Options, ROOT};

const GEOMETRY: Geometry = Geometry {
    chunk_max: 64 * 1024 + 1,
    chunk_count: 1024,
};
/// Where every link in this test points: nowhere.
const TARGET: &[u8] = b"void/x";
const NAMES: [&[u8]; 6] = [b"a", b"b", b"c", b"d", b"e", b"f"];

type TestFs = Fs<MemoryChunks>;

fn clock() -> impl FnMut() -> u64 + Send + 'static {
    let mut now = 1_700_000_000_000_000_000u64;
    move || {
        now += 1_000_000;
        now
    }
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 11) % n
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| (self.next() >> 24) as u8).collect()
    }

    /// Mostly small, sometimes larger than a pack.
    fn len(&mut self) -> usize {
        match self.below(10) {
            0 => 0,
            1..=6 => self.below(3000) as usize,
            7 | 8 => self.below(40_000) as usize,
            _ => 60_000 + self.below(120_000) as usize,
        }
    }

    /// A path of one to four names from a small pool, so that paths meet.
    fn path(&mut self) -> Vec<Vec<u8>> {
        let depth = match self.below(20) {
            0 => 0,
            1..=8 => 1,
            9..=14 => 2,
            15..=18 => 3,
            _ => 4,
        };
        (0..depth)
            .map(|_| NAMES[self.below(NAMES.len() as u64) as usize].to_vec())
            .collect()
    }
}

fn join(path: &[Vec<u8>]) -> Vec<u8> {
    path.join(&b'/')
}

#[derive(Clone, Debug)]
enum Node {
    File {
        data: Vec<u8>,
        links: u32,
    },
    Dir {
        entries: BTreeMap<Vec<u8>, usize>,
        parent: usize,
    },
    Link {
        links: u32,
    },
}

/// What a path leads to in the model.
enum At {
    Root,
    Found {
        parent: usize,
        name: Vec<u8>,
        id: usize,
    },
    Missing {
        parent: usize,
        name: Vec<u8>,
    },
}

#[derive(Clone, Debug)]
struct Model {
    nodes: HashMap<usize, Node>,
    next: usize,
}

/// What `stat` and a listing say of a node.
type Seen = (Kind, u64, u32);

impl Model {
    fn new() -> Self {
        let root = Node::Dir {
            entries: BTreeMap::new(),
            parent: 0,
        };
        Self {
            nodes: HashMap::from([(0, root)]),
            next: 1,
        }
    }

    fn entries(&self, dir: usize) -> &BTreeMap<Vec<u8>, usize> {
        match &self.nodes[&dir] {
            Node::Dir { entries, .. } => entries,
            _ => panic!("not a directory"),
        }
    }

    fn entries_mut(&mut self, dir: usize) -> &mut BTreeMap<Vec<u8>, usize> {
        match self.nodes.get_mut(&dir).unwrap() {
            Node::Dir { entries, .. } => entries,
            _ => panic!("not a directory"),
        }
    }

    fn locate(&self, path: &[Vec<u8>]) -> Result<At, Errno> {
        let mut dir = 0;
        for (i, name) in path.iter().enumerate() {
            let last = i + 1 == path.len();
            let Some(id) = self.entries(dir).get(name).copied() else {
                return if last {
                    Ok(At::Missing {
                        parent: dir,
                        name: name.clone(),
                    })
                } else {
                    Err(Errno::NotFound)
                };
            };
            if last {
                return Ok(At::Found {
                    parent: dir,
                    name: name.clone(),
                    id,
                });
            }
            match &self.nodes[&id] {
                Node::Dir { .. } => dir = id,
                Node::File { .. } => return Err(Errno::NotDirectory),
                // Followed, and it leads nowhere.
                Node::Link { .. } => return Err(Errno::NotFound),
            }
        }
        Ok(At::Root)
    }

    fn seen(&self, id: usize) -> Seen {
        match &self.nodes[&id] {
            Node::File { data, links } => (Kind::File, data.len() as u64, *links),
            Node::Dir { entries, .. } => {
                let subdirectories = entries
                    .values()
                    .filter(|id| matches!(self.nodes[id], Node::Dir { .. }))
                    .count();
                (Kind::Directory, 0, 2 + subdirectories as u32)
            }
            Node::Link { links } => (Kind::Symlink, TARGET.len() as u64, *links),
        }
    }

    fn add(&mut self, parent: usize, name: Vec<u8>, node: Node) -> usize {
        let id = self.next;
        self.next += 1;
        self.nodes.insert(id, node);
        self.entries_mut(parent).insert(name, id);
        id
    }

    /// One name of a file or link is gone.
    fn unlink(&mut self, id: usize) {
        let gone = match self.nodes.get_mut(&id).unwrap() {
            Node::File { links, .. } | Node::Link { links } => {
                *links -= 1;
                *links == 0
            }
            Node::Dir { .. } => panic!("a directory has no links to drop"),
        };
        if gone {
            self.nodes.remove(&id);
        }
    }

    /// The file a write goes to, made if `create` and nothing is there.
    fn file_to_write(&mut self, path: &[Vec<u8>], create: bool) -> Result<usize, Errno> {
        match self.locate(path)? {
            At::Root => Err(Errno::IsDirectory),
            At::Found { id, .. } => match &self.nodes[&id] {
                Node::File { .. } => Ok(id),
                Node::Dir { .. } => Err(Errno::IsDirectory),
                Node::Link { .. } => Err(Errno::NotFound),
            },
            At::Missing { parent, name } if create => Ok(self.add(
                parent,
                name,
                Node::File {
                    data: Vec::new(),
                    links: 1,
                },
            )),
            At::Missing { .. } => Err(Errno::NotFound),
        }
    }

    fn data_mut(&mut self, id: usize) -> &mut Vec<u8> {
        match self.nodes.get_mut(&id).unwrap() {
            Node::File { data, .. } => data,
            _ => panic!("not a file"),
        }
    }

    fn create(
        &mut self,
        path: &[Vec<u8>],
        exclusive: bool,
        truncate: bool,
    ) -> Result<(u64, bool), Errno> {
        match self.locate(path)? {
            At::Root if exclusive => Err(Errno::Exists),
            At::Root => Err(Errno::IsDirectory),
            At::Found { .. } if exclusive => Err(Errno::Exists),
            At::Found { id, .. } => match &self.nodes[&id] {
                Node::Dir { .. } => Err(Errno::IsDirectory),
                Node::Link { .. } => Err(Errno::NotFound),
                Node::File { .. } => {
                    if truncate {
                        self.data_mut(id).clear();
                    }
                    Ok((self.data_mut(id).len() as u64, false))
                }
            },
            At::Missing { parent, name } => {
                self.add(
                    parent,
                    name,
                    Node::File {
                        data: Vec::new(),
                        links: 1,
                    },
                );
                Ok((0, true))
            }
        }
    }

    fn write(
        &mut self,
        path: &[Vec<u8>],
        offset: Option<u64>,
        bytes: &[u8],
        create: bool,
    ) -> Result<u64, Errno> {
        let id = self.file_to_write(path, create)?;
        let data = self.data_mut(id);
        if !bytes.is_empty() {
            let offset = offset.map_or(data.len(), |o| o as usize);
            if data.len() < offset + bytes.len() {
                data.resize(offset + bytes.len(), 0);
            }
            data[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
        Ok(data.len() as u64)
    }

    fn set_size(&mut self, path: &[Vec<u8>], size: u64) -> Result<(), Errno> {
        let id = self.file_to_write(path, false)?;
        self.data_mut(id).resize(size as usize, 0);
        Ok(())
    }

    fn read(&self, path: &[Vec<u8>], offset: u64, len: usize) -> Result<Vec<u8>, Errno> {
        match self.locate(path)? {
            At::Root => Err(Errno::IsDirectory),
            At::Missing { .. } => Err(Errno::NotFound),
            At::Found { id, .. } => match &self.nodes[&id] {
                Node::Dir { .. } => Err(Errno::IsDirectory),
                Node::Link { .. } => Err(Errno::NotFound),
                Node::File { data, .. } => {
                    let start = (offset as usize).min(data.len());
                    Ok(data[start..(start + len).min(data.len())].to_vec())
                }
            },
        }
    }

    fn stat(&self, path: &[Vec<u8>], follow: bool) -> Result<Seen, Errno> {
        match self.locate(path)? {
            At::Root => Ok(self.seen(0)),
            At::Missing { .. } => Err(Errno::NotFound),
            At::Found { id, .. } => match &self.nodes[&id] {
                Node::Link { .. } if follow => Err(Errno::NotFound),
                _ => Ok(self.seen(id)),
            },
        }
    }

    /// Where something can be made: a place nothing is at.
    fn vacant(&self, path: &[Vec<u8>]) -> Result<(usize, Vec<u8>), Errno> {
        match self.locate(path)? {
            At::Missing { parent, name } => Ok((parent, name)),
            _ => Err(Errno::Exists),
        }
    }

    fn mkdir(&mut self, path: &[Vec<u8>]) -> Result<(), Errno> {
        let (parent, name) = self.vacant(path)?;
        self.add(
            parent,
            name,
            Node::Dir {
                entries: BTreeMap::new(),
                parent,
            },
        );
        Ok(())
    }

    fn symlink(&mut self, path: &[Vec<u8>]) -> Result<(), Errno> {
        let (parent, name) = self.vacant(path)?;
        self.add(parent, name, Node::Link { links: 1 });
        Ok(())
    }

    fn remove_file(&mut self, path: &[Vec<u8>]) -> Result<(), Errno> {
        match self.locate(path)? {
            At::Root => Err(Errno::IsDirectory),
            At::Missing { .. } => Err(Errno::NotFound),
            At::Found { parent, name, id } => {
                if matches!(self.nodes[&id], Node::Dir { .. }) {
                    return Err(Errno::IsDirectory);
                }
                self.entries_mut(parent).remove(&name);
                self.unlink(id);
                Ok(())
            }
        }
    }

    fn remove_dir(&mut self, path: &[Vec<u8>]) -> Result<(), Errno> {
        match self.locate(path)? {
            At::Root => Err(Errno::Invalid),
            At::Missing { .. } => Err(Errno::NotFound),
            At::Found { parent, name, id } => {
                let Node::Dir { entries, .. } = &self.nodes[&id] else {
                    return Err(Errno::NotDirectory);
                };
                if !entries.is_empty() {
                    return Err(Errno::NotEmpty);
                }
                self.entries_mut(parent).remove(&name);
                self.nodes.remove(&id);
                Ok(())
            }
        }
    }

    fn link(&mut self, from: &[Vec<u8>], to: &[Vec<u8>]) -> Result<(), Errno> {
        let id = match self.locate(from)? {
            At::Root => return Err(Errno::NotPermitted),
            At::Missing { .. } => return Err(Errno::NotFound),
            At::Found { id, .. } => id,
        };
        if matches!(self.nodes[&id], Node::Dir { .. }) {
            return Err(Errno::NotPermitted);
        }
        let (parent, name) = self.vacant(to)?;
        self.entries_mut(parent).insert(name, id);
        match self.nodes.get_mut(&id).unwrap() {
            Node::File { links, .. } | Node::Link { links } => *links += 1,
            Node::Dir { .. } => unreachable!(),
        }
        Ok(())
    }

    fn rename(&mut self, from: &[Vec<u8>], to: &[Vec<u8>]) -> Result<(), Errno> {
        let source = match self.locate(from)? {
            At::Missing { .. } => return Err(Errno::NotFound),
            found => found,
        };
        let target = self.locate(to)?;
        let (At::Found { parent, name, id }, false) = (source, matches!(target, At::Root)) else {
            return Err(Errno::Invalid);
        };
        let (to_parent, to_name, replaced) = match target {
            At::Found { parent, name, id } => (parent, name, Some(id)),
            At::Missing { parent, name } => (parent, name, None),
            At::Root => unreachable!(),
        };
        if replaced == Some(id) {
            return Ok(());
        }
        let is_dir = matches!(self.nodes[&id], Node::Dir { .. });
        if is_dir {
            let mut above = to_parent;
            loop {
                if above == id {
                    return Err(Errno::Invalid);
                }
                if above == 0 {
                    break;
                }
                above = match &self.nodes[&above] {
                    Node::Dir { parent, .. } => *parent,
                    _ => unreachable!(),
                };
            }
        }
        if let Some(replaced) = replaced {
            match (&self.nodes[&replaced], is_dir) {
                (Node::Dir { entries, .. }, true) => {
                    if !entries.is_empty() {
                        return Err(Errno::NotEmpty);
                    }
                    self.nodes.remove(&replaced);
                }
                (Node::Dir { .. }, false) => return Err(Errno::IsDirectory),
                (_, true) => return Err(Errno::NotDirectory),
                (_, false) => self.unlink(replaced),
            }
        }
        self.entries_mut(parent).remove(&name);
        self.entries_mut(to_parent).insert(to_name, id);
        if let Node::Dir { parent, .. } = self.nodes.get_mut(&id).unwrap() {
            *parent = to_parent;
        }
        Ok(())
    }

    /// A path that mostly leads somewhere: down through what exists, and
    /// sometimes one name further.
    fn likely_path(&self, random: &mut Random) -> Vec<Vec<u8>> {
        if random.below(5) == 0 {
            return random.path();
        }
        let (mut path, mut dir) = (Vec::new(), 0);
        while path.len() < 4 && random.below(4) != 0 {
            let entries = self.entries(dir);
            if entries.is_empty() {
                break;
            }
            let (name, id) = entries
                .iter()
                .nth(random.below(entries.len() as u64) as usize)
                .unwrap();
            path.push(name.clone());
            match &self.nodes[id] {
                Node::Dir { .. } => dir = *id,
                _ => break,
            }
        }
        if random.below(3) == 0 {
            path.push(NAMES[random.below(NAMES.len() as u64) as usize].to_vec());
        }
        path
    }

    fn list(&self, path: &[Vec<u8>]) -> Result<Vec<(Vec<u8>, Seen)>, Errno> {
        let dir = match self.locate(path)? {
            At::Root => 0,
            At::Missing { .. } => return Err(Errno::NotFound),
            At::Found { id, .. } => match &self.nodes[&id] {
                Node::Dir { .. } => id,
                Node::File { .. } => return Err(Errno::NotDirectory),
                Node::Link { .. } => return Err(Errno::NotFound),
            },
        };
        Ok(self
            .entries(dir)
            .iter()
            .map(|(name, id)| (name.clone(), self.seen(*id)))
            .collect())
    }
}

fn seen(attr: &eryx_diskfs::Attr) -> Seen {
    (attr.kind, attr.size, attr.links)
}

fn listing(fs: &mut TestFs, path: &[u8]) -> Result<Vec<(Vec<u8>, Seen)>, Errno> {
    // In pages, as a caller would for a large directory.
    let mut out: Vec<(Vec<u8>, Seen)> = Vec::new();
    loop {
        let after = out.last().map(|(name, _)| name.clone());
        let page = fs.list(ROOT, path, after.as_deref(), 4)?;
        let done = page.len() < 4;
        out.extend(page.into_iter().map(|e| (e.name, seen(&e.attr))));
        if done {
            return Ok(out);
        }
    }
}

/// The whole tree, compared node by node.
fn same_tree(fs: &mut TestFs, model: &Model, dir: usize, path: &[u8]) -> usize {
    let entries = listing(fs, path).unwrap();
    let expected: Vec<(Vec<u8>, Seen)> = model
        .entries(dir)
        .iter()
        .map(|(name, id)| (name.clone(), model.seen(*id)))
        .collect();
    assert_eq!(entries, expected, "in {:?}", String::from_utf8_lossy(path));
    let mut count = entries.len();
    for (name, id) in model.entries(dir) {
        let child = if path.is_empty() {
            name.clone()
        } else {
            [path, name].join(&b'/')
        };
        match &model.nodes[id] {
            Node::File { data, .. } => {
                let read = fs.read(ROOT, &child, 0, data.len() + 1).unwrap();
                assert!(
                    read == *data,
                    "contents of {:?}",
                    String::from_utf8_lossy(&child)
                );
            }
            Node::Link { .. } => assert_eq!(fs.read_link(ROOT, &child).unwrap(), TARGET),
            Node::Dir { .. } => count += same_tree(fs, model, *id, &child),
        }
    }
    count
}

#[track_caller]
fn sound(fs: &mut TestFs) {
    assert_eq!(fs.check(true).unwrap(), Vec::<String>::new());
}

fn run(seed: u64, operations: usize) {
    let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let format = Options {
        format: true,
        // Small caches, so that chunks come and go.
        meta_cache_bytes: 256 << 10,
        pack_cache_bytes: 128 << 10,
        ..Options::default()
    };
    let options = Options {
        format: false,
        ..format.clone()
    };
    let mut fs = Fs::mount(MemoryChunks::new(GEOMETRY), format, clock()).unwrap();
    let mut model = Model::new();
    // The model as of the last sync: what a run cut short comes back to.
    let mut synced = model.clone();
    let mut counts = [0usize; 2];

    for step in 0..operations {
        let path = model.likely_path(&mut random);
        let joined = join(&path);
        let context = || {
            format!(
                "seed {seed}, step {step}, path {:?}",
                String::from_utf8_lossy(&joined)
            )
        };
        let ok = match random.below(100) {
            0..=11 => {
                let (exclusive, truncate) = (random.below(3) == 0, random.below(3) == 0);
                let expected = model.create(&path, exclusive, truncate);
                let got = fs
                    .create(ROOT, &joined, 0o644, exclusive, truncate)
                    .map(|(attr, made)| (attr.size, made));
                assert_eq!(got, expected, "create, {}", context());
                got.is_ok()
            }
            12..=31 => {
                let len = random.len();
                let data = random.bytes(len);
                let create = random.below(2) == 0;
                // Sometimes past the end, leaving a hole.
                let size = model.stat(&path, true).map_or(0, |(_, size, _)| size);
                let past = if random.below(4) == 0 { 50_000 } else { 0 };
                let offset = random.below(size + 1 + past);
                let expected = model
                    .write(&path, Some(offset), &data, create)
                    .map(|_| data.len());
                let got = fs.write(ROOT, &joined, offset, &data, create);
                assert_eq!(got, expected, "write, {}", context());
                got.is_ok()
            }
            32..=41 => {
                let len = random.len();
                let data = random.bytes(len);
                let create = random.below(2) == 0;
                let expected = model.write(&path, None, &data, create);
                let got = fs.append(ROOT, &joined, &data, create);
                assert_eq!(got, expected, "append, {}", context());
                got.is_ok()
            }
            42..=46 => {
                let size = random.below(100_000);
                let expected = model.set_size(&path, size);
                let got = fs.set_size(ROOT, &joined, size);
                assert_eq!(got, expected, "set_size, {}", context());
                got.is_ok()
            }
            47..=58 => {
                let (offset, len) = (random.below(150_000), random.len());
                let expected = model.read(&path, offset, len);
                let got = fs.read(ROOT, &joined, offset, len);
                assert!(got == expected, "read, {}", context());
                let follow = random.below(2) == 0;
                let expected = model.stat(&path, follow);
                let got = fs.stat(ROOT, &joined, follow).map(|attr| seen(&attr));
                assert_eq!(got, expected, "stat, {}", context());
                got.is_ok()
            }
            59..=68 => {
                let expected = model.mkdir(&path);
                let got = fs.mkdir(ROOT, &joined, 0o755).map(drop);
                assert_eq!(got, expected, "mkdir, {}", context());
                got.is_ok()
            }
            69..=75 => {
                let expected = model.remove_file(&path);
                let got = fs.remove_file(ROOT, &joined);
                assert_eq!(got, expected, "remove_file, {}", context());
                got.is_ok()
            }
            76..=79 => {
                let expected = model.remove_dir(&path);
                let got = fs.remove_dir(ROOT, &joined);
                assert_eq!(got, expected, "remove_dir, {}", context());
                got.is_ok()
            }
            80..=88 => {
                let to = model.likely_path(&mut random);
                let expected = model.rename(&path, &to);
                let got = fs.rename(ROOT, &joined, ROOT, &join(&to));
                assert_eq!(
                    got,
                    expected,
                    "rename to {:?}, {}",
                    String::from_utf8_lossy(&join(&to)),
                    context()
                );
                got.is_ok()
            }
            89..=92 => {
                let to = model.likely_path(&mut random);
                let expected = model.link(&path, &to);
                let got = fs.link(ROOT, &joined, false, ROOT, &join(&to));
                assert_eq!(
                    got,
                    expected,
                    "link to {:?}, {}",
                    String::from_utf8_lossy(&join(&to)),
                    context()
                );
                got.is_ok()
            }
            93..=95 => {
                let expected = model.symlink(&path);
                let got = fs.symlink(TARGET, ROOT, &joined).map(drop);
                assert_eq!(got, expected, "symlink, {}", context());
                got.is_ok()
            }
            _ => {
                let expected = model.list(&path);
                let got = listing(&mut fs, &joined);
                assert_eq!(got, expected, "list, {}", context());
                got.is_ok()
            }
        };
        counts[usize::from(ok)] += 1;

        match random.below(400) {
            0..=2 => {
                fs.sync().unwrap();
                synced = model.clone();
            }
            3 | 4 => {
                fs = Fs::mount(fs.unmount().unwrap(), options.clone(), clock()).unwrap();
                synced = model.clone();
                sound(&mut fs);
                same_tree(&mut fs, &model, 0, b"");
            }
            5 | 6 => {
                // The run ends here without a sync: what was flushed is what
                // there is.
                let device = fs.abandon().unwrap();
                fs = Fs::mount(device.at_last_flush(), options.clone(), clock()).unwrap();
                model = synced.clone();
                sound(&mut fs);
                same_tree(&mut fs, &model, 0, b"");
            }
            7 => sound(&mut fs),
            _ => {}
        }
    }
    sound(&mut fs);
    let nodes = same_tree(&mut fs, &model, 0, b"");
    let mut fs = Fs::mount(fs.unmount().unwrap(), options, clock()).unwrap();
    sound(&mut fs);
    assert_eq!(same_tree(&mut fs, &model, 0, b""), nodes);
    // The test is no use if nearly everything is refused, or nothing is.
    assert!(
        counts[1] > operations / 4 && counts[0] > operations / 10,
        "{counts:?}"
    );
}

#[test]
fn the_filesystem_matches_a_model_of_one() {
    for seed in 1..=6 {
        run(seed, 2500);
    }
}

/// The same, for longer: `cargo test -p eryx-diskfs --test model -- --ignored`.
#[test]
#[ignore = "takes a few minutes"]
fn the_filesystem_matches_a_model_of_one_for_longer() {
    for seed in 100..140 {
        run(seed, 10_000);
    }
}
