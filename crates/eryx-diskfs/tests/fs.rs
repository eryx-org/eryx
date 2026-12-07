//! What the filesystem does, operation by operation.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use eryx_diskfs::{Chunks, Errno, Fs, Geometry, Kind, MemoryChunks, Options, ROOT};

/// 64 KiB of data a chunk, 256 chunks: small enough that a few hundred
/// kilobytes cross packs.
const GEOMETRY: Geometry = Geometry {
    chunk_max: 64 * 1024 + 1,
    chunk_count: 256,
};
const SLOT: usize = 64 * 1024;

type TestFs = Fs<MemoryChunks>;

/// A clock that moves a millisecond every time it is read.
fn clock() -> impl FnMut() -> u64 + Send + 'static {
    let mut now = 1_700_000_000_000_000_000u64;
    move || {
        now += 1_000_000;
        now
    }
}

fn format(geometry: Geometry) -> TestFs {
    let options = Options {
        format: true,
        ..Options::default()
    };
    Fs::mount(MemoryChunks::new(geometry), options, clock()).unwrap()
}

fn fresh() -> TestFs {
    format(GEOMETRY)
}

fn mount(device: MemoryChunks) -> TestFs {
    Fs::mount(device, Options::default(), clock()).unwrap()
}

fn remount(fs: TestFs) -> TestFs {
    mount(fs.unmount().unwrap())
}

#[track_caller]
fn sound(fs: &mut TestFs) {
    assert_eq!(fs.check(true).unwrap(), Vec::<String>::new());
}

/// Bytes that don't compress, different for every seed.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn put(fs: &mut TestFs, path: &str, data: &[u8]) {
    fs.create(ROOT, path.as_bytes(), 0o644, false, true)
        .unwrap();
    assert_eq!(
        fs.write(ROOT, path.as_bytes(), 0, data, false).unwrap(),
        data.len()
    );
}

/// Write to the end of the file at `path`, `piece` bytes at a time, until
/// the disk has no room for another piece. Returns what was written.
fn fill(fs: &mut TestFs, path: &str, seed: u64, piece: usize) -> Vec<u8> {
    let mut written = Vec::new();
    loop {
        let data = noise(seed + written.len() as u64, piece);
        match fs.write(ROOT, path.as_bytes(), written.len() as u64, &data, true) {
            Ok(n) => {
                assert_eq!(n, piece);
                written.extend(data);
            }
            Err(e) => {
                assert_eq!(e, Errno::NoSpace);
                return written;
            }
        }
    }
}

fn get(fs: &mut TestFs, path: &str) -> Vec<u8> {
    let size = fs.stat(ROOT, path.as_bytes(), true).unwrap().size as usize;
    let data = fs.read(ROOT, path.as_bytes(), 0, size + 10).unwrap();
    assert_eq!(data.len(), size);
    data
}

fn names(fs: &mut TestFs, path: &str) -> Vec<String> {
    fs.list(ROOT, path.as_bytes(), None, usize::MAX)
        .unwrap()
        .into_iter()
        .map(|e| String::from_utf8(e.name).unwrap())
        .collect()
}

#[test]
fn an_empty_disk_is_formatted_only_when_asked() {
    let empty = || MemoryChunks::new(GEOMETRY);
    let try_mount = |options| Fs::mount(empty(), options, clock()).map(|_| ());
    assert_eq!(try_mount(Options::default()), Err(Errno::NotFormatted));
    let read_only = Options {
        read_only: true,
        format: true,
        ..Options::default()
    };
    assert_eq!(try_mount(read_only), Err(Errno::NotFormatted));

    let mut fs = fresh();
    let root = fs.stat(ROOT, b"", true).unwrap();
    assert_eq!(
        (root.ino, root.kind, root.mode, root.links),
        (ROOT, Kind::Directory, 0o755, 2)
    );
    assert!(names(&mut fs, "").is_empty());
    sound(&mut fs);

    // A formatted disk is a version of its own: it mounts without the flag.
    let device = fs.abandon().unwrap();
    assert!(!device.changed_since_flush());
    let mut fs = mount(device);
    sound(&mut fs);
    let usage = fs.usage().unwrap();
    assert_eq!(
        (usage.inodes, usage.pack_chunks, usage.live_bytes),
        (1, 0, 0)
    );
    assert_eq!(usage.chunk_bytes, SLOT as u64);
}

#[test]
fn files_hold_what_was_written() {
    let mut fs = fresh();
    let (attr, made) = fs.create(ROOT, b"a", 0o600, true, false).unwrap();
    assert!(made);
    assert_eq!(
        (attr.kind, attr.mode, attr.links, attr.size),
        (Kind::File, 0o600, 1, 0)
    );
    assert_eq!(fs.read(ROOT, b"a", 0, 10).unwrap(), b"");

    assert_eq!(fs.write(ROOT, b"a", 0, b"hello world", false).unwrap(), 11);
    assert_eq!(get(&mut fs, "a"), b"hello world");
    // Part of it, and nothing past the end.
    assert_eq!(fs.read(ROOT, b"a", 6, 3).unwrap(), b"wor");
    assert_eq!(fs.read(ROOT, b"a", 6, 100).unwrap(), b"world");
    assert_eq!(fs.read(ROOT, b"a", 11, 5).unwrap(), b"");
    assert_eq!(fs.read(ROOT, b"a", u64::MAX, 5).unwrap(), b"");

    // Written over in the middle, at the end, and past it.
    fs.write(ROOT, b"a", 6, b"W", false).unwrap();
    assert_eq!(get(&mut fs, "a"), b"hello World");
    fs.write(ROOT, b"a", 9, b"ms!", false).unwrap();
    assert_eq!(get(&mut fs, "a"), b"hello Worms!");
    assert_eq!(fs.append(ROOT, b"a", b"!!", false).unwrap(), 14);
    fs.write(ROOT, b"a", 16, b"x", false).unwrap();
    assert_eq!(get(&mut fs, "a"), b"hello Worms!!!\0\0x");

    // Cut short, and lengthened with zeros.
    fs.set_size(ROOT, b"a", 4).unwrap();
    assert_eq!(get(&mut fs, "a"), b"hell");
    fs.set_size(ROOT, b"a", 6).unwrap();
    assert_eq!(get(&mut fs, "a"), b"hell\0\0");
    fs.write(ROOT, b"a", 5, b"o", false).unwrap();
    assert_eq!(get(&mut fs, "a"), b"hell\0o");

    // Writing nothing changes nothing, not even the length.
    assert_eq!(fs.write(ROOT, b"a", 100, b"", false).unwrap(), 0);
    assert_eq!(fs.stat(ROOT, b"a", true).unwrap().size, 6);
    assert_eq!(
        fs.write(ROOT, b"a", u64::MAX, b"x", false),
        Err(Errno::TooBig)
    );
    sound(&mut fs);
    let mut fs = remount(fs);
    assert_eq!(get(&mut fs, "a"), b"hell\0o");
    sound(&mut fs);
}

#[test]
fn a_file_crosses_packs_and_keeps_its_holes() {
    let mut fs = fresh();
    let data = noise(1, 5 * SLOT + 1234);
    put(&mut fs, "big", &data);
    assert_eq!(get(&mut fs, "big"), data);
    assert_eq!(fs.usage().unwrap().pack_chunks, 6);

    // A megabyte in, with nothing before it: the gap takes no space.
    fs.create(ROOT, b"sparse", 0o644, true, false).unwrap();
    fs.write(ROOT, b"sparse", 1 << 20, b"end", false).unwrap();
    assert_eq!(fs.usage().unwrap().pack_chunks, 6);
    let sparse = get(&mut fs, "sparse");
    assert_eq!(sparse.len(), (1 << 20) + 3);
    assert!(sparse[..1 << 20].iter().all(|b| *b == 0));
    assert_eq!(&sparse[1 << 20..], b"end");

    // Written over across a pack boundary.
    let patch = noise(2, SLOT);
    fs.write(ROOT, b"big", SLOT as u64 - 100, &patch, false)
        .unwrap();
    let mut expected = data.clone();
    expected[SLOT - 100..2 * SLOT - 100].copy_from_slice(&patch);
    assert_eq!(get(&mut fs, "big"), expected);
    // Read in pieces that don't line up with anything.
    let mut pieces = Vec::new();
    let mut offset = 0;
    while offset < expected.len() {
        let piece = fs.read(ROOT, b"big", offset as u64, 7919).unwrap();
        offset += piece.len();
        pieces.extend(piece);
    }
    assert_eq!(pieces, expected);
    sound(&mut fs);

    let mut fs = remount(fs);
    assert_eq!(get(&mut fs, "big"), expected);
    assert_eq!(get(&mut fs, "sparse"), sparse);
    sound(&mut fs);
}

#[test]
fn files_written_in_turn_keep_their_own_bytes() {
    let mut fs = fresh();
    // Each write carries on where the last one stopped in the pack, and at
    // the offset where another file's write stopped.
    fs.write(ROOT, b"a", 0, b"aaaa", true).unwrap();
    fs.write(ROOT, b"b", 4, b"bbbb", true).unwrap();
    fs.write(ROOT, b"a", 8, b"AAAA", false).unwrap();
    fs.write(ROOT, b"b", 8, b"BBBB", false).unwrap();
    fs.write(ROOT, b"c", 12, b"cccc", true).unwrap();
    assert_eq!(get(&mut fs, "a"), b"aaaa\0\0\0\0AAAA");
    assert_eq!(get(&mut fs, "b"), b"\0\0\0\0bbbbBBBB");
    assert_eq!(get(&mut fs, "c"), b"\0\0\0\0\0\0\0\0\0\0\0\0cccc");

    // One file written in pieces is one extent as long as nothing comes
    // between, however many pieces.
    for i in 0..100u8 {
        fs.append(ROOT, b"log", &[i; 10], true).unwrap();
    }
    let expected: Vec<u8> = (0..100u8).flat_map(|i| [i; 10]).collect();
    assert_eq!(get(&mut fs, "log"), expected);
    sound(&mut fs);
    let mut fs = remount(fs);
    assert_eq!(get(&mut fs, "log"), expected);
    assert_eq!(get(&mut fs, "b"), b"\0\0\0\0bbbbBBBB");
    sound(&mut fs);
}

#[test]
fn create_takes_what_is_there_unless_exclusive() {
    let mut fs = fresh();
    put(&mut fs, "f", b"data");
    fs.mkdir(ROOT, b"d", 0o755).unwrap();

    let (attr, made) = fs.create(ROOT, b"f", 0o644, false, false).unwrap();
    assert!(!made);
    assert_eq!(attr.size, 4);
    assert_eq!(
        fs.create(ROOT, b"f", 0o644, true, false),
        Err(Errno::Exists)
    );
    assert_eq!(
        fs.create(ROOT, b"d", 0o644, true, false),
        Err(Errno::Exists)
    );
    assert_eq!(
        fs.create(ROOT, b"d", 0o644, false, false),
        Err(Errno::IsDirectory)
    );
    // Truncating an existing file empties it.
    let (attr, made) = fs.create(ROOT, b"f", 0o644, false, true).unwrap();
    assert_eq!((attr.size, made), (0, false));

    // Writing makes the file only when asked to.
    assert_eq!(fs.write(ROOT, b"new", 0, b"x", false), Err(Errno::NotFound));
    assert_eq!(fs.append(ROOT, b"new", b"x", false), Err(Errno::NotFound));
    assert_eq!(fs.write(ROOT, b"new", 2, b"x", true).unwrap(), 1);
    assert_eq!(get(&mut fs, "new"), b"\0\0x");
    assert_eq!(fs.append(ROOT, b"log", b"one\n", true).unwrap(), 4);
    assert_eq!(fs.append(ROOT, b"log", b"two\n", true).unwrap(), 8);
    assert_eq!(get(&mut fs, "log"), b"one\ntwo\n");

    // Only a file can be read, written or resized.
    assert_eq!(fs.read(ROOT, b"d", 0, 1), Err(Errno::IsDirectory));
    assert_eq!(fs.write(ROOT, b"d", 0, b"x", true), Err(Errno::IsDirectory));
    assert_eq!(fs.set_size(ROOT, b"d", 0), Err(Errno::IsDirectory));
    assert_eq!(fs.set_size(ROOT, b"missing", 0), Err(Errno::NotFound));
    // And only in a directory that exists.
    assert_eq!(
        fs.create(ROOT, b"no/f", 0o644, false, false),
        Err(Errno::NotFound)
    );
    assert_eq!(
        fs.create(ROOT, b"f/f", 0o644, false, false),
        Err(Errno::NotDirectory)
    );
    sound(&mut fs);
}

#[test]
fn directories_nest_list_in_order_and_go_when_empty() {
    let mut fs = fresh();
    let attr = fs.mkdir(ROOT, b"a", 0o700).unwrap();
    assert_eq!(
        (attr.kind, attr.mode, attr.links),
        (Kind::Directory, 0o700, 2)
    );
    fs.mkdir(ROOT, b"a/b", 0o755).unwrap();
    fs.mkdir(ROOT, b"a/b/c", 0o755).unwrap();
    fs.mkdir(attr.ino, b"z", 0o755).unwrap();
    put(&mut fs, "a/f", b"x");
    // Two subdirectories: four links.
    assert_eq!(fs.stat(ROOT, b"a", true).unwrap().links, 4);
    assert_eq!(fs.stat(ROOT, b"", true).unwrap().links, 3);

    assert_eq!(fs.mkdir(ROOT, b"a", 0o755), Err(Errno::Exists));
    assert_eq!(fs.mkdir(ROOT, b"a/f", 0o755), Err(Errno::Exists));
    assert_eq!(fs.mkdir(ROOT, b"missing/x", 0o755), Err(Errno::NotFound));
    assert_eq!(fs.mkdir(ROOT, b"a/f/x", 0o755), Err(Errno::NotDirectory));
    assert_eq!(fs.mkdir(ROOT, b"", 0o755), Err(Errno::Exists));

    // Entries come in name order, a page at a time.
    for name in ["10", "2", "Z", "b", "é"] {
        put(&mut fs, &format!("a/b/{name}"), name.as_bytes());
    }
    assert_eq!(names(&mut fs, "a/b"), ["10", "2", "Z", "b", "c", "é"]);
    let page = fs.list(ROOT, b"a/b", None, 2).unwrap();
    assert_eq!(page.len(), 2);
    assert_eq!(
        (
            page[1].name.as_slice(),
            page[1].attr.kind,
            page[1].attr.size
        ),
        (&b"2"[..], Kind::File, 1)
    );
    let page = fs.list(ROOT, b"a/b", Some(b"2"), 3).unwrap();
    assert_eq!(
        page.iter().map(|e| e.name.clone()).collect::<Vec<_>>(),
        [&b"Z"[..], b"b", b"c"]
    );
    assert_eq!(page[2].attr.kind, Kind::Directory);
    assert_eq!(fs.list(ROOT, b"a/b", Some("é".as_bytes()), 3).unwrap(), []);
    assert_eq!(fs.list(ROOT, b"a/f", None, 9), Err(Errno::NotDirectory));
    assert_eq!(fs.list(ROOT, b"nope", None, 9), Err(Errno::NotFound));

    assert_eq!(fs.remove_dir(ROOT, b"a/b"), Err(Errno::NotEmpty));
    assert_eq!(fs.remove_dir(ROOT, b"a/f"), Err(Errno::NotDirectory));
    assert_eq!(fs.remove_dir(ROOT, b"a/nope"), Err(Errno::NotFound));
    assert_eq!(fs.remove_dir(ROOT, b""), Err(Errno::Invalid));
    assert_eq!(fs.remove_dir(ROOT, b"a/b/."), Err(Errno::Invalid));
    assert_eq!(fs.remove_file(ROOT, b"a/b"), Err(Errno::IsDirectory));
    fs.remove_dir(ROOT, b"a/b/c").unwrap();
    fs.remove_dir(ROOT, b"a/z/").unwrap();
    assert_eq!(fs.stat(ROOT, b"a", true).unwrap().links, 3);
    assert_eq!(fs.stat(ROOT, b"a/z", true), Err(Errno::NotFound));
    sound(&mut fs);
}

#[test]
fn paths_are_resolved_inside_the_disk() {
    let mut fs = fresh();
    let a = fs.mkdir(ROOT, b"a", 0o755).unwrap().ino;
    let b = fs.mkdir(ROOT, b"a/b", 0o755).unwrap().ino;
    put(&mut fs, "a/b/f", b"data");
    let f = fs.stat(ROOT, b"a/b/f", true).unwrap().ino;

    for path in [
        "a/b/f",
        "a//b/./f",
        "./a/b/../b/f",
        "/a/b/f",
        "a/b/../../a/b/f",
    ] {
        assert_eq!(
            fs.stat(ROOT, path.as_bytes(), true).unwrap().ino,
            f,
            "{path}"
        );
    }
    // From another directory, and back up out of it.
    assert_eq!(fs.stat(b, b"f", true).unwrap().ino, f);
    assert_eq!(fs.stat(b, b"..", true).unwrap().ino, a);
    assert_eq!(fs.stat(b, b"../..", true).unwrap().ino, ROOT);
    // The root is its own parent: there is nothing above the disk.
    assert_eq!(fs.stat(b, b"../../../../a", true).unwrap().ino, a);
    assert_eq!(fs.stat(b, b"/a", true).unwrap().ino, a);
    // An empty path is where it starts.
    assert_eq!(fs.stat(b, b"", true).unwrap().ino, b);
    assert_eq!(fs.stat(f, b"", true).unwrap().ino, f);

    // A slash after a name says it is a directory.
    assert_eq!(fs.stat(ROOT, b"a/b/", true).unwrap().ino, b);
    assert_eq!(fs.stat(ROOT, b"a/b/f/", true), Err(Errno::NotDirectory));
    assert_eq!(fs.stat(ROOT, b"a/b/f/x", true), Err(Errno::NotDirectory));
    assert_eq!(fs.stat(f, b"x", true), Err(Errno::NotDirectory));
    assert_eq!(fs.stat(ROOT, b"a/x/f", true), Err(Errno::NotFound));
    assert_eq!(fs.stat(999, b"", true), Err(Errno::NotFound));
    // Also where nothing is yet: only a directory can be made there.
    assert_eq!(
        fs.create(ROOT, b"a/new/", 0o644, false, false),
        Err(Errno::IsDirectory)
    );
    assert_eq!(
        fs.write(ROOT, b"a/new/", 0, b"x", true),
        Err(Errno::IsDirectory)
    );
    assert_eq!(
        fs.append(ROOT, b"a/new/", b"x", true),
        Err(Errno::IsDirectory)
    );
    assert_eq!(fs.replace(ROOT, b"a/new/", 1), Err(Errno::IsDirectory));
    assert_eq!(
        fs.rename(ROOT, b"a/b/f", ROOT, b"a/new/"),
        Err(Errno::NotDirectory)
    );
    assert_eq!(fs.symlink(b"b", ROOT, b"a/new/"), Err(Errno::NotDirectory));
    assert_eq!(
        fs.link(ROOT, b"a/b/f", false, ROOT, b"a/new/"),
        Err(Errno::NotDirectory)
    );
    assert_eq!(fs.stat(ROOT, b"a/new", true), Err(Errno::NotFound));
    // A directory can, by making it or by renaming one.
    let made = fs.mkdir(ROOT, b"a/new/", 0o755).unwrap().ino;
    fs.rename(ROOT, b"a/new/", ROOT, b"a/moved/").unwrap();
    assert_eq!(fs.stat(ROOT, b"a/moved/", true).unwrap().ino, made);
    fs.remove_dir(ROOT, b"a/moved/").unwrap();

    // Names and paths have a longest length, and no NUL in them.
    let long = vec![b'n'; 255];
    fs.create(ROOT, &long, 0o644, true, false).unwrap();
    assert_eq!(fs.stat(ROOT, &long, true).unwrap().kind, Kind::File);
    let longer = vec![b'n'; 256];
    assert_eq!(
        fs.create(ROOT, &longer, 0o644, true, false),
        Err(Errno::NameTooLong)
    );
    assert_eq!(fs.stat(ROOT, &longer, true), Err(Errno::NameTooLong));
    assert_eq!(
        fs.stat(ROOT, &vec![b'/'; 4097], true),
        Err(Errno::NameTooLong)
    );
    assert_eq!(fs.stat(ROOT, &vec![b'/'; 4096], true).unwrap().ino, ROOT);
    assert_eq!(
        fs.create(ROOT, b"a\0b", 0o644, true, false),
        Err(Errno::Invalid)
    );
    assert_eq!(
        fs.create(ROOT, b"a/..", 0o644, true, false),
        Err(Errno::Exists)
    );
    sound(&mut fs);
}

#[test]
fn symbolic_links_are_followed_where_a_path_goes_through_them() {
    let mut fs = fresh();
    fs.mkdir(ROOT, b"dir", 0o755).unwrap();
    fs.mkdir(ROOT, b"dir/sub", 0o755).unwrap();
    put(&mut fs, "dir/f", b"data");

    let link = fs.symlink(b"dir/f", ROOT, b"to-file").unwrap();
    assert_eq!((link.kind, link.size, link.mode), (Kind::Symlink, 5, 0o777));
    fs.symlink(b"dir", ROOT, b"to-dir").unwrap();
    fs.symlink(b"../f", ROOT, b"dir/sub/up").unwrap();
    fs.symlink(b"/dir/f", ROOT, b"dir/sub/absolute").unwrap();
    fs.symlink(b"nowhere", ROOT, b"dangling").unwrap();
    fs.symlink(b"to-dir/sub/", ROOT, b"to-sub").unwrap();

    assert_eq!(fs.read_link(ROOT, b"to-file").unwrap(), b"dir/f");
    assert_eq!(fs.read_link(ROOT, b"dir/f"), Err(Errno::Invalid));
    assert_eq!(fs.read_link(ROOT, b"nope"), Err(Errno::NotFound));

    // At the end of a path a link is followed only when asked.
    let file = fs.stat(ROOT, b"dir/f", true).unwrap().ino;
    assert_eq!(fs.stat(ROOT, b"to-file", false).unwrap().ino, link.ino);
    assert_eq!(fs.stat(ROOT, b"to-file", true).unwrap().ino, file);
    // In the middle it always is.
    assert_eq!(fs.stat(ROOT, b"to-dir/f", false).unwrap().ino, file);
    assert_eq!(fs.stat(ROOT, b"to-dir/sub/up", true).unwrap().ino, file);
    assert_eq!(
        fs.stat(ROOT, b"to-dir/sub/absolute", true).unwrap().ino,
        file
    );
    assert_eq!(fs.stat(ROOT, b"to-sub/up", true).unwrap().ino, file);
    // A slash after a link's name follows it too.
    assert_eq!(
        fs.stat(ROOT, b"to-dir/", false).unwrap().kind,
        Kind::Directory
    );
    assert_eq!(fs.stat(ROOT, b"to-file/", false), Err(Errno::NotDirectory));
    // `..` after a link is the parent of where the link leads.
    let dir = fs.stat(ROOT, b"dir", true).unwrap().ino;
    assert_eq!(fs.stat(ROOT, b"to-sub/..", true).unwrap().ino, dir);

    assert_eq!(get(&mut fs, "to-file"), b"data");
    fs.write(ROOT, b"to-file", 0, b"DATA", false).unwrap();
    assert_eq!(get(&mut fs, "dir/f"), b"DATA");
    assert_eq!(names(&mut fs, "to-dir"), ["f", "sub"]);

    assert_eq!(fs.stat(ROOT, b"dangling", true), Err(Errno::NotFound));
    assert_eq!(
        fs.stat(ROOT, b"dangling", false).unwrap().kind,
        Kind::Symlink
    );
    // Making a file through a link that leads nowhere makes its target.
    let (made, _) = fs.create(ROOT, b"dangling", 0o644, false, false).unwrap();
    assert_eq!(fs.stat(ROOT, b"nowhere", true).unwrap().ino, made.ino);
    // Exclusively, the link itself is in the way.
    assert_eq!(
        fs.create(ROOT, b"to-file", 0o644, true, false),
        Err(Errno::Exists)
    );
    assert_eq!(fs.mkdir(ROOT, b"to-file", 0o755), Err(Errno::Exists));
    assert_eq!(fs.symlink(b"x", ROOT, b"to-file"), Err(Errno::Exists));

    // Removing or renaming a link leaves what it points at.
    fs.rename(ROOT, b"to-file", ROOT, b"renamed").unwrap();
    assert_eq!(fs.read_link(ROOT, b"renamed").unwrap(), b"dir/f");
    fs.remove_file(ROOT, b"renamed").unwrap();
    fs.remove_file(ROOT, b"to-dir").unwrap();
    assert_eq!(get(&mut fs, "dir/f"), b"DATA");

    // Links in a circle end.
    fs.symlink(b"loop-b", ROOT, b"loop-a").unwrap();
    fs.symlink(b"loop-a", ROOT, b"loop-b").unwrap();
    assert_eq!(fs.stat(ROOT, b"loop-a", true), Err(Errno::Loop));
    assert_eq!(fs.stat(ROOT, b"loop-a/x", false), Err(Errno::Loop));
    assert_eq!(fs.stat(ROOT, b"loop-a", false).unwrap().kind, Kind::Symlink);

    assert_eq!(fs.symlink(b"", ROOT, b"empty"), Err(Errno::Invalid));
    assert_eq!(
        fs.symlink(&vec![b'x'; 4097], ROOT, b"long"),
        Err(Errno::NameTooLong)
    );
    fs.symlink(&vec![b'x'; 4096], ROOT, b"long").unwrap();
    sound(&mut fs);
    let mut fs = remount(fs);
    assert_eq!(fs.read_link(ROOT, b"dir/sub/up").unwrap(), b"../f");
    assert_eq!(fs.read_link(ROOT, b"long").unwrap().len(), 4096);
    sound(&mut fs);
}

#[test]
fn a_file_lives_until_its_last_name_goes() {
    let mut fs = fresh();
    fs.mkdir(ROOT, b"d", 0o755).unwrap();
    put(&mut fs, "one", &noise(3, 3 * SLOT));
    fs.link(ROOT, b"one", false, ROOT, b"d/two").unwrap();
    let (one, two) = (
        fs.stat(ROOT, b"one", true).unwrap(),
        fs.stat(ROOT, b"d/two", true).unwrap(),
    );
    assert_eq!((one.ino, one.links), (two.ino, 2));

    // One file under two names.
    fs.write(ROOT, b"d/two", 0, b"changed", false).unwrap();
    assert_eq!(&get(&mut fs, "one")[..7], b"changed");

    assert_eq!(
        fs.link(ROOT, b"one", false, ROOT, b"d/two"),
        Err(Errno::Exists)
    );
    assert_eq!(
        fs.link(ROOT, b"d", false, ROOT, b"d2"),
        Err(Errno::NotPermitted)
    );
    assert_eq!(
        fs.link(ROOT, b"nope", false, ROOT, b"x"),
        Err(Errno::NotFound)
    );

    let packs = fs.usage().unwrap().pack_chunks;
    fs.remove_file(ROOT, b"one").unwrap();
    assert_eq!(fs.stat(ROOT, b"d/two", true).unwrap().links, 1);
    assert_eq!(fs.usage().unwrap().pack_chunks, packs);
    assert_eq!(get(&mut fs, "d/two").len(), 3 * SLOT);
    sound(&mut fs);

    fs.remove_file(ROOT, b"d/two").unwrap();
    assert_eq!(fs.usage().unwrap().pack_chunks, 0);
    assert_eq!(fs.remove_file(ROOT, b"d/two"), Err(Errno::NotFound));

    // A link to a link is a second name for the link, unless followed.
    put(&mut fs, "target", b"t");
    fs.symlink(b"target", ROOT, b"s").unwrap();
    fs.link(ROOT, b"s", false, ROOT, b"s2").unwrap();
    assert_eq!(fs.stat(ROOT, b"s2", false).unwrap().kind, Kind::Symlink);
    fs.link(ROOT, b"s", true, ROOT, b"t2").unwrap();
    assert_eq!(fs.stat(ROOT, b"t2", false).unwrap().links, 2);
    sound(&mut fs);
}

/// An open file outlives its last name, as on any POSIX filesystem: what
/// has it open reads and writes it until it lets go, and then it is gone.
/// One still open when the disk unmounts is gone then.
#[test]
fn an_open_file_lives_until_it_is_released() {
    let mut fs = fresh();
    put(&mut fs, "spool", &noise(4, 3 * SLOT));
    let spool = fs.stat(ROOT, b"spool", true).unwrap().ino;
    fs.hold(spool);
    fs.hold(spool);
    fs.remove_file(ROOT, b"spool").unwrap();
    assert_eq!(fs.stat(ROOT, b"spool", true), Err(Errno::NotFound));
    assert_eq!(fs.stat(spool, b"", true).unwrap().links, 0);
    assert_eq!(
        fs.read(spool, b"", 0, 3 * SLOT).unwrap(),
        noise(4, 3 * SLOT)
    );
    fs.write(spool, b"", 0, b"changed", false).unwrap();
    assert_eq!(&fs.read(spool, b"", 0, 7).unwrap()[..], b"changed");

    // Once each that held it lets go, it is gone, and so are its packs.
    fs.release(spool).unwrap();
    assert!(fs.stat(spool, b"", true).is_ok());
    fs.release(spool).unwrap();
    assert_eq!(fs.stat(spool, b"", true), Err(Errno::NotFound));
    assert_eq!(fs.usage().unwrap().pack_chunks, 0);
    sound(&mut fs);

    // A file renamed over is open still; one with names left stays.
    put(&mut fs, "old", b"old");
    put(&mut fs, "new", b"new");
    put(&mut fs, "kept", b"kept");
    let old = fs.stat(ROOT, b"old", true).unwrap().ino;
    let kept = fs.stat(ROOT, b"kept", true).unwrap().ino;
    fs.hold(old);
    fs.hold(kept);
    fs.rename(ROOT, b"new", ROOT, b"old").unwrap();
    assert_eq!(get(&mut fs, "old"), b"new");
    assert_eq!(fs.read(old, b"", 0, 3).unwrap(), b"old");
    fs.release(kept).unwrap();
    assert_eq!(get(&mut fs, "kept"), b"kept");

    // Unmounted with it open, it is in no version.
    let mut fs = remount(fs);
    assert_eq!(fs.stat(old, b"", true), Err(Errno::NotFound));
    assert_eq!(names(&mut fs, ""), ["kept", "old"]);
    sound(&mut fs);
}

#[test]
fn rename_moves_and_replaces() {
    let mut fs = fresh();
    fs.mkdir(ROOT, b"a", 0o755).unwrap();
    fs.mkdir(ROOT, b"b", 0o755).unwrap();
    fs.mkdir(ROOT, b"a/sub", 0o755).unwrap();
    put(&mut fs, "a/sub/f", b"deep");
    put(&mut fs, "x", b"x");
    put(&mut fs, "y", b"yy");
    let x = fs.stat(ROOT, b"x", true).unwrap().ino;

    // A new name, and a name that is taken: the file there is replaced.
    fs.rename(ROOT, b"x", ROOT, b"a/x").unwrap();
    assert_eq!(fs.stat(ROOT, b"x", true), Err(Errno::NotFound));
    assert_eq!(fs.stat(ROOT, b"a/x", true).unwrap().ino, x);
    fs.rename(ROOT, b"a/x", ROOT, b"y").unwrap();
    assert_eq!(get(&mut fs, "y"), b"x");
    assert_eq!(fs.usage().unwrap().inodes, 6);

    // A directory takes everything in it along, and knows its new parent.
    let sub = fs.stat(ROOT, b"a/sub", true).unwrap().ino;
    fs.rename(ROOT, b"a/sub", ROOT, b"b/moved").unwrap();
    assert_eq!(get(&mut fs, "b/moved/f"), b"deep");
    assert_eq!(
        fs.stat(sub, b"..", true).unwrap().ino,
        fs.stat(ROOT, b"b", true).unwrap().ino
    );
    assert_eq!(fs.stat(ROOT, b"a", true).unwrap().links, 2);
    assert_eq!(fs.stat(ROOT, b"b", true).unwrap().links, 3);

    // Onto an empty directory, not onto one with entries.
    fs.mkdir(ROOT, b"empty", 0o755).unwrap();
    assert_eq!(fs.rename(ROOT, b"a", ROOT, b"b"), Err(Errno::NotEmpty));
    fs.rename(ROOT, b"b/moved", ROOT, b"empty").unwrap();
    assert_eq!(get(&mut fs, "empty/f"), b"deep");
    assert_eq!(fs.stat(ROOT, b"b", true).unwrap().links, 2);

    // A directory and a file don't replace each other.
    assert_eq!(fs.rename(ROOT, b"y", ROOT, b"a"), Err(Errno::IsDirectory));
    assert_eq!(fs.rename(ROOT, b"a", ROOT, b"y"), Err(Errno::NotDirectory));
    // A directory can't go inside itself.
    assert_eq!(
        fs.rename(ROOT, b"empty", ROOT, b"empty/in"),
        Err(Errno::Invalid)
    );
    fs.mkdir(ROOT, b"empty/deeper", 0o755).unwrap();
    assert_eq!(
        fs.rename(ROOT, b"empty", ROOT, b"empty/deeper/in"),
        Err(Errno::Invalid)
    );
    assert_eq!(fs.rename(ROOT, b"", ROOT, b"r"), Err(Errno::Invalid));
    assert_eq!(fs.rename(ROOT, b"y", ROOT, b""), Err(Errno::Invalid));
    assert_eq!(fs.rename(ROOT, b"nope", ROOT, b"z"), Err(Errno::NotFound));
    assert_eq!(fs.rename(ROOT, b"y", ROOT, b"nope/z"), Err(Errno::NotFound));

    // Onto itself, or onto another name of the same file: nothing happens.
    fs.rename(ROOT, b"y", ROOT, b"y").unwrap();
    fs.link(ROOT, b"y", false, ROOT, b"y2").unwrap();
    fs.rename(ROOT, b"y", ROOT, b"y2").unwrap();
    assert_eq!(fs.stat(ROOT, b"y", true).unwrap().links, 2);
    sound(&mut fs);
    let mut fs = remount(fs);
    assert_eq!(get(&mut fs, "empty/f"), b"deep");
    sound(&mut fs);
}

#[test]
fn times_follow_changes() {
    let mut fs = fresh();
    let dir = fs.mkdir(ROOT, b"d", 0o755).unwrap();
    let (made, _) = fs.create(ROOT, b"d/f", 0o644, true, false).unwrap();
    assert!(made.modified > dir.modified);
    // Adding the file changed the directory.
    let dir_after = fs.stat(ROOT, b"d", true).unwrap();
    assert_eq!(dir_after.modified, made.modified);

    fs.write(ROOT, b"d/f", 0, b"x", false).unwrap();
    let written = fs.stat(ROOT, b"d/f", true).unwrap();
    assert!(written.modified > made.modified);
    // Reading changes nothing, and writing the file not its directory.
    fs.read(ROOT, b"d/f", 0, 1).unwrap();
    assert_eq!(fs.stat(ROOT, b"d/f", true).unwrap(), written);
    assert_eq!(fs.stat(ROOT, b"d", true).unwrap(), dir_after);

    fs.set_times(ROOT, b"d/f", true, Some(5), Some(7)).unwrap();
    let set = fs.stat(ROOT, b"d/f", true).unwrap();
    assert_eq!((set.accessed, set.modified), (5, 7));
    assert!(set.changed > written.changed);
    fs.set_times(ROOT, b"d/f", true, None, Some(9)).unwrap();
    let set = fs.stat(ROOT, b"d/f", true).unwrap();
    assert_eq!((set.accessed, set.modified), (5, 9));

    fs.set_mode(ROOT, b"d/f", 0o100755).unwrap();
    assert_eq!(fs.stat(ROOT, b"d/f", true).unwrap().mode, 0o755);
    // When it was made stays, whatever is done to it; a file that takes its
    // name later is another file, made later.
    assert_eq!(fs.stat(ROOT, b"d/f", true).unwrap().created, made.created);
    fs.rename(ROOT, b"d/f", ROOT, b"d/g").unwrap();
    let (again, _) = fs.create(ROOT, b"d/f", 0o644, true, false).unwrap();
    assert!(again.created > made.created && again.ino != made.ino);
    assert_eq!(fs.stat(ROOT, b"d/g", true).unwrap().created, made.created);
    fs.rename(ROOT, b"d/g", ROOT, b"d/f").unwrap();

    // Times of a link itself, not of what it points at.
    fs.symlink(b"f", ROOT, b"d/l").unwrap();
    fs.set_times(ROOT, b"d/l", false, Some(1), Some(2)).unwrap();
    assert_eq!(fs.stat(ROOT, b"d/l", false).unwrap().modified, 2);
    assert_eq!(fs.stat(ROOT, b"d/f", true).unwrap().modified, 9);

    fs.remove_file(ROOT, b"d/f").unwrap();
    assert!(fs.stat(ROOT, b"d", true).unwrap().modified > dir_after.modified);
    assert_eq!(
        fs.set_times(ROOT, b"nope", true, None, None),
        Err(Errno::NotFound)
    );
}

#[test]
fn only_what_was_synced_is_on_the_disk() {
    let mut fs = fresh();
    put(&mut fs, "kept", b"synced");
    fs.sync().unwrap();
    put(&mut fs, "lost", b"never synced");
    fs.write(ROOT, b"kept", 0, b"SYNCED and more", false)
        .unwrap();

    // The run stops here without a word.
    let device = fs.abandon().unwrap();
    let mut fs = mount(device.at_last_flush());
    assert_eq!(get(&mut fs, "kept"), b"synced");
    assert_eq!(fs.stat(ROOT, b"lost", true), Err(Errno::NotFound));
    sound(&mut fs);

    // Synced a second time, both are there, and syncing twice is once.
    put(&mut fs, "second", b"2");
    fs.sync().unwrap();
    fs.sync().unwrap();
    let device = fs.abandon().unwrap();
    assert!(!device.changed_since_flush());
    let mut fs = mount(device.at_last_flush());
    assert_eq!(names(&mut fs, ""), ["kept", "second"]);
    sound(&mut fs);
}

#[test]
fn a_run_that_only_reads_writes_nothing() {
    let mut fs = fresh();
    fs.mkdir(ROOT, b"d", 0o755).unwrap();
    put(&mut fs, "d/f", &noise(4, 100_000));
    fs.symlink(b"d/f", ROOT, b"l").unwrap();
    let mut device = fs.unmount().unwrap();
    let before = device.chunks().to_vec();
    device.reset_stats();

    let mut fs = mount(device);
    assert_eq!(get(&mut fs, "l").len(), 100_000);
    assert_eq!(names(&mut fs, "d"), ["f"]);
    fs.stat(ROOT, b"d", true).unwrap();
    fs.usage().unwrap();
    sound(&mut fs);
    // Changes that fail, or that find nothing to change, are not changes:
    // two runs that only do these must not be in each other's way.
    assert_eq!(fs.mkdir(ROOT, b"d", 0o755), Err(Errno::Exists));
    assert_eq!(fs.remove_file(ROOT, b"nope"), Err(Errno::NotFound));
    assert_eq!(fs.remove_dir(ROOT, b"d"), Err(Errno::NotEmpty));
    assert_eq!(fs.rename(ROOT, b"nope", ROOT, b"x"), Err(Errno::NotFound));
    assert_eq!(fs.symlink(b"x", ROOT, b"l"), Err(Errno::Exists));
    assert_eq!(
        fs.link(ROOT, b"d", false, ROOT, b"d2"),
        Err(Errno::NotPermitted)
    );
    assert_eq!(
        fs.write(ROOT, b"nope", 0, b"x", false),
        Err(Errno::NotFound)
    );
    let (attr, made) = fs.create(ROOT, b"d/f", 0o644, false, false).unwrap();
    assert_eq!((attr.size, made), (100_000, false));
    assert_eq!(fs.write(ROOT, b"d/f", 5, b"", false).unwrap(), 0);
    assert_eq!(fs.append(ROOT, b"d/f", b"", false).unwrap(), 100_000);
    fs.set_size(ROOT, b"d/f", 100_000).unwrap();
    fs.set_mode(ROOT, b"d/f", 0o644).unwrap();
    fs.set_times(ROOT, b"d/f", true, None, None).unwrap();
    fs.rename(ROOT, b"d/f", ROOT, b"d/f").unwrap();
    fs.sync().unwrap();
    let device = fs.unmount().unwrap();
    assert_eq!(device.stats().puts, 0);
    assert_eq!(device.stats().discards, 0);
    assert_eq!(device.chunks(), &before[..]);
}

#[test]
fn a_read_only_mount_refuses_every_change() {
    let mut fs = fresh();
    put(&mut fs, "f", b"data");
    let mut device = fs.unmount().unwrap();
    device.set_read_only(true);
    device.reset_stats();
    let read_only = Options {
        read_only: true,
        ..Options::default()
    };
    let mut fs = Fs::mount(device, read_only, clock()).unwrap();
    assert_eq!(get(&mut fs, "f"), b"data");
    assert_eq!(fs.write(ROOT, b"f", 0, b"x", false), Err(Errno::ReadOnly));
    assert_eq!(
        fs.create(ROOT, b"g", 0o644, false, false),
        Err(Errno::ReadOnly)
    );
    assert_eq!(fs.mkdir(ROOT, b"d", 0o755), Err(Errno::ReadOnly));
    assert_eq!(fs.remove_file(ROOT, b"f"), Err(Errno::ReadOnly));
    assert_eq!(fs.rename(ROOT, b"f", ROOT, b"g"), Err(Errno::ReadOnly));
    assert_eq!(fs.set_size(ROOT, b"f", 0), Err(Errno::ReadOnly));
    assert_eq!(fs.symlink(b"f", ROOT, b"l"), Err(Errno::ReadOnly));
    fs.sync().unwrap();
    assert_eq!(get(&mut fs, "f"), b"data");
    assert_eq!(fs.unmount().unwrap().stats().puts, 0);
}

#[test]
fn deleting_gives_chunks_back_to_the_disk() {
    let mut fs = fresh();
    put(&mut fs, "keep", &noise(5, 1000));
    fs.sync().unwrap();
    let empty = fs.usage().unwrap();
    assert_eq!(empty.pack_chunks, 1);
    for i in 0..20 {
        put(&mut fs, &format!("file-{i}"), &noise(10 + i, 50_000));
    }
    let full = fs.usage().unwrap();
    assert_eq!((full.live_bytes, full.dead_bytes), (1_001_000, 0));
    assert_eq!(full.pack_chunks, 16);
    // What the packs took is no longer free, give or take what the names
    // and inodes took.
    assert!(full.free_chunks <= empty.free_chunks - 15, "{full:?}");
    let device = fs.unmount().unwrap();
    let stored = device.live_chunks();
    let mut fs = mount(device);

    for i in 0..20 {
        fs.remove_file(ROOT, format!("file-{i}").as_bytes())
            .unwrap();
    }
    let after = fs.usage().unwrap();
    assert_eq!((after.live_bytes, after.pack_chunks), (1000, 1));
    assert!(after.free_chunks >= full.free_chunks + 15, "{after:?}");
    sound(&mut fs);
    let device = fs.unmount().unwrap();
    // The chunks the packs were in hold nothing any more.
    assert!(
        device.live_chunks() <= stored - 15,
        "{} of {stored}",
        device.live_chunks()
    );
    let mut fs = mount(device);
    assert_eq!(get(&mut fs, "keep"), noise(5, 1000));
    sound(&mut fs);
}

#[test]
fn written_over_bytes_die_and_their_packs_go_when_empty() {
    let mut fs = fresh();
    put(&mut fs, "f", &noise(6, 2 * SLOT));
    assert_eq!(fs.usage().unwrap().dead_bytes, 0);
    // Written over: the old bytes stay in their packs, unused.
    fs.write(ROOT, b"f", 0, &noise(7, SLOT / 2), false).unwrap();
    let usage = fs.usage().unwrap();
    assert_eq!(
        (usage.live_bytes, usage.dead_bytes),
        (2 * SLOT as u64, SLOT as u64 / 2)
    );
    assert_eq!(usage.pack_chunks, 3);
    // All of a pack written over: the pack is given back.
    fs.write(ROOT, b"f", SLOT as u64 / 2, &noise(8, SLOT / 2), false)
        .unwrap();
    let usage = fs.usage().unwrap();
    assert_eq!(
        (usage.live_bytes, usage.dead_bytes, usage.pack_chunks),
        (2 * SLOT as u64, 0, 2)
    );
    let mut expected = noise(6, 2 * SLOT);
    expected[..SLOT / 2].copy_from_slice(&noise(7, SLOT / 2));
    expected[SLOT / 2..SLOT].copy_from_slice(&noise(8, SLOT / 2));
    assert_eq!(get(&mut fs, "f"), expected);
    sound(&mut fs);

    fs.set_size(ROOT, b"f", 10).unwrap();
    let usage = fs.usage().unwrap();
    assert_eq!((usage.live_bytes, usage.pack_chunks), (10, 1));
    sound(&mut fs);
}

#[test]
fn a_later_run_carries_on_in_the_pack_the_last_one_left() {
    let mut fs = fresh();
    put(&mut fs, "one", &noise(9, 1000));
    let mut fs = remount(fs);
    put(&mut fs, "two", &noise(10, 2000));
    fs.append(ROOT, b"one", &noise(11, 500), false).unwrap();
    let mut fs = remount(fs);
    let usage = fs.usage().unwrap();
    assert_eq!((usage.pack_chunks, usage.live_bytes), (1, 3500));
    assert_eq!(
        get(&mut fs, "one"),
        [noise(9, 1000), noise(11, 500)].concat()
    );
    assert_eq!(get(&mut fs, "two"), noise(10, 2000));
    sound(&mut fs);

    // The pack that was being filled is deleted: the next run starts another.
    fs.remove_file(ROOT, b"one").unwrap();
    fs.remove_file(ROOT, b"two").unwrap();
    let mut fs = remount(fs);
    assert_eq!(fs.usage().unwrap().pack_chunks, 0);
    put(&mut fs, "three", b"3");
    let mut fs = remount(fs);
    assert_eq!(get(&mut fs, "three"), b"3");
    sound(&mut fs);
}

#[test]
fn a_full_disk_says_so_and_takes_writes_again_after_deletes() {
    // 32 chunks of 16 KiB: half a megabyte.
    let small = Geometry {
        chunk_max: 16 * 1024 + 1,
        chunk_count: 32,
    };
    let mut fs = format(small);
    // More than fits is not written at all: not part of it, and no file.
    assert_eq!(
        fs.write(ROOT, b"fill", 0, &noise(12, 1 << 20), true),
        Err(Errno::NoSpace)
    );
    assert_eq!(fs.stat(ROOT, b"fill", true), Err(Errno::NotFound));
    // A chunk at a time, it fills up.
    let data = fill(&mut fs, "fill", 12, 16 * 1024);
    let written = data.len();
    assert!(written > 100_000, "{written}");
    assert_eq!(get(&mut fs, "fill"), data);
    // Nothing more fits, and saying so breaks nothing.
    assert_eq!(
        fs.write(ROOT, b"fill", written as u64, b"x", false),
        Err(Errno::NoSpace)
    );
    assert_eq!(fs.append(ROOT, b"fill", b"x", false), Err(Errno::NoSpace));
    assert_eq!(fs.usage().unwrap().free_chunks, 0);
    sound(&mut fs);
    let mut fs = remount(fs);
    assert_eq!(get(&mut fs, "fill"), data);

    // An append that doesn't fit leaves the file as it was.
    fs.set_size(ROOT, b"fill", written as u64 - 1000).unwrap();
    assert_eq!(
        fs.append(ROOT, b"fill", &noise(13, 5000), false),
        Err(Errno::NoSpace)
    );
    assert_eq!(
        fs.stat(ROOT, b"fill", true).unwrap().size,
        written as u64 - 1000
    );
    assert_eq!(get(&mut fs, "fill"), &data[..written - 1000]);
    sound(&mut fs);

    // Deleted, there is room again, until it is full again.
    fs.remove_file(ROOT, b"fill").unwrap();
    assert!(fs.usage().unwrap().free_chunks > 8);
    let again = fill(&mut fs, "again", 14, 16 * 1024);
    assert!(again.len() > 100_000, "{}", again.len());
    assert_eq!(get(&mut fs, "again"), again);
    assert_eq!(fs.append(ROOT, b"again", b"x", false), Err(Errno::NoSpace));
    assert_eq!(fs.usage().unwrap().free_chunks, 0);
    sound(&mut fs);

    // Filled a thousand bytes at a time, the last pack is left with room
    // for less than that. An append that needs more has room for its start
    // only, and must leave nothing of itself behind.
    fs.remove_file(ROOT, b"again").unwrap();
    let mut most = Vec::new();
    loop {
        let piece = noise(100 + most.len() as u64, 1000);
        match fs.append(ROOT, b"most", &piece, true) {
            Ok(size) => {
                most.extend(piece);
                assert_eq!(size, most.len() as u64);
            }
            Err(e) => {
                assert_eq!(e, Errno::NoSpace);
                break;
            }
        }
    }
    assert!(most.len() > 100_000);
    assert_eq!(get(&mut fs, "most"), most);
    // Neither does a write there. What is left of the pack takes a byte at
    // a time, to the last one.
    assert_eq!(
        fs.write(ROOT, b"most", most.len() as u64, &noise(15, 1000), false),
        Err(Errno::NoSpace)
    );
    assert_eq!(get(&mut fs, "most"), most);
    let room = fill(&mut fs, "most-more", 16, 1).len();
    assert!(room > 0 && room < 1000, "{room}");
    assert_eq!(
        fs.write(ROOT, b"most", most.len() as u64, b"x", false),
        Err(Errno::NoSpace)
    );
    sound(&mut fs);
    let mut fs = remount(fs);
    assert_eq!(get(&mut fs, "most"), most);
    sound(&mut fs);
}

/// Writing over what a file holds needs room for the new bytes while the
/// old are still there. Without it the write does nothing, and the old
/// bytes stay.
#[test]
fn an_overwrite_the_disk_has_no_room_for_keeps_what_was_there() {
    // 32 chunks of 16 KiB.
    let small = Geometry {
        chunk_max: 16 * 1024 + 1,
        chunk_count: 32,
    };
    const CHUNK: usize = 16 * 1024;
    let mut fs = format(small);
    // Three chunks to write over, one to give back later, and then
    // whatever else fits.
    let old = noise(1, 3 * CHUNK);
    put(&mut fs, "old", &old);
    put(&mut fs, "spare", &noise(2, CHUNK));
    let filled = fill(&mut fs, "fill", 3, CHUNK).len();
    assert!(filled > 0, "{filled}");
    assert_eq!(fs.usage().unwrap().free_chunks, 0);

    // Full: not one byte can be written over, and none is lost for trying,
    // in the middle of the file or across its end.
    for (offset, len) in [
        (0, 1),
        (CHUNK as u64 + 7, 5000),
        (3 * CHUNK as u64 - 10, 100),
    ] {
        assert_eq!(
            fs.write(ROOT, b"old", offset, &noise(4, len), false),
            Err(Errno::NoSpace)
        );
    }
    assert_eq!(get(&mut fs, "old"), old);
    sound(&mut fs);
    // And what the next version of the disk holds is the same.
    fs.sync().unwrap();
    let mut fs = remount(fs);
    assert_eq!(get(&mut fs, "old"), old);

    // Room for one chunk: a write of two and a half over the file's start
    // has no room either, and one of a chunk does.
    fs.remove_file(ROOT, b"spare").unwrap();
    assert_eq!(fs.usage().unwrap().free_chunks, 1);
    let new = noise(5, 2 * CHUNK + CHUNK / 2);
    assert_eq!(
        fs.write(ROOT, b"old", 100, &new, false),
        Err(Errno::NoSpace)
    );
    assert_eq!(get(&mut fs, "old"), old);
    assert_eq!(fs.usage().unwrap().free_chunks, 1);
    assert_eq!(fs.write(ROOT, b"old", 100, &new[..CHUNK], false), Ok(CHUNK));
    let mut expected = old.clone();
    expected[100..100 + CHUNK].copy_from_slice(&new[..CHUNK]);
    assert_eq!(get(&mut fs, "old"), expected);
    sound(&mut fs);
    let mut fs = remount(fs);
    assert_eq!(get(&mut fs, "old"), expected);
    sound(&mut fs);

    // The bytes that were replaced are dead now, in packs that still hold
    // live ones: writing over the rest needs room the disk doesn't have.
    assert_eq!(
        fs.write(ROOT, b"old", 100 + CHUNK as u64, &new[CHUNK..], false),
        Err(Errno::NoSpace)
    );
    assert_eq!(get(&mut fs, "old"), expected);
}

#[test]
fn many_small_files_share_packs() {
    let mut fs = fresh();
    fs.mkdir(ROOT, b"src", 0o755).unwrap();
    for i in 0..2000u64 {
        put(
            &mut fs,
            &format!("src/file-{i:04}"),
            &noise(100 + i, 100 + (i as usize % 400)),
        );
    }
    let usage = fs.usage().unwrap();
    assert_eq!(usage.inodes, 2002);
    // 600 KiB of files in ten packs, not two thousand.
    assert_eq!(usage.pack_chunks, usage.live_bytes.div_ceil(SLOT as u64));
    let mut device = fs.unmount().unwrap();
    device.reset_stats();

    // A listing with every entry's size reads names and inodes only.
    let mut fs = mount(device);
    let listing = fs.list(ROOT, b"src", None, usize::MAX).unwrap();
    assert_eq!(listing.len(), 2000);
    assert_eq!(listing[7].attr.size, 107);
    let mut device = fs.unmount().unwrap();
    let (read, written) = device.touched();
    assert!(
        read <= 12 && written == 0,
        "{read} chunks read, {written} written"
    );
    device.reset_stats();

    // One file read cold: the names and inodes on the way, and its pack.
    let mut fs = mount(device);
    assert_eq!(get(&mut fs, "src/file-1234"), noise(1334, 100 + 1234 % 400));
    let (read, _) = fs.unmount().unwrap().touched();
    assert!(read <= 8, "{read} chunks read");
}

#[test]
fn a_disk_from_another_layout_is_refused() {
    let mut fs = fresh();
    put(&mut fs, "f", b"x");
    let device = fs.unmount().unwrap();

    // The same chunks attached as a disk of another chunk size.
    let mut other = MemoryChunks::new(Geometry {
        chunk_max: 32 * 1024 + 1,
        chunk_count: 256,
    });
    for (index, chunk) in device.chunks().iter().enumerate() {
        if let Some(chunk) = chunk.as_ref().filter(|c| c.len() <= 32 * 1024 + 1) {
            other.put(index as u32, chunk).unwrap();
        }
    }
    assert_eq!(
        Fs::mount(other, Options::default(), clock()).map(|_| ()),
        Err(Errno::BadDisk)
    );

    // A superblock with nothing behind it.
    let mut hollow = MemoryChunks::new(GEOMETRY);
    hollow.put(0, device.chunks()[0].as_ref().unwrap()).unwrap();
    assert_eq!(
        Fs::mount(hollow, Options::default(), clock()).map(|_| ()),
        Err(Errno::BadDisk)
    );
}
