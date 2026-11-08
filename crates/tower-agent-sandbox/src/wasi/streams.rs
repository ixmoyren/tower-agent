//! WASI stream implementations backed by the workspace VFS.
//!
//! Only the VFS-backed streams are kept; real-host-file streams from the
//! original implementation are not needed here.

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use wasmtime_wasi_io::poll::Pollable;
use wasmtime_wasi_io::streams::{InputStream, OutputStream, StreamError, StreamResult};

use super::error::{VfsError, VfsResult};
use super::storage::VfsStorage;

/// Largest buffer a single stream read will allocate, regardless of the length
/// the guest asked for (1 MiB).
///
/// WASI streams are allowed to return short reads, so a guest that wants more
/// simply reads again.
pub(crate) const MAX_READ_CHUNK: usize = 1024 * 1024;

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
        if self.fetched.is_none()
            && let Some(size) = self.wanted
        {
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
        match try_now(self.start_read(size)) {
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
            closed: false,
        }
    }

    /// Write `bytes`, resolving to the position just past them.
    fn start_write(&self, bytes: Bytes) -> impl Future<Output = VfsResult<u64>> + use<S> {
        let storage = self.storage.clone();
        let path = self.path.clone();
        let position = self.position;
        async move {
            let position = match position {
                Some(pos) => pos,
                // Append mode: write at the current end of the file, or at 0
                // if it doesn't exist yet.
                None => storage.stat(&path).await.map_or(0, |meta| meta.size),
            };
            storage.write_at(&path, position, &bytes).await?;
            Ok(position + bytes.len() as u64)
        }
    }

    /// Record the outcome of a finished write.
    fn finish_write(&mut self, result: VfsResult<u64>) -> StreamResult<()> {
        // Appends become positional after the first write.
        self.position = Some(result.map_err(stream_error)?);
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
        if let Some(bytes) = self.queued.clone() {
            let Some(result) = try_now(self.start_write(bytes)) else {
                return Ok(false);
            };
            self.queued = None;
            self.finish_write(result)?;
        }
        Ok(true)
    }
}

#[async_trait::async_trait]
impl<S: VfsStorage + Clone + 'static> Pollable for VfsOutputStream<S> {
    async fn ready(&mut self) {
        // `queued` is only cleared once the write is done, so dropping this
        // future part-way leaves it to be retried.
        if let Some(bytes) = self.queued.clone() {
            let result = self.start_write(bytes).await;
            self.queued = None;
            match result {
                Ok(position) => self.position = Some(position),
                Err(err) => self.error = Some(err),
            }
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

