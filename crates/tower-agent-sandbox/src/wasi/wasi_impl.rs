//! VFS types and utilities for WASI filesystem implementation.
//!
//! This module provides the core types used by the WASI filesystem host
//! implementation: descriptors, directory iterators, and error conversion.

use std::time::{SystemTime, UNIX_EPOCH};

use super::bindings::{DirPerms, FilePerms, types};
use super::storage::{DirEntry, Metadata, VfsStorage};

/// Context for VFS operations.
#[derive(Debug)]
pub struct VfsCtx<S: VfsStorage + Clone> {
    /// The storage backend.
    pub(crate) storage: S,
    /// Preopened directories (path, dir_perms, file_perms).
    pub(crate) preopens: Vec<(String, DirPerms, FilePerms)>,
}

impl<S: VfsStorage + Clone> VfsCtx<S> {
    /// Create a new VFS context with the given storage and root preopen.
    pub fn new(storage: S) -> Self {
        Self {
            storage,
            preopens: vec![("/".to_string(), DirPerms::all(), FilePerms::all())],
        }
    }

    /// Create a new VFS context with the given storage and no preopens.
    pub fn new_empty(storage: S) -> Self {
        Self {
            storage,
            preopens: Vec::new(),
        }
    }

    /// Add a preopen directory.
    pub fn preopen(&mut self, path: impl Into<String>, dir_perms: DirPerms, file_perms: FilePerms) {
        self.preopens.push((path.into(), dir_perms, file_perms));
    }

    /// Set preopens, replacing any existing ones.
    pub fn set_preopens(&mut self, preopens: Vec<(String, DirPerms, FilePerms)>) {
        self.preopens = preopens;
    }
}

/// A view into the VFS state for WASI trait implementations.
pub struct VfsState<'a, S: VfsStorage + Clone> {
    /// The VFS context.
    pub ctx: &'a mut VfsCtx<S>,
    /// The resource table for managing descriptors.
    pub table: &'a mut wasmtime::component::ResourceTable,
}

impl<S: VfsStorage + Clone> std::fmt::Debug for VfsState<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VfsState")
            .field("preopens", &self.ctx.preopens.len())
            .finish_non_exhaustive()
    }
}

/// A file or directory descriptor in the VFS.
#[derive(Debug, Clone)]
pub struct VfsDescriptor {
    /// Absolute path within the VFS.
    pub(crate) path: String,
    /// The preopen this descriptor was opened beneath. Paths resolved against
    /// the descriptor must stay inside it.
    pub(crate) root: String,
    /// Whether this is a directory.
    pub(crate) is_dir: bool,
    /// Directory permissions (for directory descriptors).
    pub(crate) dir_perms: DirPerms,
    /// File permissions.
    pub(crate) file_perms: FilePerms,
}

impl VfsDescriptor {
    /// Create a preopen directory descriptor, which is its own root.
    pub fn dir(path: impl Into<String>, dir_perms: DirPerms, file_perms: FilePerms) -> Self {
        let path = path.into();
        Self {
            root: path.clone(),
            path,
            is_dir: true,
            dir_perms,
            file_perms,
        }
    }

    /// Create a file descriptor.
    pub fn file(path: impl Into<String>, file_perms: FilePerms) -> Self {
        let path = path.into();
        Self {
            root: path.clone(),
            path,
            is_dir: false,
            dir_perms: DirPerms::empty(),
            file_perms,
        }
    }

    /// A descriptor for `path` (already resolved) beneath the same root, with
    /// this descriptor's permissions.
    pub(crate) fn child_dir(&self, path: String) -> Self {
        Self {
            path,
            root: self.root.clone(),
            ..self.clone()
        }
    }

    /// Resolve a guest path relative to this descriptor.
    ///
    /// The result is normalized and must stay inside the descriptor's root:
    /// absolute paths and `..` components that climb out of it are refused,
    /// as they are for the host filesystem's preopens.
    pub fn resolve_path(&self, path: &str) -> super::error::VfsResult<String> {
        let outside = || super::error::VfsError::PermissionDenied(format!("path outside preopen: {path}"));
        if path.starts_with('/') {
            return Err(outside());
        }
        let joined = format!("{}/{path}", self.path.trim_end_matches('/'));
        let resolved = normalize_path(&joined).map_err(|_| outside())?;
        let root = vfs_identity(&self.root);
        let inside = root == "/"
            || resolved == root
            || resolved
                .strip_prefix(root.as_str())
                .is_some_and(|rest| rest.starts_with('/'));
        if inside { Ok(resolved) } else { Err(outside()) }
    }
}

/// Iterator over directory entries.
#[derive(Debug)]
pub struct VfsReaddirIterator {
    entries: Vec<types::DirectoryEntry>,
    index: usize,
}

impl VfsReaddirIterator {
    /// Create a new readdir iterator.
    pub fn new(entries: Vec<DirEntry>) -> Self {
        let converted: Vec<types::DirectoryEntry> = entries
            .into_iter()
            .map(|e| types::DirectoryEntry {
                name: e.name,
                type_: if e.metadata.is_dir {
                    types::DescriptorType::Directory
                } else {
                    types::DescriptorType::RegularFile
                },
            })
            .collect();
        Self {
            entries: converted,
            index: 0,
        }
    }

    /// Get the next entry.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<types::DirectoryEntry> {
        if self.index < self.entries.len() {
            let entry = self.entries[self.index].clone();
            self.index += 1;
            Some(entry)
        } else {
            None
        }
    }
}

/// Convert VfsError to WASI ErrorCode.
pub fn vfs_error_to_error_code(err: &super::error::VfsError) -> types::ErrorCode {
    use super::error::VfsError;
    match err {
        VfsError::NotFound(_) => types::ErrorCode::NoEntry,
        VfsError::PermissionDenied(_) => types::ErrorCode::NotPermitted,
        VfsError::AccessDenied(_) => types::ErrorCode::Access,
        VfsError::NameTooLong(_) => types::ErrorCode::NameTooLong,
        VfsError::TooManyOpenFiles(_) => types::ErrorCode::Quota,
        VfsError::AlreadyExists(_) => types::ErrorCode::Exist,
        VfsError::NotDirectory(_) => types::ErrorCode::NotDirectory,
        VfsError::NotFile(_) => types::ErrorCode::IsDirectory,
        VfsError::DirectoryNotEmpty(_) => types::ErrorCode::NotEmpty,
        VfsError::InvalidPath(_) => types::ErrorCode::Invalid,
        VfsError::Io(_) => types::ErrorCode::Io,
        // Only real-directory mounts produce host errors; pure VFS never does.
        VfsError::HostIo(_) => types::ErrorCode::Io,
        VfsError::Storage(_) => types::ErrorCode::Io,
        VfsError::InvalidSeek(_) => types::ErrorCode::InvalidSeek,
        VfsError::Busy(_) => types::ErrorCode::Busy,
        VfsError::Unsupported(_) => types::ErrorCode::Unsupported,
        // ENOSPC: indistinguishable from a full disk from the guest's side.
        VfsError::QuotaExceeded(_) => types::ErrorCode::InsufficientSpace,
    }
}

/// Convert SystemTime to WASI datetime.
pub fn systemtime_to_datetime(
    time: SystemTime,
) -> wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime {
            seconds: duration.as_secs(),
            nanoseconds: duration.subsec_nanos(),
        },
        Err(_) => wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime {
            seconds: 0,
            nanoseconds: 0,
        },
    }
}

/// Convert a WASI datetime to `SystemTime`.
pub(crate) fn datetime_to_systemtime(
    dt: wasmtime_wasi::p2::bindings::clocks::wall_clock::Datetime,
) -> super::error::VfsResult<SystemTime> {
    UNIX_EPOCH
        .checked_add(std::time::Duration::new(dt.seconds, dt.nanoseconds))
        .ok_or_else(|| super::error::VfsError::InvalidPath("timestamp out of range".to_string()))
}

/// The form of a VFS path used to decide whether two descriptors refer to
/// the same object, so `/a/./b` and `/a/b` compare equal.
pub(crate) fn vfs_identity(path: &str) -> String {
    normalize_path(path).unwrap_or_else(|_| path.to_string())
}

/// Metadata hash for a VFS object: stable for the same object, and changes
/// when a file's size or modification time does.
pub(crate) fn vfs_metadata_hash(path: &str, meta: &Metadata) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    vfs_identity(path).hash(&mut hasher);
    meta.is_dir.hash(&mut hasher);
    // Directory metadata carries no stored times or size.
    if !meta.is_dir {
        meta.size.hash(&mut hasher);
        meta.modified.hash(&mut hasher);
    }
    hasher.finish()
}

/// Convert Metadata to DescriptorStat.
pub fn metadata_to_stat(meta: &Metadata) -> types::DescriptorStat {
    types::DescriptorStat {
        type_: if meta.is_dir {
            types::DescriptorType::Directory
        } else {
            types::DescriptorType::RegularFile
        },
        link_count: 1,
        size: meta.size,
        data_access_timestamp: Some(systemtime_to_datetime(meta.accessed)),
        data_modification_timestamp: Some(systemtime_to_datetime(meta.modified)),
        status_change_timestamp: Some(systemtime_to_datetime(meta.modified)),
    }
}

/// Normalize an absolute VFS path (`.`/`..`, duplicate separators).
fn normalize_path(path: &str) -> Result<String, ()> {
    tower_agent_vfs::VfsPath::parse(path)
        .map(|path| path.to_string())
        .map_err(|_| ())
}
