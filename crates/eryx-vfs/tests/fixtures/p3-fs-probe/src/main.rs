//! Runs filesystem operations from its arguments and prints their results:
//! one, or several with `--` between them, run in order.
//!
//! - `write PATH TEXT`, `append PATH TEXT`: print `ok`.
//! - `read PATH`: print the contents.
//! - `ls PATH`: print the sorted entry names, one per line.
//! - `first PATH`: print the name of the first entry the listing gives, and
//!   read no more of it; `leave PATH` does that and never closes the
//!   listing either.
//! - `mkdir PATH`, `rm PATH`, `rename FROM TO`: print `ok`.
//! - `fill PATH BYTES`: write BYTES bytes in 64 KiB chunks, then print `ok`.
//! - `excl PATH`: create PATH with `O_CREAT|O_EXCL`, then print `ok`.
//! - `unlinkread PATH`: open PATH, unlink it, then print what the open
//!   file reads; `unlinkkeep PATH` opens and unlinks it, prints `ok`, and
//!   never closes it.
//! - `appendn PATH TAG N`: append N lines `TAG-<i>`, one write each, then
//!   print `ok`.
//! - `symlink TARGET PATH`, `link FROM TO`: make a symbolic link (libc's
//!   `symlink`) or a hard link (`std::fs::hard_link`), then print `ok`.
//! - `readlink PATH`, `realpath PATH`: print the link's target, or the path
//!   with every link in it resolved (`std::fs::canonicalize`).
//! - `stat PATH`, `lstat PATH`: print `<kind> <links> <inode>` from libc's
//!   `stat` or `lstat`, the kind `dir`, `file`, `symlink` or `other`.
//! - `types PATH`: print `<name> <kind>` for each entry, sorted, the kind
//!   as the directory listing gives it.
//! - `nofollow PATH`: open PATH with `O_NOFOLLOW`, then print `ok`.
//! - `rmtree PATH`: `std::fs::remove_dir_all`, then print `ok`.
//! - `rmdir PATH`, `truncate PATH SIZE`: print `ok`.
//! - `create PATH`: open PATH for writing, made if it isn't there and left
//!   as it is if it is, then print `ok`.
//! - `noise PATH SEED BYTES`: write BYTES bytes of noise made from SEED (as
//!   the tests make it) in 64 KiB writes, replacing what PATH held, then
//!   print `ok`; `noiseat PATH OFFSET SEED BYTES` writes them at OFFSET of
//!   a file that is there, and leaves the rest of it.
//! - `sum PATH`: print `<length> <FNV-1a of the contents, in hex>`.
//! - `unpermitted NAME` (built for `wasm32-wasip2` only): through WASI
//!   0.2's own streams, create NAME in the `/data` preopen and write to it
//!   twice what one `check-write` permitted, then print `ok`. The second
//!   write should trap instead.
//! - `orphaned NAME` (built for `wasm32-wasip2` only): through WASI 0.2's
//!   own calls, open NAME in the `/data` preopen, start a read stream on
//!   it, drop the descriptor, then read the stream to its end and print
//!   what it read: a stream outlives the descriptor it came from.
//!
//! A failure prints `error: <io::ErrorKind>`. The probe exits 1 if any
//! operation failed.

use std::ffi::CString;
use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut failed = false;
    for operation in args.split(|arg| *arg == "--") {
        match run(operation) {
            Ok(out) => println!("{out}"),
            Err(err) => {
                println!("error: {:?}", err.kind());
                failed = true;
            }
        }
    }
    if failed {
        std::process::exit(1);
    }
}

fn run(args: &[&str]) -> std::io::Result<String> {
    let ok = |()| "ok".to_string();
    match args {
        ["write", path, text] => std::fs::write(path, text).map(ok),
        ["append", path, text] => std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .and_then(|mut f| f.write_all(text.as_bytes()))
            .map(ok),
        ["read", path] => std::fs::read_to_string(path),
        ["ls", path] => std::fs::read_dir(path).and_then(|entries| {
            let mut names = entries
                .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
                .collect::<Result<Vec<_>, _>>()?;
            names.sort();
            Ok(names.join("\n"))
        }),
        ["first", path] => std::fs::read_dir(path).and_then(|mut entries| first(&mut entries)),
        ["leave", path] => std::fs::read_dir(path).and_then(|mut entries| {
            let name = first(&mut entries)?;
            std::mem::forget(entries);
            Ok(name)
        }),
        ["mkdir", path] => std::fs::create_dir(path).map(ok),
        ["rm", path] => std::fs::remove_file(path).map(ok),
        ["rename", from, to] => std::fs::rename(from, to).map(ok),
        ["excl", path] => std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map(|_| "ok".to_string()),
        ["appendn", path, tag, n] => std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| {
                for i in 0..n.parse::<usize>().unwrap_or(0) {
                    f.write_all(format!("{tag}-{i:03}\n").as_bytes())?;
                }
                Ok("ok".to_string())
            }),
        ["unlinkkeep", path] => std::fs::File::open(path).and_then(|f| {
            std::fs::remove_file(path)?;
            // Open past the program's end, as a program that exits with
            // files open leaves them.
            std::mem::forget(f);
            Ok("ok".to_string())
        }),
        ["unlinkread", path] => std::fs::File::open(path).and_then(|mut f| {
            std::fs::remove_file(path)?;
            let mut out = String::new();
            std::io::Read::read_to_string(&mut f, &mut out)?;
            Ok(out)
        }),
        ["fill", path, bytes] => fill(path, bytes.parse().unwrap_or(0)),
        ["symlink", target, path] => symlink(target, path).map(ok),
        ["link", from, to] => std::fs::hard_link(from, to).map(ok),
        ["readlink", path] => {
            std::fs::read_link(path).map(|target| target.to_string_lossy().into_owned())
        }
        ["realpath", path] => {
            std::fs::canonicalize(path).map(|path| path.to_string_lossy().into_owned())
        }
        ["stat", path] => stat(path, true),
        ["lstat", path] => stat(path, false),
        ["types", path] => types(path),
        ["nofollow", path] => nofollow(path).map(ok),
        ["rmtree", path] => std::fs::remove_dir_all(path).map(ok),
        ["rmdir", path] => std::fs::remove_dir(path).map(ok),
        ["truncate", path, size] => std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|f| f.set_len(number(size)))
            .map(ok),
        ["create", path] => std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map(|_| "ok".to_string()),
        ["noise", path, seed, bytes] => std::fs::File::create(path)
            .and_then(|mut f| write_noise(&mut f, number(seed), number(bytes)))
            .map(ok),
        ["noiseat", path, offset, seed, bytes] => std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|mut f| {
                std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(number(offset)))?;
                write_noise(&mut f, number(seed), number(bytes))
            })
            .map(ok),
        ["sum", path] => sum(path),
        #[cfg(target_env = "p2")]
        ["unpermitted", name] => unpermitted(name).map(ok),
        #[cfg(target_env = "p2")]
        ["orphaned", name] => orphaned(name),
        _ => {
            eprintln!("usage: see src/main.rs");
            std::process::exit(2);
        }
    }
}

fn first(entries: &mut std::fs::ReadDir) -> std::io::Result<String> {
    match entries.next() {
        Some(entry) => Ok(entry?.file_name().to_string_lossy().into_owned()),
        None => Ok(String::new()),
    }
}

fn number(arg: &str) -> u64 {
    arg.parse().expect("a number")
}

/// What the tests' `noise` makes: bytes that don't compress.
fn write_noise(file: &mut std::fs::File, seed: u64, bytes: u64) -> std::io::Result<()> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut left = bytes;
    while left > 0 {
        let n = left.min(64 * 1024);
        let chunk: Vec<u8> = (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 24) as u8
            })
            .collect();
        file.write_all(&chunk)?;
        left -= n;
    }
    file.flush()
}

fn sum(path: &str) -> std::io::Result<String> {
    let data = std::fs::read(path)?;
    let hash = data.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    Ok(format!("{} {hash:016x}", data.len()))
}

fn fill(path: &str, bytes: usize) -> std::io::Result<String> {
    let mut file = std::fs::File::create(path)?;
    let chunk = vec![b'x'; 64 * 1024];
    let mut left = bytes;
    while left > 0 {
        let n = left.min(chunk.len());
        file.write_all(&chunk[..n])?;
        left -= n;
    }
    file.flush()?;
    Ok("ok".to_string())
}

#[cfg(target_env = "p2")]
fn unpermitted(name: &str) -> std::io::Result<()> {
    use wasip2::filesystem::preopens::get_directories;
    use wasip2::filesystem::types::{DescriptorFlags, OpenFlags, PathFlags};

    let failed = |what: &str| std::io::Error::other(what.to_string());
    let (data, _) = get_directories()
        .into_iter()
        .find(|(_, at)| at == "/data")
        .ok_or_else(|| failed("no /data"))?;
    let file = data
        .open_at(
            PathFlags::empty(),
            name,
            OpenFlags::CREATE,
            DescriptorFlags::WRITE,
        )
        .map_err(|_| failed("open-at"))?;
    let stream = file
        .write_via_stream(0)
        .map_err(|_| failed("write-via-stream"))?;
    let permit = stream.check_write().map_err(|_| failed("check-write"))?;
    let bytes = vec![b'x'; permit as usize];
    stream.write(&bytes).map_err(|_| failed("write"))?;
    stream.write(&bytes).map_err(|_| failed("write"))?;
    Ok(())
}

#[cfg(target_env = "p2")]
fn orphaned(name: &str) -> std::io::Result<String> {
    use wasip2::filesystem::preopens::get_directories;
    use wasip2::filesystem::types::{DescriptorFlags, OpenFlags, PathFlags};
    use wasip2::io::streams::StreamError;

    let failed = |what: &str| std::io::Error::other(what.to_string());
    let (data, _) = get_directories()
        .into_iter()
        .find(|(_, at)| at == "/data")
        .ok_or_else(|| failed("no /data"))?;
    let file = data
        .open_at(
            PathFlags::empty(),
            name,
            OpenFlags::empty(),
            DescriptorFlags::READ,
        )
        .map_err(|_| failed("open-at"))?;
    let stream = file
        .read_via_stream(0)
        .map_err(|_| failed("read-via-stream"))?;
    drop(file);
    let mut read = Vec::new();
    loop {
        match stream.blocking_read(64 * 1024) {
            Ok(bytes) => read.extend(bytes),
            Err(StreamError::Closed) => break,
            Err(StreamError::LastOperationFailed(_)) => return Err(failed("read")),
        }
    }
    Ok(String::from_utf8_lossy(&read).into_owned())
}

fn c_path(path: &str) -> std::io::Result<CString> {
    CString::new(path).map_err(|_| std::io::ErrorKind::InvalidInput.into())
}

fn symlink(target: &str, path: &str) -> std::io::Result<()> {
    let (target, path) = (c_path(target)?, c_path(path)?);
    // SAFETY: both are NUL-terminated and live for the call.
    match unsafe { libc::symlink(target.as_ptr(), path.as_ptr()) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

fn stat(path: &str, follow: bool) -> std::io::Result<String> {
    let path = c_path(path)?;
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the path is NUL-terminated and `st` is a `stat` to fill.
    let status = unsafe {
        match follow {
            true => libc::stat(path.as_ptr(), st.as_mut_ptr()),
            false => libc::lstat(path.as_ptr(), st.as_mut_ptr()),
        }
    };
    if status != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so it filled `st`.
    let st = unsafe { st.assume_init() };
    let kind = match st.st_mode & libc::S_IFMT {
        libc::S_IFDIR => "dir",
        libc::S_IFREG => "file",
        libc::S_IFLNK => "symlink",
        _ => "other",
    };
    Ok(format!("{kind} {} {}", st.st_nlink, st.st_ino))
}

fn types(path: &str) -> std::io::Result<String> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let kind = if kind.is_symlink() {
            "symlink"
        } else if kind.is_dir() {
            "dir"
        } else if kind.is_file() {
            "file"
        } else {
            "other"
        };
        entries.push(format!("{} {kind}", entry.file_name().to_string_lossy()));
    }
    entries.sort();
    Ok(entries.join("\n"))
}

fn nofollow(path: &str) -> std::io::Result<()> {
    let path = c_path(path)?;
    // SAFETY: the path is NUL-terminated; nothing is created, so no mode is
    // passed.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` was just opened here.
    unsafe { libc::close(fd) };
    Ok(())
}
