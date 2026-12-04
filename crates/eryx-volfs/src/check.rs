//! Checking that a filesystem is consistent.

use std::collections::{BTreeMap, HashMap};

use redb::ReadableTable;

use crate::device::Chunks;
use crate::error::{Errno, Result};
use crate::fs::{Db, Fs, io};
use crate::schema::{
    DIRENTS, EXTENTS, FREE, INODES, Ino, Inode, Kind, META, NEXT_INO, PACK_FLOOR, PACKS, ROOT,
    TAIL, Tail,
};

/// Everything the check reads, from either kind of transaction.
struct Tables<I, D, E, P, F, M> {
    inodes: I,
    dirents: D,
    extents: E,
    packs: P,
    free: F,
    meta: M,
}

impl<D: Chunks + Send + 'static> Fs<D> {
    /// Check the filesystem against everything that must hold of it: that
    /// every name leads to an inode of the kind it says, every inode has the
    /// names it counts and no others, every directory knows where it is,
    /// every extent lies in a pack that holds it, and the packs' counts of
    /// what is in use add up. Returns what is wrong, one line for each
    /// problem; nothing if the filesystem is sound.
    ///
    /// With `data`, every pack is read too.
    ///
    /// # Errors
    ///
    /// [`Errno::Io`] if the volume can't be read.
    pub fn check(&mut self, data: bool) -> Result<Vec<String>> {
        self.ensure_open()?;
        let slot_bytes = self.packs.slot_bytes;
        let (chunks, pack_floor) = {
            let slots = self.shared.lock();
            (slots.geometry().chunk_count, slots.pack_floor())
        };
        let found = match &self.db {
            Db::Reading { txn, .. } => (|| {
                Ok(Tables {
                    inodes: txn.open_table(INODES).map_err(io)?,
                    dirents: txn.open_table(DIRENTS).map_err(io)?,
                    extents: txn.open_table(EXTENTS).map_err(io)?,
                    packs: txn.open_table(PACKS).map_err(io)?,
                    free: txn.open_table(FREE).map_err(io)?,
                    meta: txn.open_table(META).map_err(io)?,
                })
            })()
            .and_then(|t| inspect(&t, slot_bytes, chunks, pack_floor)),
            Db::Writing { txn, .. } => (|| {
                Ok(Tables {
                    inodes: txn.open_table(INODES).map_err(io)?,
                    dirents: txn.open_table(DIRENTS).map_err(io)?,
                    extents: txn.open_table(EXTENTS).map_err(io)?,
                    packs: txn.open_table(PACKS).map_err(io)?,
                    free: txn.open_table(FREE).map_err(io)?,
                    meta: txn.open_table(META).map_err(io)?,
                })
            })()
            .and_then(|t| inspect(&t, slot_bytes, chunks, pack_floor)),
            Db::Closed => Err(Errno::Io),
        };
        let (mut problems, packs) = self.after_read(found)?;
        if data {
            for (chunk, used) in packs {
                match self.packs.bytes(&self.shared, chunk, 0, used) {
                    Ok(_) => {}
                    Err(_) => problems.push(format!("pack {chunk} does not hold its {used} bytes")),
                }
            }
        }
        Ok(problems)
    }
}

/// What is wrong, and each pack's chunk with the bytes written to it.
type Found = (Vec<String>, Vec<(u32, u32)>);

/// What is wrong with the tables, and each pack with the bytes written to
/// it.
fn inspect<I, D, E, P, F, M>(
    t: &Tables<I, D, E, P, F, M>,
    slot_bytes: usize,
    chunks: u32,
    mounted_floor: u32,
) -> Result<Found>
where
    I: ReadableTable<u64, &'static [u8]>,
    D: ReadableTable<(u64, &'static [u8]), (u64, u8)>,
    E: ReadableTable<(u64, u64), (u32, u32, u32)>,
    P: ReadableTable<u32, (u32, u32)>,
    F: ReadableTable<u32, ()>,
    M: ReadableTable<&'static str, u64>,
{
    let mut problems = Vec::new();
    let mut problem = |line: String| {
        // A filesystem this broken needs no more lines to say so.
        if problems.len() < 100 {
            problems.push(line);
        }
    };

    let mut inodes: HashMap<Ino, Inode> = HashMap::new();
    for entry in t.inodes.iter().map_err(io)? {
        let (ino, stored) = entry.map_err(io)?;
        match Inode::decode(stored.value()) {
            Ok(inode) => {
                inodes.insert(ino.value(), inode);
            }
            Err(_) => problem(format!("inode {} is not an inode", ino.value())),
        }
    }
    let counter = |name: &str| -> Result<Option<u64>> {
        Ok(t.meta.get(name).map_err(io)?.map(|value| value.value()))
    };
    let next_ino = counter(NEXT_INO)?;
    match (next_ino, inodes.keys().max()) {
        (None, _) => problem("no inode counter".to_string()),
        (Some(next), Some(highest)) if next <= *highest => {
            problem(format!(
                "the next inode, {next}, is not past inode {highest}"
            ));
        }
        _ => {}
    }

    // Names: each leads to an inode of the kind it says.
    let mut names: HashMap<Ino, u32> = HashMap::new();
    let mut subdirectories: HashMap<Ino, u32> = HashMap::new();
    let mut parents: HashMap<Ino, Ino> = HashMap::new();
    for entry in t.dirents.iter().map_err(io)? {
        let (key, value) = entry.map_err(io)?;
        let (dir, name) = key.value();
        let (ino, kind) = value.value();
        let shown = String::from_utf8_lossy(name).into_owned();
        if crate::schema::check_name(name).is_err() {
            problem(format!("in directory {dir}, {shown:?} is not a name"));
        }
        match inodes.get(&dir) {
            Some(inode) if inode.kind == Kind::Directory => {}
            Some(_) => problem(format!(
                "{shown:?} is in inode {dir}, which is not a directory"
            )),
            None => problem(format!(
                "{shown:?} is in directory {dir}, which does not exist"
            )),
        }
        let Some(inode) = inodes.get(&ino) else {
            problem(format!(
                "{shown:?} in directory {dir} names inode {ino}, which does not exist"
            ));
            continue;
        };
        if Kind::from_code(kind) != Ok(inode.kind) {
            problem(format!(
                "{shown:?} in directory {dir} has the wrong kind for inode {ino}"
            ));
        }
        *names.entry(ino).or_default() += 1;
        if inode.kind == Kind::Directory {
            *subdirectories.entry(dir).or_default() += 1;
            if parents.insert(ino, dir).is_some() {
                problem(format!("directory {ino} has more than one name"));
            }
        }
    }

    // Inodes: each has the names it counts, and a directory knows where it is.
    for (ino, inode) in &inodes {
        let named = names.get(ino).copied().unwrap_or(0);
        match inode.kind {
            Kind::Directory => {
                let expected = 2 + subdirectories.get(ino).copied().unwrap_or(0);
                if inode.links != expected {
                    problem(format!(
                        "directory {ino} counts {} links and has {expected}",
                        inode.links
                    ));
                }
                let parent = if *ino == ROOT {
                    Some(&ROOT)
                } else {
                    parents.get(ino)
                };
                match (&inode.tail, parent) {
                    (Tail::Parent(recorded), Some(actual)) if recorded == actual => {}
                    (_, None) => problem(format!("directory {ino} has no name")),
                    _ => problem(format!("directory {ino} is not where it says it is")),
                }
                if *ino == ROOT && named != 0 {
                    problem("the root has a name".to_string());
                }
            }
            Kind::File | Kind::Symlink => {
                if inode.links != named || named == 0 {
                    problem(format!(
                        "inode {ino} counts {} links and has {named}",
                        inode.links
                    ));
                }
                if let Tail::Target(target) = &inode.tail
                    && inode.size != target.len() as u64
                {
                    problem(format!("link {ino} has the wrong size"));
                }
            }
        }
    }
    if !inodes.contains_key(&ROOT) {
        problem("there is no root directory".to_string());
    }
    // A directory that only its own subtree names is cut off from the root.
    for start in inodes
        .iter()
        .filter(|(_, i)| i.kind == Kind::Directory)
        .map(|(ino, _)| *ino)
    {
        let (mut at, mut steps) = (start, 0);
        while at != ROOT {
            steps += 1;
            match parents.get(&at) {
                Some(parent) if steps <= inodes.len() => at = *parent,
                _ => {
                    problem(format!("directory {start} is not reachable from the root"));
                    break;
                }
            }
        }
    }

    // Packs, and the extents that lie in them.
    let mut packs: BTreeMap<u32, (u32, u32)> = BTreeMap::new();
    for entry in t.packs.iter().map_err(io)? {
        let (chunk, value) = entry.map_err(io)?;
        packs.insert(chunk.value(), value.value());
    }
    let floor = counter(PACK_FLOOR)?.unwrap_or(0);
    if floor != u64::from(mounted_floor) {
        problem(format!(
            "the pack floor is {floor} and {mounted_floor} is in use"
        ));
    }
    match packs.keys().next() {
        Some(lowest) if u64::from(*lowest) != floor => {
            problem(format!(
                "the lowest pack is {lowest} and the pack floor {floor}"
            ));
        }
        None if floor != u64::from(chunks) => {
            problem(format!("there are no packs and the pack floor is {floor}"));
        }
        _ => {}
    }
    let mut live: HashMap<u32, u64> = HashMap::new();
    let mut previous: Option<(Ino, u64)> = None;
    for entry in t.extents.iter().map_err(io)? {
        let (key, value) = entry.map_err(io)?;
        let (ino, offset) = key.value();
        let (chunk, start, len) = value.value();
        let end = offset.checked_add(u64::from(len));
        match inodes.get(&ino) {
            Some(inode) if inode.kind == Kind::File => {
                if end.is_none_or(|end| end > inode.size) {
                    problem(format!(
                        "an extent of file {ino} at {offset} is past its end"
                    ));
                }
            }
            Some(_) => problem(format!("inode {ino} has an extent and is not a file")),
            None => problem(format!(
                "an extent belongs to inode {ino}, which does not exist"
            )),
        }
        if len == 0 {
            problem(format!("file {ino} has an empty extent at {offset}"));
        }
        if let Some((before, before_end)) = previous
            && before == ino
            && before_end > offset
        {
            problem(format!("extents of file {ino} overlap at {offset}"));
        }
        previous = Some((ino, end.unwrap_or(u64::MAX)));
        match packs.get(&chunk) {
            Some((used, _)) if u64::from(start) + u64::from(len) <= u64::from(*used) => {}
            Some(_) => problem(format!("an extent of file {ino} reaches past pack {chunk}")),
            None => problem(format!(
                "an extent of file {ino} is in chunk {chunk}, which is no pack"
            )),
        }
        *live.entry(chunk).or_default() += u64::from(len);
    }
    for (chunk, (used, counted)) in &packs {
        let found = live.get(chunk).copied().unwrap_or(0);
        if u64::from(*counted) != found {
            problem(format!(
                "pack {chunk} counts {counted} bytes in use and has {found}"
            ));
        }
        if *used as usize > slot_bytes || counted > used {
            problem(format!("pack {chunk} holds more than fits"));
        }
        if found == 0 {
            problem(format!("pack {chunk} is kept and nothing uses it"));
        }
        if u64::from(*chunk) < floor || *chunk >= chunks {
            problem(format!(
                "pack {chunk} is outside the packs' part of the volume"
            ));
        }
    }
    for entry in t.free.iter().map_err(io)? {
        let chunk = entry.map_err(io)?.0.value();
        if packs.contains_key(&chunk) {
            problem(format!("chunk {chunk} is free and a pack"));
        }
        if u64::from(chunk) <= floor || chunk >= chunks {
            problem(format!(
                "free chunk {chunk} is outside the packs' part of the volume"
            ));
        }
    }
    match counter(TAIL)? {
        None => problem("no tail counter".to_string()),
        Some(0) => {}
        Some(tail) => {
            if !u32::try_from(tail - 1).is_ok_and(|chunk| packs.contains_key(&chunk)) {
                problem(format!("the tail pack, chunk {}, is no pack", tail - 1));
            }
        }
    }
    Ok((
        problems,
        packs
            .into_iter()
            .map(|(chunk, (used, _))| (chunk, used))
            .collect(),
    ))
}
