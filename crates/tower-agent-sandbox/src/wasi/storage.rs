//! VFS storage trait and implementations.

use std::time::SystemTime;

use async_trait::async_trait;

use super::error::{VfsError, VfsResult};

/// Metadata for a file or directory.
#[derive(Debug, Clone)]
pub struct Metadata {
    /// Whether this is a directory.
    pub is_dir: bool,
    /// Size in bytes (0 for directories).
    pub size: u64,
    /// Creation time.
    pub created: SystemTime,
    /// Last modification time.
    pub modified: SystemTime,
    /// Last access time.
    pub accessed: SystemTime,
}

impl Default for Metadata {
    fn default() -> Self {
        let now = SystemTime::now();
        Self {
            is_dir: false,
            size: 0,
            created: now,
            modified: now,
            accessed: now,
        }
    }
}

/// A directory entry returned by listing.
#[derive(Debug, Clone)]
pub struct DirEntry {
    /// Name of the entry (not full path).
    pub name: String,
    /// Metadata for the entry.
    pub metadata: Metadata,
}

/// Trait for VFS storage backends.
///
/// Implementations must be thread-safe and support async operations.
/// All paths are absolute paths starting with `/`.
///
/// Operations must be cancel-safe: the guest's non-blocking file streams poll
/// an operation once and, if it returns `Pending`, drop it and run it again
/// later from the start. A dropped operation must therefore leave no partial
/// effect that the rerun would duplicate (for example an append applied
/// twice), and must not keep holding any resource such as a lock.
#[async_trait]
pub trait VfsStorage: Send + Sync {
    /// Downcasting hook for storage-specific operations (e.g. capturing an
    /// in-memory snapshot).
    ///
    /// Concrete storages that support downcasting return `Some(self)`; the
    /// default is `None`. [`InMemoryStorage`] returns `Some` so callers can
    /// reach [`InMemoryStorage::snapshot`].
    fn as_any(&self) -> Option<&dyn core::any::Any> {
        None
    }

    /// Read file contents.
    async fn read(&self, path: &str) -> VfsResult<Vec<u8>>;

    /// Read a portion of file contents.
    async fn read_at(&self, path: &str, offset: u64, len: u64) -> VfsResult<Vec<u8>>;

    /// Write file contents (creates or overwrites).
    async fn write(&self, path: &str, data: &[u8]) -> VfsResult<()>;

    /// Write at a specific offset, extending the file if necessary.
    async fn write_at(&self, path: &str, offset: u64, data: &[u8]) -> VfsResult<()>;

    /// Truncate or extend file to the given size.
    async fn set_size(&self, path: &str, size: u64) -> VfsResult<()>;

    /// Delete a file.
    async fn delete(&self, path: &str) -> VfsResult<()>;

    /// Check if a path exists.
    async fn exists(&self, path: &str) -> VfsResult<bool>;

    /// List directory contents.
    async fn list(&self, path: &str) -> VfsResult<Vec<DirEntry>>;

    /// Get file/directory metadata.
    async fn stat(&self, path: &str) -> VfsResult<Metadata>;

    /// Create a directory.
    async fn mkdir(&self, path: &str) -> VfsResult<()>;

    /// Remove a directory (must be empty).
    async fn rmdir(&self, path: &str) -> VfsResult<()>;

    /// Rename/move a file or directory.
    async fn rename(&self, from: &str, to: &str) -> VfsResult<()>;

    /// Set the access and/or modification time of a file or directory;
    /// `None` leaves that time unchanged.
    ///
    /// The default implementation reports the operation as unsupported.
    async fn set_times(
        &self,
        path: &str,
        accessed: Option<SystemTime>,
        modified: Option<SystemTime>,
    ) -> VfsResult<()> {
        let _ = (accessed, modified);
        Err(VfsError::Unsupported(format!("set_times: {path}")))
    }

    /// Create a symbolic link at `link` pointing at `target`.
    ///
    /// Both paths are virtual absolute paths (`/a/b`). Backends that have no
    /// symlink concept (object storage) should keep the default.
    async fn symlink(&self, _target: &str, _link: &str) -> VfsResult<()> {
        Err(VfsError::Unsupported(format!("symlink: {_link}")))
    }

    /// Read the target of a symbolic link.
    async fn read_link(&self, _path: &str) -> VfsResult<String> {
        Err(VfsError::Unsupported(format!("read_link: {_path}")))
    }

    /// Synchronously create a directory.
    ///
    /// This is useful for setup code that runs before the async runtime
    /// is available. The default implementation returns an error - implementors
    /// should override this if they support sync directory creation.
    ///
    /// Implementations must not deadlock when called from inside a tokio
    /// runtime: on a current-thread runtime, [`InMemoryStorage`] waits for a
    /// contended lock for a bounded time and then returns [`VfsError::Busy`].
    fn mkdir_sync(&self, _path: &str) -> VfsResult<()> {
        Err(VfsError::Storage(
            "mkdir_sync not implemented for this storage backend".to_string(),
        ))
    }
}

