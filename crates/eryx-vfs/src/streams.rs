//! Stream implementations for hybrid VFS.
//!
//! This module provides InputStream and OutputStream implementations for
//! reading and writing files through the hybrid VFS.

use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use wasmtime_wasi_io::poll::Pollable;
use wasmtime_wasi_io::streams::{InputStream, OutputStream, StreamError, StreamResult};

use crate::error::{VfsError, VfsResult};
use crate::file_io::{read_at, write_at};
use crate::hybrid::{Device, check_file_size};
use crate::storage::VfsStorage;

/// Largest buffer a single stream read will allocate, regardless of the length
/// the guest asked for (1 MiB).
///
/// WASI streams are allowed to return short reads, so a guest that wants more
/// simply reads again.
pub(crate) const MAX_READ_CHUNK: usize = 1024 * 1024;

/// An input stream for reading from a real filesystem file.
pub struct RealFileInputStream {
    /// The underlying file.
    file: Arc<std::fs::File>,
    /// Current read position.
    position: u64,
    /// Whether the stream has been closed.
    closed: bool,
}

impl RealFileInputStream {
    /// Create a new file input stream starting at the given offset.
    pub fn new(file: Arc<std::fs::File>, offset: u64) -> Self {
        Self {
            file,
            position: offset,
            closed: false,
        }
    }
}

#[async_trait::async_trait]
impl Pollable for RealFileInputStream {
    async fn ready(&mut self) {
        // File I/O is always "ready" - we do blocking reads
        // In a production system, this would use async file I/O
    }
}

#[async_trait::async_trait]
impl InputStream for RealFileInputStream {
    fn read(&mut self, size: usize) -> StreamResult<Bytes> {
        if self.closed {
            return Err(StreamError::Closed);
        }

        if size == 0 {
            return Ok(Bytes::new());
        }

        // `size` is the guest's requested read length. Streams may return
        // short reads, so cap the buffer instead of allocating whatever was
        // asked for - otherwise a single read call sizes a host allocation.
        let mut buf = vec![0u8; size.min(MAX_READ_CHUNK)];
        match read_at(&self.file, &mut buf, self.position) {
            Ok(0) => {
                // EOF
                self.closed = true;
                Err(StreamError::Closed)
            }
            Ok(n) => {
                buf.truncate(n);
                self.position += n as u64;
                Ok(Bytes::from(buf))
            }
            Err(e) => Err(StreamError::LastOperationFailed(e.into())),
        }
    }

    async fn blocking_read(&mut self, size: usize) -> StreamResult<Bytes> {
        // For file I/O, blocking_read is the same as read since file reads
        // don't actually block in the async sense (they complete synchronously)
        self.read(size)
    }
}

/// An output stream for writing to a real filesystem file.
pub struct RealFileOutputStream {
    /// The underlying file.
    file: Arc<std::fs::File>,
    /// Current write position.
    position: u64,
    /// Whether to append to the file.
    append: bool,
    /// Largest size a write may grow the file to.
    max_size: Option<u64>,
    /// Whether the stream has been closed.
    closed: bool,
}

impl RealFileOutputStream {
    /// Create a new file output stream for writing at a specific offset.
    pub fn write_at(file: Arc<std::fs::File>, offset: u64, max_size: Option<u64>) -> Self {
        Self {
            file,
            position: offset,
            append: false,
            max_size,
            closed: false,
        }
    }

    /// Create a new file output stream for appending.
    ///
    /// `file` must be opened for appending (`O_APPEND`), e.g. by
    /// `reopen_for_append`, so the OS picks the end at each write.
    pub fn append(file: Arc<std::fs::File>, max_size: Option<u64>) -> Self {
        Self {
            file,
            position: 0, // Position doesn't matter for append
            append: true,
            max_size,
            closed: false,
        }
    }

    /// Write `bytes` at `offset`, unless that grows the file past its limit.
    fn write_checked(&self, bytes: &[u8], offset: u64) -> std::io::Result<usize> {
        check_file_size(self.max_size, offset.saturating_add(bytes.len() as u64))?;
        write_at(&self.file, bytes, offset)
    }
}

#[async_trait::async_trait]
impl Pollable for RealFileOutputStream {
    async fn ready(&mut self) {
        // File I/O is always "ready"
    }
}

#[async_trait::async_trait]
impl OutputStream for RealFileOutputStream {
    fn write(&mut self, bytes: Bytes) -> StreamResult<()> {
        if self.closed {
            return Err(StreamError::Closed);
        }

        if bytes.is_empty() {
            return Ok(());
        }

        let result = if self.append {
            // The handle appends, so the OS picks the end at the write itself.
            // The size cap is checked against the length just before; another
            // writer growing the file in between can push it past the cap by
            // at most that one write.
            self.file.metadata().and_then(|meta| {
                check_file_size(self.max_size, meta.len().saturating_add(bytes.len() as u64))?;
                std::io::Write::write_all(&mut &*self.file, &bytes)?;
                Ok(bytes.len())
            })
        } else {
            self.write_checked(&bytes, self.position)
        };

        match result {
            Ok(n) => {
                if !self.append {
                    self.position += n as u64;
                }
                Ok(())
            }
            Err(e) => Err(StreamError::LastOperationFailed(e.into())),
        }
    }

    fn flush(&mut self) -> StreamResult<()> {
        if self.closed {
            return Err(StreamError::Closed);
        }
        // The sync will happen on close.
        Ok(())
    }

    fn check_write(&mut self) -> StreamResult<usize> {
        if self.closed {
            return Err(StreamError::Closed);
        }
        // We can always write - return a reasonable buffer size
        Ok(64 * 1024) // 64KB
    }

    async fn blocking_write_and_flush(&mut self, bytes: Bytes) -> StreamResult<()> {
        self.write(bytes)?;
        self.flush()
    }
}

// ============================================================================
// Device Streams
// ============================================================================

/// Read up to `len` bytes from `device`, never more than [`MAX_READ_CHUNK`]
/// at once: reads may be short, so a guest asking for more just reads again.
/// Returns the bytes and whether the device is at end of file.
pub(crate) fn device_read(device: Device, len: usize) -> (Vec<u8>, bool) {
    let len = len.min(MAX_READ_CHUNK);
    match device {
        Device::Null => (Vec::new(), true),
        Device::Zero => (vec![0; len], false),
        Device::Urandom => {
            use rand::Rng as _;
            let mut buf = vec![0; len];
            rand::rng().fill_bytes(&mut buf);
            (buf, false)
        }
    }
}

/// A read stream over a device under `/dev`.
pub(crate) struct DeviceInputStream(pub(crate) Device);

#[async_trait::async_trait]
impl Pollable for DeviceInputStream {
    async fn ready(&mut self) {}
}

#[async_trait::async_trait]
impl InputStream for DeviceInputStream {
    fn read(&mut self, size: usize) -> StreamResult<Bytes> {
        match device_read(self.0, size) {
            (_, true) => Err(StreamError::Closed),
            (bytes, false) => Ok(Bytes::from(bytes)),
        }
    }

    async fn blocking_read(&mut self, size: usize) -> StreamResult<Bytes> {
        self.read(size)
    }
}

/// A write stream over a device under `/dev`, which discards what it's given.
pub(crate) struct DiscardOutputStream;

#[async_trait::async_trait]
impl Pollable for DiscardOutputStream {
    async fn ready(&mut self) {}
}

#[async_trait::async_trait]
impl OutputStream for DiscardOutputStream {
    fn write(&mut self, _bytes: Bytes) -> StreamResult<()> {
        Ok(())
    }

    fn flush(&mut self) -> StreamResult<()> {
        Ok(())
    }

    fn check_write(&mut self) -> StreamResult<usize> {
        Ok(64 * 1024)
    }
}

// ============================================================================
// VFS Stream Implementations
// ============================================================================

/// Run a storage operation if it finishes within one poll, else cancel it.
///
/// VFS storage is async while the non-blocking stream methods are sync. An
/// operation that can't finish straight away (e.g. the storage lock is
/// contended) is dropped rather than parked: a parked future would keep its
/// place in the lock queue while nobody polls it, stalling every other
/// storage op behind it. [`Pollable::ready`] reruns it to completion instead,
/// so storage operations must be safe to cancel before they finish.
fn try_now<T>(fut: impl Future<Output = T>) -> Option<T> {
    let mut fut = pin!(fut);
    match fut.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => Some(result),
        Poll::Pending => None,
    }
}

/// A storage operation that is kept until it is done, for a storage whose
/// operations [run to completion](VfsStorage::runs_to_completion): starting
/// one again would do it twice.
type Kept<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Poll a kept operation once, without waiting for it.
fn poll_kept<T>(operation: &mut Kept<T>) -> Option<T> {
    match operation
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(result) => Some(result),
        Poll::Pending => None,
    }
}

/// Wrap a storage error so `filesystem-error-code` can map it back to an
/// error code (e.g. `ENOSPC` for a full filesystem).
fn stream_error(err: VfsError) -> StreamError {
    StreamError::LastOperationFailed(wasmtime::Error::new(err))
}

/// An input stream for reading from a VFS file.
pub struct VfsInputStream<S: VfsStorage + Clone + 'static> {
    /// The VFS storage backend.
    storage: S,
    /// Path to the file.
    path: String,
    /// Current read position.
    position: u64,
    /// Size of a read that couldn't finish straight away; [`Pollable::ready`]
    /// performs it.
    wanted: Option<usize>,
    /// Result of a read performed by [`Pollable::ready`], returned by the
    /// next read.
    fetched: Option<VfsResult<Vec<u8>>>,
    /// A read under way in a storage that finishes what it starts.
    reading: Option<Kept<VfsResult<Vec<u8>>>>,
    /// Whether the stream has been closed.
    closed: bool,
}

impl<S: VfsStorage + Clone + 'static> VfsInputStream<S> {
    /// Create a new VFS input stream starting at the given offset.
    pub fn new(storage: S, path: String, offset: u64) -> Self {
        Self {
            storage,
            path,
            position: offset,
            wanted: None,
            fetched: None,
            reading: None,
            closed: false,
        }
    }

    fn start_read(&self, size: usize) -> impl Future<Output = VfsResult<Vec<u8>>> + use<S> {
        let storage = self.storage.clone();
        let path = self.path.clone();
        let position = self.position;
        let size = size.min(MAX_READ_CHUNK) as u64;
        async move { storage.read_at(&path, position, size).await }
    }

    /// Turn the outcome of a finished read into at most `size` bytes of
    /// stream result.
    fn finish_read(&mut self, result: VfsResult<Vec<u8>>, size: usize) -> StreamResult<Bytes> {
        let mut data = result.map_err(stream_error)?;
        if data.is_empty() {
            self.closed = true;
            return Err(StreamError::Closed);
        }
        // A read fetched by `ready` may be longer than this call asked for;
        // the rest is read again later.
        data.truncate(size);
        self.position += data.len() as u64;
        Ok(Bytes::from(data))
    }
}

#[async_trait::async_trait]
impl<S: VfsStorage + Clone + 'static> Pollable for VfsInputStream<S> {
    async fn ready(&mut self) {
        // Readiness is the outstanding read (if any) finishing; its result is
        // picked up by the next `read`.
        if self.fetched.is_some() {
            return;
        }
        if let Some(reading) = self.reading.as_mut() {
            // By reference: dropping this future leaves the read where it is.
            let result = reading.as_mut().await;
            self.reading = None;
            self.wanted = None;
            self.fetched = Some(result);
        } else if let Some(size) = self.wanted {
            let result = self.start_read(size).await;
            self.wanted = None;
            self.fetched = Some(result);
        }
    }
}

#[async_trait::async_trait]
impl<S: VfsStorage + Clone + 'static> InputStream for VfsInputStream<S> {
    fn read(&mut self, size: usize) -> StreamResult<Bytes> {
        if self.closed {
            return Err(StreamError::Closed);
        }
        if size == 0 {
            return Ok(Bytes::new());
        }
        if let Some(result) = self.fetched.take() {
            return self.finish_read(result, size);
        }
        let result = if self.storage.runs_to_completion() {
            // One read at a time, kept until it is done.
            let mut reading = match self.reading.take() {
                Some(reading) => reading,
                None => Box::pin(self.start_read(size)),
            };
            let result = poll_kept(&mut reading);
            if result.is_none() {
                self.reading = Some(reading);
            }
            result
        } else {
            try_now(self.start_read(size))
        };
        match result {
            Some(result) => {
                self.wanted = None;
                self.finish_read(result, size)
            }
            None => {
                // Nothing available yet: the guest waits on `ready` and retries.
                self.wanted = Some(size);
                Ok(Bytes::new())
            }
        }
    }

    async fn blocking_read(&mut self, size: usize) -> StreamResult<Bytes> {
        if self.closed {
            return Err(StreamError::Closed);
        }
        if size == 0 {
            return Ok(Bytes::new());
        }
        self.ready().await;
        if let Some(result) = self.fetched.take() {
            return self.finish_read(result, size);
        }
        let result = self.start_read(size).await;
        self.wanted = None;
        self.finish_read(result, size)
    }
}

/// An output stream for writing to a VFS file.
///
/// Every write goes straight to storage, so a failure (such as the
/// filesystem being full) is reported to the guest by the write or flush that
/// caused it rather than being lost.
pub struct VfsOutputStream<S: VfsStorage + Clone + 'static> {
    /// The VFS storage backend.
    storage: S,
    /// Path to the file.
    path: String,
    /// Current write position in the file, or None for append mode.
    position: Option<u64>,
    /// Bytes accepted by [`OutputStream::write`] whose write couldn't finish
    /// straight away; retried by the next stream call or [`Pollable::ready`].
    queued: Option<Bytes>,
    /// Failure of a write that finished after `write` returned, reported by
    /// the next stream call.
    error: Option<VfsError>,
    /// The write of `queued` under way in a storage that finishes what it
    /// starts.
    writing: Option<Kept<VfsResult<u64>>>,
    /// Whether the stream has been closed.
    closed: bool,
}

impl<S: VfsStorage + Clone + 'static> VfsOutputStream<S> {
    /// Create a new VFS output stream for writing at a specific offset.
    pub fn write_at(storage: S, path: String, offset: u64) -> Self {
        Self::new(storage, path, Some(offset))
    }

    /// Create a new VFS output stream for appending to a file.
    pub fn append(storage: S, path: String) -> Self {
        Self::new(storage, path, None)
    }

    fn new(storage: S, path: String, position: Option<u64>) -> Self {
        Self {
            storage,
            path,
            position,
            queued: None,
            error: None,
            writing: None,
            closed: false,
        }
    }

    /// Write `bytes`, resolving to the position just past them.
    fn start_write(&self, bytes: Bytes) -> impl Future<Output = VfsResult<u64>> + use<S> {
        let storage = self.storage.clone();
        let path = self.path.clone();
        let position = self.position;
        async move {
            match position {
                Some(pos) => {
                    storage.write_at(&path, pos, &bytes).await?;
                    Ok(pos + bytes.len() as u64)
                }
                // Append mode: storage finds the end and writes there in one
                // step, so concurrent appenders don't overwrite each other.
                None => storage.append(&path, &bytes).await,
            }
        }
    }

    /// Record the outcome of a finished write.
    fn finish_write(&mut self, result: VfsResult<u64>) -> StreamResult<()> {
        let end = result.map_err(stream_error)?;
        // Appends stay appends: every write goes to the end as it is then.
        if self.position.is_some() {
            self.position = Some(end);
        }
        Ok(())
    }

    /// Report the result of earlier writes; `Ok(false)` if one still can't
    /// finish.
    fn check_previous(&mut self) -> StreamResult<bool> {
        if self.closed {
            return Err(StreamError::Closed);
        }
        if let Some(err) = self.error.take() {
            return Err(stream_error(err));
        }
        if let Some(writing) = self.writing.as_mut() {
            let Some(result) = poll_kept(writing) else {
                return Ok(false);
            };
            self.writing = None;
            self.queued = None;
            self.finish_write(result)?;
        } else if let Some(bytes) = self.queued.clone() {
            let Some(result) = try_now(self.start_write(bytes)) else {
                return Ok(false);
            };
            self.queued = None;
            self.finish_write(result)?;
        }
        Ok(true)
    }

    /// Record the outcome of a write that finished after `write` returned.
    fn finish_late(&mut self, result: VfsResult<u64>) {
        self.queued = None;
        match result {
            // As in `finish_write`: appends stay appends.
            Ok(end) if self.position.is_some() => self.position = Some(end),
            Ok(_) => {}
            Err(err) => self.error = Some(err),
        }
    }
}

#[async_trait::async_trait]
impl<S: VfsStorage + Clone + 'static> Pollable for VfsOutputStream<S> {
    async fn ready(&mut self) {
        if let Some(writing) = self.writing.as_mut() {
            // By reference: dropping this future leaves the write where it
            // is, to be waited for again.
            let result = writing.as_mut().await;
            self.writing = None;
            self.finish_late(result);
        } else if let Some(bytes) = self.queued.clone() {
            // `queued` is only cleared once the write is done, so dropping
            // this future part-way leaves it to be retried.
            let result = self.start_write(bytes).await;
            self.finish_late(result);
        }
    }
}

#[async_trait::async_trait]
impl<S: VfsStorage + Clone + 'static> OutputStream for VfsOutputStream<S> {
    fn write(&mut self, bytes: Bytes) -> StreamResult<()> {
        if !self.check_previous()? {
            return Err(StreamError::trap(
                "write not permitted: previous write still in progress",
            ));
        }
        if bytes.is_empty() {
            return Ok(());
        }
        if self.storage.runs_to_completion() {
            // Started once and kept: starting it again would write twice.
            let mut writing: Kept<VfsResult<u64>> = Box::pin(self.start_write(bytes.clone()));
            return match poll_kept(&mut writing) {
                Some(result) => self.finish_write(result),
                None => {
                    self.writing = Some(writing);
                    self.queued = Some(bytes);
                    Ok(())
                }
            };
        }
        match try_now(self.start_write(bytes.clone())) {
            Some(result) => self.finish_write(result),
            None => {
                self.queued = Some(bytes);
                Ok(())
            }
        }
    }

    fn flush(&mut self) -> StreamResult<()> {
        // Nothing is buffered; a still-queued write completes via `ready`.
        self.check_previous().map(|_| ())
    }

    fn check_write(&mut self) -> StreamResult<usize> {
        if self.check_previous()? {
            Ok(64 * 1024) // 64KB
        } else {
            Ok(0)
        }
    }

    async fn blocking_write_and_flush(&mut self, bytes: Bytes) -> StreamResult<()> {
        self.ready().await;
        self.check_previous()?;
        if bytes.is_empty() {
            return Ok(());
        }
        let result = self.start_write(bytes).await;
        self.finish_write(result)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::storage::{ArcStorage, InMemoryStorage};

    /// A host file with a path, which `reopen_for_append` needs.
    fn named_file() -> (tempfile::NamedTempFile, Arc<std::fs::File>) {
        let named = tempfile::NamedTempFile::new().unwrap();
        let file = Arc::new(named.as_file().try_clone().unwrap());
        (named, file)
    }

    fn appender(file: &std::fs::File) -> Arc<std::fs::File> {
        Arc::new(crate::file_io::reopen_for_append(file).unwrap())
    }

    /// Appenders on separate handles to one host file, plus a plain host
    /// writer appending to it, all land every record intact: the OS picks
    /// the end at each write, so none overwrites another.
    #[test]
    fn real_appenders_on_separate_handles_keep_every_record() {
        const RECORDS: usize = 200;
        let named = tempfile::NamedTempFile::new().unwrap();
        let mut writers: Vec<std::thread::JoinHandle<()>> = (0..2)
            .map(|w| {
                // Each guest-side appender gets its own open of the file, as
                // two sandboxes sharing a mount would.
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(named.path())
                    .unwrap();
                let mut stream = RealFileOutputStream::append(appender(&file), None);
                std::thread::spawn(move || {
                    for r in 0..RECORDS {
                        let record = format!("s{w}-{r:03}\n");
                        stream.write(Bytes::from(record)).unwrap();
                    }
                })
            })
            .collect();
        let path = named.path().to_path_buf();
        writers.push(std::thread::spawn(move || {
            use std::io::Write;
            let mut host = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            for r in 0..RECORDS {
                host.write_all(format!("host-{r:03}\n").as_bytes()).unwrap();
            }
        }));
        for w in writers {
            w.join().unwrap();
        }
        let log = std::fs::read_to_string(named.path()).unwrap();
        let mut lines: Vec<&str> = log.lines().collect();
        lines.sort_unstable();
        let mut expected: Vec<String> = ["s0", "s1", "host"]
            .iter()
            .flat_map(|tag| (0..RECORDS).map(move |r| format!("{tag}-{r:03}")))
            .collect();
        expected.sort_unstable();
        assert_eq!(lines, expected);
    }

    #[test]
    fn test_real_streams_independent_offsets_and_append() {
        let (_named, file) = named_file();
        write_at(&file, b"hello world", 0).unwrap();
        let mut first = RealFileInputStream::new(Arc::clone(&file), 0);
        let mut second = RealFileInputStream::new(Arc::clone(&file), 6);
        let mut output = RealFileOutputStream::write_at(Arc::clone(&file), 6, None);
        let mut append = RealFileOutputStream::append(appender(&file), None);

        assert_eq!(&*first.read(5).unwrap(), b"hello");
        output.write(Bytes::from_static(b"Rust")).unwrap();
        append.write(Bytes::from_static(b"!")).unwrap();
        output.write(Bytes::from_static(b"?")).unwrap();
        assert_eq!(&*second.read(6).unwrap(), b"Rust?!");
        assert_eq!(&*first.read(7).unwrap(), b" Rust?!");
        assert!(matches!(second.read(1), Err(StreamError::Closed)));
    }

    #[test]
    fn real_output_stream_respects_max_size() {
        let (_named, file) = named_file();
        let mut output = RealFileOutputStream::write_at(Arc::clone(&file), 0, Some(4));
        output.write(Bytes::from_static(b"1234")).unwrap();
        assert!(output.write(Bytes::from_static(b"5")).is_err());
        let mut append = RealFileOutputStream::append(appender(&file), Some(4));
        assert!(append.write(Bytes::from_static(b"5")).is_err());
        assert_eq!(file.metadata().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn test_vfs_input_stream_read() {
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::new()));
        storage.write("/test.txt", b"hello world").await.unwrap();

        let mut stream = VfsInputStream::new(storage.clone(), "/test.txt".to_string(), 0);

        // Read all content
        let result = stream.read(100).unwrap();
        assert_eq!(&*result, b"hello world");

        // Reading again should return Closed (EOF)
        let err = stream.read(100).unwrap_err();
        assert!(matches!(err, StreamError::Closed));
    }

    #[tokio::test]
    async fn test_vfs_input_stream_read_at_offset() {
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::new()));
        storage.write("/test.txt", b"hello world").await.unwrap();

        // Start reading from offset 6
        let mut stream = VfsInputStream::new(storage.clone(), "/test.txt".to_string(), 6);

        let result = stream.read(100).unwrap();
        assert_eq!(&*result, b"world");
    }

    #[tokio::test]
    async fn test_vfs_input_stream_partial_read() {
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::new()));
        storage.write("/test.txt", b"hello world").await.unwrap();

        let mut stream = VfsInputStream::new(storage.clone(), "/test.txt".to_string(), 0);

        // Read only 5 bytes
        let result = stream.read(5).unwrap();
        assert_eq!(&*result, b"hello");

        // Read remaining
        let result = stream.read(100).unwrap();
        assert_eq!(&*result, b" world");
    }

    #[tokio::test]
    async fn test_vfs_output_stream_write() {
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::new()));
        // Create empty file first
        storage.write("/test.txt", b"").await.unwrap();

        let mut stream = VfsOutputStream::write_at(storage.clone(), "/test.txt".to_string(), 0);

        stream.write(Bytes::from("hello")).unwrap();
        stream.flush().unwrap();

        // Verify content
        let content = storage.read("/test.txt").await.unwrap();
        assert_eq!(&content, b"hello");
    }

    #[tokio::test]
    async fn test_vfs_output_stream_write_at_offset() {
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::new()));
        storage.write("/test.txt", b"XXXXX world").await.unwrap();

        // Write at offset 0
        let mut stream = VfsOutputStream::write_at(storage.clone(), "/test.txt".to_string(), 0);

        stream.write(Bytes::from("hello")).unwrap();
        stream.flush().unwrap();

        // Verify content - should overwrite first 5 chars
        let content = storage.read("/test.txt").await.unwrap();
        assert_eq!(&content, b"hello world");
    }

    #[tokio::test]
    async fn test_vfs_output_stream_append() {
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::new()));
        storage.write("/test.txt", b"hello").await.unwrap();

        // Append to file
        let mut stream = VfsOutputStream::append(storage.clone(), "/test.txt".to_string());

        stream.write(Bytes::from(" world")).unwrap();
        stream.flush().unwrap();

        // Verify content
        let content = storage.read("/test.txt").await.unwrap();
        assert_eq!(&content, b"hello world");
    }

    #[tokio::test]
    async fn test_vfs_output_stream_append_to_nonexistent() {
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::new()));

        // Append to non-existent file (should start at offset 0)
        let mut stream = VfsOutputStream::append(storage.clone(), "/new.txt".to_string());

        stream.write(Bytes::from("new content")).unwrap();
        stream.flush().unwrap();

        // Verify content
        let content = storage.read("/new.txt").await.unwrap();
        assert_eq!(&content, b"new content");
    }

    #[tokio::test]
    async fn test_vfs_output_stream_multiple_appends() {
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::new()));
        storage.write("/test.txt", b"").await.unwrap();

        let mut stream = VfsOutputStream::append(storage.clone(), "/test.txt".to_string());

        stream.write(Bytes::from("one")).unwrap();
        stream.flush().unwrap();
        stream.write(Bytes::from("two")).unwrap();
        stream.flush().unwrap();
        stream.write(Bytes::from("three")).unwrap();
        stream.flush().unwrap();

        let content = storage.read("/test.txt").await.unwrap();
        assert_eq!(&content, b"onetwothree");
    }

    /// Two append streams open on one file both append; neither turns
    /// positional after its first write and overwrites the other.
    #[tokio::test]
    async fn interleaved_append_streams_do_not_overwrite_each_other() {
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::new()));
        let mut streams = [
            VfsOutputStream::append(storage.clone(), "/log".to_string()),
            VfsOutputStream::append(storage.clone(), "/log".to_string()),
        ];
        for (which, bytes) in [(0, "a1 "), (1, "b1 "), (0, "a2 "), (1, "b2 ")] {
            streams[which]
                .blocking_write_and_flush(Bytes::from(bytes))
                .await
                .unwrap();
        }
        assert_eq!(storage.read("/log").await.unwrap(), b"a1 b1 a2 b2 ");
    }

    #[tokio::test]
    async fn test_vfs_output_stream_write_lands_without_flush() {
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::new()));
        storage.write("/test.txt", b"").await.unwrap();

        {
            let mut stream = VfsOutputStream::write_at(storage.clone(), "/test.txt".to_string(), 0);
            stream.write(Bytes::from("hello")).unwrap();
        }

        let content = storage.read("/test.txt").await.unwrap();
        assert_eq!(&content, b"hello");
    }

    /// A full filesystem must fail the write that overflows it, with an error
    /// `filesystem-error-code` can map to `ENOSPC`, instead of being dropped.
    #[tokio::test]
    async fn test_vfs_output_stream_reports_quota_error() {
        // Room for the file entry plus four bytes.
        let max_bytes = crate::ENTRY_OVERHEAD_BYTES + "/test.txt".len() as u64 + 4;
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::with_max_bytes(max_bytes)));
        storage.write("/test.txt", b"").await.unwrap();
        let mut stream = VfsOutputStream::write_at(storage.clone(), "/test.txt".to_string(), 0);

        let err = stream
            .blocking_write_and_flush(Bytes::from("too long"))
            .await
            .unwrap_err();
        let StreamError::LastOperationFailed(err) = err else {
            panic!("expected LastOperationFailed, got {err:?}");
        };
        assert!(matches!(
            err.downcast_ref::<VfsError>(),
            Some(VfsError::QuotaExceeded(_))
        ));
        assert!(matches!(
            stream.write(Bytes::from("12345")),
            Err(StreamError::LastOperationFailed(_))
        ));
    }

    #[tokio::test]
    async fn test_vfs_streams_closed_error() {
        let storage = ArcStorage::new(Arc::new(InMemoryStorage::new()));
        storage.write("/test.txt", b"hello").await.unwrap();

        // Read until closed
        let mut input = VfsInputStream::new(storage.clone(), "/test.txt".to_string(), 0);
        let _ = input.read(100).unwrap(); // Read all
        let _ = input.read(100); // Triggers closed

        // Subsequent reads should return Closed
        let err = input.read(100).unwrap_err();
        assert!(matches!(err, StreamError::Closed));
    }

    /// A stream write that can't take the storage lock straight away finishes
    /// later; it must not be lost or reported as done early.
    #[tokio::test]
    async fn stream_write_completes_after_contention() {
        let inner = Arc::new(InMemoryStorage::new());
        inner.write("/f", b"").await.unwrap();
        let storage = ArcStorage::new(inner.clone());
        let mut stream = VfsOutputStream::write_at(storage, "/f".to_string(), 0);

        let guard = inner.hold_lock().await;
        stream.write(Bytes::from_static(b"hello")).unwrap();
        assert_eq!(stream.check_write().unwrap(), 0, "write still in progress");
        drop(guard);

        stream.ready().await;
        assert!(stream.check_write().unwrap() > 0);
        assert_eq!(inner.read("/f").await.unwrap(), b"hello");
    }

    /// Give a storage op that should not be blocked a bounded time to finish.
    async fn finishes<T>(fut: impl Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(5), fut)
            .await
            .unwrap_or_else(|_| panic!("storage op stalled behind an unpolled stream operation"))
    }

    /// A write that hit a contended lock must not keep a place in the lock
    /// queue while nobody polls it, or the next storage op stalls the store.
    #[tokio::test]
    async fn unpolled_stream_write_does_not_stall_storage() {
        let inner = Arc::new(InMemoryStorage::new());
        inner.write("/f", b"").await.unwrap();
        let mut stream = VfsOutputStream::write_at(ArcStorage::new(inner.clone()), "/f".into(), 0);

        let guard = inner.hold_lock().await;
        stream.write(Bytes::from_static(b"hello")).unwrap();
        drop(guard);

        finishes(inner.write("/g", b"other")).await.unwrap();
        finishes(stream.ready()).await;
        stream.flush().unwrap();
        assert_eq!(inner.read("/f").await.unwrap(), b"hello");
    }

    /// A storage that does its work in a task of its own, as a volume's
    /// does: once polled an operation runs to its end, whoever is waiting,
    /// and starting it again does it twice.
    #[derive(Clone)]
    struct Detached {
        inner: Arc<InMemoryStorage>,
        /// Operations wait here until the test lets them through.
        gate: Arc<tokio::sync::Semaphore>,
        started: Arc<std::sync::atomic::AtomicUsize>,
        keeps_futures: bool,
    }

    impl Detached {
        fn new(keeps_futures: bool) -> Self {
            Self {
                inner: Arc::new(InMemoryStorage::new()),
                gate: Arc::new(tokio::sync::Semaphore::new(0)),
                started: Arc::default(),
                keeps_futures,
            }
        }

        fn started(&self) -> usize {
            self.started.load(std::sync::atomic::Ordering::Relaxed)
        }

        /// Let `n` operations through.
        fn open(&self, n: usize) {
            self.gate.add_permits(n);
        }
    }

    #[async_trait::async_trait]
    impl VfsStorage for Detached {
        fn runs_to_completion(&self) -> bool {
            self.keeps_futures
        }

        async fn read_at(&self, path: &str, offset: u64, len: u64) -> VfsResult<Vec<u8>> {
            let (this, path) = (self.clone(), path.to_string());
            self.started
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tokio::spawn(async move {
                this.gate.acquire().await.unwrap().forget();
                this.inner.read_at(&path, offset, len).await
            })
            .await
            .unwrap()
        }

        async fn append(&self, path: &str, data: &[u8]) -> VfsResult<u64> {
            let (this, path, data) = (self.clone(), path.to_string(), data.to_vec());
            self.started
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tokio::spawn(async move {
                this.gate.acquire().await.unwrap().forget();
                this.inner.append(&path, &data).await
            })
            .await
            .unwrap()
        }

        async fn write_at(&self, path: &str, offset: u64, data: &[u8]) -> VfsResult<()> {
            self.inner.write_at(path, offset, data).await
        }

        async fn read(&self, path: &str) -> VfsResult<Vec<u8>> {
            self.inner.read(path).await
        }

        async fn write(&self, path: &str, data: &[u8]) -> VfsResult<()> {
            self.inner.write(path, data).await
        }

        async fn set_size(&self, path: &str, size: u64) -> VfsResult<()> {
            self.inner.set_size(path, size).await
        }

        async fn delete(&self, path: &str) -> VfsResult<()> {
            self.inner.delete(path).await
        }

        async fn exists(&self, path: &str) -> VfsResult<bool> {
            self.inner.exists(path).await
        }

        async fn list(&self, path: &str) -> VfsResult<Vec<crate::DirEntry>> {
            self.inner.list(path).await
        }

        async fn stat(&self, path: &str) -> VfsResult<crate::Metadata> {
            self.inner.stat(path).await
        }

        async fn mkdir(&self, path: &str) -> VfsResult<()> {
            self.inner.mkdir(path).await
        }

        async fn rmdir(&self, path: &str) -> VfsResult<()> {
            self.inner.rmdir(path).await
        }

        async fn rename(&self, from: &str, to: &str) -> VfsResult<()> {
            self.inner.rename(from, to).await
        }
    }

    /// Poll `fut` once and drop it, as a `poll` of several pollables does to
    /// the ones that weren't ready first.
    async fn poll_once_and_drop(fut: impl Future<Output = ()>) {
        let mut fut = pin!(fut);
        let poll = std::future::poll_fn(|cx| Poll::Ready(fut.as_mut().poll(cx))).await;
        assert!(poll.is_pending());
        // Give the storage's task a turn, so the operation is under way.
        tokio::task::yield_now().await;
    }

    /// A write to a storage that finishes what it starts is started once,
    /// however often the stream is asked about it or its wait is abandoned.
    #[tokio::test]
    async fn a_write_that_runs_to_completion_is_started_once() {
        let storage = Detached::new(true);
        let mut stream = VfsOutputStream::append(storage.clone(), "/log".to_string());

        stream.write(Bytes::from_static(b"line\n")).unwrap();
        assert_eq!(stream.check_write().unwrap(), 0, "still in progress");
        stream.flush().unwrap();
        assert_eq!(stream.check_write().unwrap(), 0);
        poll_once_and_drop(stream.ready()).await;
        poll_once_and_drop(stream.ready()).await;
        assert_eq!(storage.started(), 1);

        storage.open(1);
        finishes(stream.ready()).await;
        assert!(stream.check_write().unwrap() > 0);
        assert_eq!(storage.inner.read("/log").await.unwrap(), b"line\n");
        assert_eq!(storage.started(), 1);

        // The next write is one more, and a failure is reported by the call
        // after it.
        storage.open(2);
        stream.write(Bytes::from_static(b"next\n")).unwrap();
        finishes(stream.ready()).await;
        assert_eq!(storage.inner.read("/log").await.unwrap(), b"line\nnext\n");
        assert_eq!(storage.started(), 2);
    }

    /// The contract other storages keep: a write whose future was dropped
    /// did nothing, so it is started again. On a storage that doesn't keep
    /// it, that writes twice, which is why such a storage says so.
    #[tokio::test]
    async fn a_write_that_is_started_again_lands_twice() {
        let storage = Detached::new(false);
        let mut stream = VfsOutputStream::append(storage.clone(), "/log".to_string());
        storage.open(8);
        stream.write(Bytes::from_static(b"line\n")).unwrap();
        finishes(stream.ready()).await;
        tokio::task::yield_now().await;
        assert_eq!(storage.started(), 2);
        assert_eq!(storage.inner.read("/log").await.unwrap(), b"line\nline\n");
    }

    #[tokio::test]
    async fn a_read_that_runs_to_completion_is_started_once() {
        let storage = Detached::new(true);
        storage.inner.write("/f", b"hello world").await.unwrap();
        let mut stream = VfsInputStream::new(storage.clone(), "/f".to_string(), 0);

        assert!(stream.read(5).unwrap().is_empty(), "not there yet");
        assert!(stream.read(5).unwrap().is_empty());
        poll_once_and_drop(stream.ready()).await;
        assert_eq!(storage.started(), 1);

        storage.open(1);
        finishes(stream.ready()).await;
        assert_eq!(&*stream.read(5).unwrap(), b"hello");
        assert_eq!(storage.started(), 1);

        // The rest in one blocking read, which waits for a read under way.
        storage.open(2);
        assert!(stream.read(100).unwrap().is_empty());
        assert_eq!(
            &*finishes(stream.blocking_read(100)).await.unwrap(),
            b" world"
        );
        assert_eq!(storage.started(), 2);
    }

    /// Same for a read: a parked read must not block a later writer.
    #[tokio::test]
    async fn unpolled_stream_read_does_not_stall_storage() {
        let inner = Arc::new(InMemoryStorage::new());
        inner.write("/f", b"hello").await.unwrap();
        let mut stream = VfsInputStream::new(ArcStorage::new(inner.clone()), "/f".into(), 0);

        let guard = inner.hold_write_lock().await;
        assert!(stream.read(5).unwrap().is_empty(), "read can't finish yet");
        drop(guard);

        finishes(inner.write("/g", b"other")).await.unwrap();
        finishes(stream.ready()).await;
        assert_eq!(&*stream.read(5).unwrap(), b"hello");
    }
}
