//! What the database holds.

use redb::TableDefinition;

use crate::error::{Errno, Result};

/// An inode number. They are never reused.
pub type Ino = u64;

/// The root directory.
pub const ROOT: Ino = 1;

/// Each inode, by number: see [`Inode::encode`].
pub(crate) const INODES: TableDefinition<'static, u64, &[u8]> = TableDefinition::new("inodes");
/// Each directory entry, by directory and name: the inode it names, and that
/// inode's kind so that a listing needs no second lookup.
pub(crate) const DIRENTS: TableDefinition<'static, (u64, &[u8]), (u64, u8)> =
    TableDefinition::new("dirents");
/// Where a file's bytes are, by inode and offset in the file: the pack's
/// chunk, the offset in the pack, and the length. A range with no extent
/// reads as zeros.
pub(crate) const EXTENTS: TableDefinition<'static, (u64, u64), (u32, u32, u32)> =
    TableDefinition::new("extents");
/// Each pack, by chunk: the bytes written to it, and how many of them an
/// extent still refers to.
pub(crate) const PACKS: TableDefinition<'static, u32, (u32, u32)> = TableDefinition::new("packs");
/// Chunks that held a pack and are free again.
pub(crate) const FREE: TableDefinition<'static, u32, ()> = TableDefinition::new("free");
/// Counters, by name.
pub(crate) const META: TableDefinition<'static, &str, u64> = TableDefinition::new("meta");

/// The next inode number to hand out.
pub(crate) const NEXT_INO: &str = "next-ino";
/// The lowest chunk a pack was ever given: the next new pack goes below it.
pub(crate) const PACK_FLOOR: &str = "pack-floor";
/// The pack that was being filled at the last sync, as its chunk plus one;
/// zero for none.
pub(crate) const TAIL: &str = "tail";

/// Longest name of a directory entry, in bytes.
pub const NAME_MAX: usize = 255;
/// Longest path, or symbolic link target, in bytes.
pub const PATH_MAX: usize = 4096;

/// What an inode is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A symbolic link.
    Symlink,
}

impl Kind {
    pub(crate) fn code(self) -> u8 {
        match self {
            Kind::File => 1,
            Kind::Directory => 2,
            Kind::Symlink => 3,
        }
    }

    pub(crate) fn from_code(code: u8) -> Result<Self> {
        match code {
            1 => Ok(Kind::File),
            2 => Ok(Kind::Directory),
            3 => Ok(Kind::Symlink),
            _ => Err(Errno::Io),
        }
    }
}

/// What `stat` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr {
    /// The inode number.
    pub ino: Ino,
    /// What it is.
    pub kind: Kind,
    /// Permission bits.
    pub mode: u32,
    /// Names that refer to it. For a directory, two plus its subdirectories.
    pub links: u32,
    /// Bytes in a file, or in a link's target. Zero for a directory.
    pub size: u64,
    /// Last access, in nanoseconds since the Unix epoch. Reading does not
    /// update it.
    pub accessed: u64,
    /// Last change of the contents.
    pub modified: u64,
    /// Last change of the inode.
    pub changed: u64,
    /// When it was made. Never changes, so with the inode number it tells a
    /// file from one that later took its name.
    pub created: u64,
}

/// A directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Its name in the directory.
    pub name: Vec<u8>,
    /// What it names.
    pub attr: Attr,
}

/// An inode as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Inode {
    pub(crate) kind: Kind,
    pub(crate) mode: u32,
    pub(crate) links: u32,
    pub(crate) size: u64,
    pub(crate) accessed: u64,
    pub(crate) modified: u64,
    pub(crate) changed: u64,
    pub(crate) created: u64,
    /// For a directory, the directory it is in (the root is in itself). For
    /// a link, its target.
    pub(crate) tail: Tail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tail {
    None,
    Parent(Ino),
    Target(Vec<u8>),
}

const HEADER: usize = 56;

impl Inode {
    pub(crate) fn new(kind: Kind, mode: u32, now: u64) -> Self {
        Self {
            kind,
            mode: mode & 0o7777,
            links: 1,
            size: 0,
            accessed: now,
            modified: now,
            changed: now,
            created: now,
            tail: Tail::None,
        }
    }

    pub(crate) fn attr(&self, ino: Ino) -> Attr {
        Attr {
            ino,
            kind: self.kind,
            mode: self.mode,
            links: self.links,
            size: self.size,
            accessed: self.accessed,
            modified: self.modified,
            changed: self.changed,
            created: self.created,
        }
    }

    /// The directory this directory is in.
    pub(crate) fn parent(&self) -> Result<Ino> {
        match &self.tail {
            Tail::Parent(parent) => Ok(*parent),
            _ => Err(Errno::NotDirectory),
        }
    }

    /// Little-endian: kind (1 byte), 3 zero bytes, mode, links, 4 zero
    /// bytes, size, accessed, modified, changed, created (8 bytes each),
    /// then a directory's parent (8 bytes) or a link's target.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER + 8);
        out.push(self.kind.code());
        out.extend_from_slice(&[0; 3]);
        out.extend_from_slice(&self.mode.to_le_bytes());
        out.extend_from_slice(&self.links.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        for field in [
            self.size,
            self.accessed,
            self.modified,
            self.changed,
            self.created,
        ] {
            out.extend_from_slice(&field.to_le_bytes());
        }
        match &self.tail {
            Tail::None => {}
            Tail::Parent(parent) => out.extend_from_slice(&parent.to_le_bytes()),
            Tail::Target(target) => out.extend_from_slice(target),
        }
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER {
            return Err(Errno::Io);
        }
        let u32_at = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        let u64_at = |at: usize| u64::from(u32_at(at)) | u64::from(u32_at(at + 4)) << 32;
        let kind = Kind::from_code(bytes[0])?;
        let rest = &bytes[HEADER..];
        let tail = match kind {
            Kind::File if rest.is_empty() => Tail::None,
            Kind::Directory if rest.len() == 8 => Tail::Parent(u64_at(HEADER)),
            Kind::Symlink => Tail::Target(rest.to_vec()),
            _ => return Err(Errno::Io),
        };
        Ok(Self {
            kind,
            mode: u32_at(4),
            links: u32_at(8),
            size: u64_at(16),
            accessed: u64_at(24),
            modified: u64_at(32),
            changed: u64_at(40),
            created: u64_at(48),
            tail,
        })
    }
}

/// Whether `name` can be a directory entry's.
pub(crate) fn check_name(name: &[u8]) -> Result<()> {
    if name.len() > NAME_MAX {
        return Err(Errno::NameTooLong);
    }
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0)
    {
        return Err(Errno::Invalid);
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn inodes_round_trip() {
        let mut file = Inode::new(Kind::File, 0o100644, 7);
        file.size = u64::MAX - 1;
        file.links = 3;
        file.modified = 1 << 40;
        assert_eq!(file.mode, 0o644, "only permission bits are kept");
        assert_eq!(Inode::decode(&file.encode()).unwrap(), file);
        assert_eq!(file.encode().len(), 56);

        let mut dir = Inode::new(Kind::Directory, 0o755, 7);
        dir.tail = Tail::Parent(42);
        assert_eq!(Inode::decode(&dir.encode()).unwrap(), dir);
        assert_eq!(dir.parent(), Ok(42));
        assert_eq!(file.parent(), Err(Errno::NotDirectory));

        let mut link = Inode::new(Kind::Symlink, 0o777, 7);
        link.tail = Tail::Target(b"../a/b".to_vec());
        assert_eq!(Inode::decode(&link.encode()).unwrap(), link);

        // What is not an inode is refused, not guessed at.
        assert_eq!(Inode::decode(&file.encode()[..55]), Err(Errno::Io));
        let mut unknown = file.encode();
        unknown[0] = 9;
        assert_eq!(Inode::decode(&unknown), Err(Errno::Io));
        let mut long = file.encode();
        long.push(0);
        assert_eq!(Inode::decode(&long), Err(Errno::Io));
        assert_eq!(Inode::decode(&dir.encode()[..58]), Err(Errno::Io));
    }

    #[test]
    fn names_are_checked() {
        assert_eq!(check_name(b"a"), Ok(()));
        assert_eq!(check_name(&[b'a'; 255]), Ok(()));
        assert_eq!(check_name("né".as_bytes()), Ok(()));
        assert_eq!(check_name(&[b'a'; 256]), Err(Errno::NameTooLong));
        for bad in [&b""[..], b".", b"..", b"a/b", b"a\0"] {
            assert_eq!(check_name(bad), Err(Errno::Invalid));
        }
    }
}
