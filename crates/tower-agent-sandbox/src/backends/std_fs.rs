//! 原生 `std::fs` 后端：本地工作区的默认实现。
//!
//! 直接映射到宿主目录，不经过 OpenDAL 的 key 抽象；因此保留真实权限位、
//! 符号链接语义与流式文件操作。虚拟路径语义（包含性检查、配额、审计、
//! 命名空间合成）仍由 [`Workspace`](crate::Workspace) 负责。

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    time::SystemTime,
};

use async_trait::async_trait;
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};

use crate::{
    backend::{Backend, BackendCapabilities, BackendEntry, BackendMetadata, WriteOptions},
    VfsError, VfsKind,
};

/// 直接读写宿主目录的后端。
#[derive(Debug, Clone)]
pub struct StdFsBackend {
    root: PathBuf,
    /// 进程内锁作用域（规范化宿主根的字符串形式）。
    scope: String,
}

impl StdFsBackend {
    /// 用宿主根目录构造。
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let scope = root.to_string_lossy().into_owned();
        Self { root, scope }
    }

    /// 宿主根目录。
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn host(&self, key: &str) -> PathBuf {
        let key = key.trim_matches('/');
        if key.is_empty() {
            self.root.clone()
        } else {
            self.root.join(key)
        }
    }

    fn map_error(key: &str, error: std::io::Error) -> VfsError {
        match error.kind() {
            ErrorKind::NotFound => VfsError::NotFound(key.to_owned()),
            ErrorKind::PermissionDenied => VfsError::PermissionDenied(key.to_owned()),
            ErrorKind::AlreadyExists => VfsError::ConditionNotMatch(key.to_owned()),
            ErrorKind::IsADirectory => VfsError::IsADirectory(key.to_owned()),
            ErrorKind::NotADirectory => VfsError::NotADirectory(key.to_owned()),
            _ if error.raw_os_error() == Some(libc::ENOTEMPTY) => {
                VfsError::DirectoryNotEmpty(key.to_owned())
            }
            _ if error.raw_os_error() == Some(libc::EEXIST) => {
                VfsError::ConditionNotMatch(key.to_owned())
            }
            _ => VfsError::Backend(format!("{key}: {error}")),
        }
    }

    /// 基于 `len + mtime + inode` 的弱 ETag：本地文件系统没有真正的版本号，
    /// 但足以让 `modify` 发现“读完之后被别人改过”。
    fn weak_etag(metadata: &std::fs::Metadata) -> String {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            format!(
                "v1:{}:{}.{}:{}",
                metadata.len(),
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ino()
            )
        }
        #[cfg(not(unix))]
        {
            format!("v1:{}:{:?}", metadata.len(), metadata.modified())
        }
    }

    fn entry(key: String, kind: VfsKind, len: u64) -> BackendEntry {
        BackendEntry { key, kind, len }
    }

    async fn walk(&self, key: &str, recursive: bool) -> Result<Vec<BackendEntry>, VfsError> {
        let base_key = key.trim_matches('/').to_owned();
        let base = self.host(key);
        let mut out = Vec::new();
        let mut stack = vec![(base, base_key)];
        while let Some((dir, dir_key)) = stack.pop() {
            let mut reader = tokio::fs::read_dir(&dir)
                .await
                .map_err(|error| Self::map_error(&dir_key, error))?;
            while let Some(entry) = reader
                .next_entry()
                .await
                .map_err(|error| Self::map_error(&dir_key, error))?
            {
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    // 虚拟路径是 UTF-8；非 UTF-8 名字无法表示，跳过。
                    continue;
                };
                let child_key = if dir_key.is_empty() {
                    name.to_owned()
                } else {
                    format!("{dir_key}/{name}")
                };
                // `file_type` 不跟随符号链接：目录链接当普通文件，避免遍历成环。
                let file_type = entry
                    .file_type()
                    .await
                    .map_err(|error| Self::map_error(&child_key, error))?;
                if file_type.is_dir() {
                    out.push(Self::entry(child_key.clone(), VfsKind::Directory, 0));
                    if recursive {
                        stack.push((entry.path(), child_key));
                    }
                } else {
                    let len = if file_type.is_file() {
                        entry
                            .metadata()
                            .await
                            .map(|metadata| metadata.len())
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    out.push(Self::entry(child_key, VfsKind::File, len));
                }
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl Backend for StdFsBackend {
    async fn read(&self, key: &str) -> Result<Vec<u8>, VfsError> {
        tokio::fs::read(self.host(key))
            .await
            .map_err(|error| Self::map_error(key, error))
    }

    async fn read_range(&self, key: &str, start: u64, end: u64) -> Result<Vec<u8>, VfsError> {
        use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
        if end <= start {
            return Ok(Vec::new());
        }
        let len = tokio::fs::metadata(self.host(key))
            .await
            .map_err(|error| Self::map_error(key, error))?
            .len();
        if start >= len {
            return Ok(Vec::new());
        }
        // 显式钳制，避免调用方传 `u64::MAX` 时分配超大缓冲。
        let end = end.min(len);
        let mut file = tokio::fs::File::open(self.host(key))
            .await
            .map_err(|error| Self::map_error(key, error))?;
        file.seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(|error| Self::map_error(key, error))?;
        let mut buffer = vec![0u8; usize::try_from(end - start).unwrap_or(usize::MAX)];
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|error| Self::map_error(key, error))?;
        buffer.truncate(read);
        Ok(buffer)
    }

    async fn stat(&self, key: &str) -> Result<BackendMetadata, VfsError> {
        let metadata = tokio::fs::metadata(self.host(key))
            .await
            .map_err(|error| Self::map_error(key, error))?;
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt as _;
            Some(metadata.permissions().mode())
        };
        #[cfg(not(unix))]
        let mode = None;
        Ok(BackendMetadata {
            kind: if metadata.is_dir() {
                VfsKind::Directory
            } else {
                VfsKind::File
            },
            len: metadata.len(),
            etag: Some(Self::weak_etag(&metadata)),
            last_modified: metadata.modified().ok(),
            content_type: None,
            mode,
        })
    }

    async fn list(&self, key: &str, recursive: bool) -> Result<Vec<BackendEntry>, VfsError> {
        self.walk(key, recursive).await
    }

    async fn write(
        &self,
        key: &str,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), VfsError> {
        let host = self.host(key);
        if let Some(expected) = options.if_match.as_deref() {
            let current = self.stat(key).await?;
            if current.etag.as_deref() != Some(expected) {
                return Err(VfsError::ConditionNotMatch(format!(
                    "{key}: expected {expected}, found {:?}",
                    current.etag
                )));
            }
        }
        if !options.overwrite {
            // `create_new` 是原子的“不存在才写”。
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&host)
                .await
                .map_err(|error| Self::map_error(key, error))?;
            file.write_all(data)
                .await
                .map_err(|error| Self::map_error(key, error))?;
            file.flush()
                .await
                .map_err(|error| Self::map_error(key, error))?;
            return Ok(());
        }
        if options.atomic || options.if_match.is_some() {
            // 同目录临时文件 + rename：崩溃时不会留下半个文件。
            let parent = host.parent().unwrap_or(&self.root);
            let temp = parent.join(format!(
                ".tower-agent-tmp-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0)
            ));
            let write_result = async {
                let mut file = tokio::fs::File::create(&temp)
                    .await
                    .map_err(|error| Self::map_error(key, error))?;
                file.write_all(data)
                    .await
                    .map_err(|error| Self::map_error(key, error))?;
                file.sync_all()
                    .await
                    .map_err(|error| Self::map_error(key, error))?;
                tokio::fs::rename(&temp, &host)
                    .await
                    .map_err(|error| Self::map_error(key, error))
            }
            .await;
            if write_result.is_err() {
                let _ = tokio::fs::remove_file(&temp).await;
            }
            return write_result;
        }
        tokio::fs::write(&host, data)
            .await
            .map_err(|error| Self::map_error(key, error))
    }

    async fn create_dir(&self, key: &str) -> Result<(), VfsError> {
        tokio::fs::create_dir_all(self.host(key))
            .await
            .map_err(|error| Self::map_error(key, error))
    }

    async fn delete(&self, key: &str, recursive: bool) -> Result<(), VfsError> {
        let host = self.host(key);
        let metadata = tokio::fs::symlink_metadata(&host)
            .await
            .map_err(|error| Self::map_error(key, error))?;
        if metadata.is_dir() {
            if recursive {
                tokio::fs::remove_dir_all(&host)
                    .await
                    .map_err(|error| Self::map_error(key, error))
            } else {
                tokio::fs::remove_dir(&host)
                    .await
                    .map_err(|error| Self::map_error(key, error))
            }
        } else {
            tokio::fs::remove_file(&host)
                .await
                .map_err(|error| Self::map_error(key, error))
        }
    }

    async fn write_at(&self, key: &str, offset: u64, data: &[u8]) -> Result<(), VfsError> {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.host(key))
            .await
            .map_err(|error| Self::map_error(key, error))?;
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|error| Self::map_error(key, error))?;
        file.write_all(data)
            .await
            .map_err(|error| Self::map_error(key, error))?;
        file.flush()
            .await
            .map_err(|error| Self::map_error(key, error))
    }

    async fn set_len(&self, key: &str, len: u64) -> Result<(), VfsError> {
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(self.host(key))
            .await
            .map_err(|error| Self::map_error(key, error))?;
        file.set_len(len)
            .await
            .map_err(|error| Self::map_error(key, error))
    }

    async fn set_times(
        &self,
        key: &str,
        accessed: Option<std::time::SystemTime>,
        modified: Option<std::time::SystemTime>,
    ) -> Result<(), VfsError> {
        let host = self.host(key);
        let mut times = std::fs::FileTimes::new();
        if let Some(accessed) = accessed {
            times = times.set_accessed(accessed);
        }
        if let Some(modified) = modified {
            times = times.set_modified(modified);
        }
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&host)
            .map_err(|error| Self::map_error(key, error))?;
        file.set_times(times)
            .map_err(|error| Self::map_error(key, error))
    }

    async fn set_mode(&self, key: &str, mode: u32) -> Result<(), VfsError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(self.host(key), std::fs::Permissions::from_mode(mode))
                .map_err(|error| Self::map_error(key, error))
        }
        #[cfg(not(unix))]
        {
            let _ = (key, mode);
            Err(VfsError::Unsupported {
                operation: "set_mode".to_owned(),
                message: "chmod is not supported on this platform".to_owned(),
            })
        }
    }

    async fn symlink(&self, target: &str, link: &str) -> Result<(), VfsError> {
        #[cfg(unix)]
        {
            tokio::fs::symlink(target, self.host(link))
                .await
                .map_err(|error| Self::map_error(link, error))
        }
        #[cfg(not(unix))]
        {
            let _ = (target, link);
            Err(VfsError::Unsupported {
                operation: "symlink".to_owned(),
                message: "symlink is not supported on this platform".to_owned(),
            })
        }
    }

    async fn read_link(&self, key: &str) -> Result<String, VfsError> {
        let target = tokio::fs::read_link(self.host(key))
            .await
            .map_err(|error| Self::map_error(key, error))?;
        target
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| VfsError::InvalidPath(format!("{key}: non-UTF-8 symlink target")))
    }

    async fn rename(&self, from: &str, to: &str) -> Result<(), VfsError> {
        match tokio::fs::rename(self.host(from), self.host(to)).await {
            Ok(()) => Ok(()),
            // 跨设备 rename 不能原子完成：交给上层 copy + delete。
            Err(error) if error.raw_os_error() == Some(libc::EXDEV) => Err(VfsError::Unsupported {
                operation: "rename".to_owned(),
                message: "cross-device rename".to_owned(),
            }),
            Err(error) => Err(Self::map_error(from, error)),
        }
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            read: true,
            write: true,
            list: true,
            rename: true,
            copy: true,
            create_dir: true,
            append: false,
            read_if_match: false,
            // 弱 ETag（len + mtime + inode）支持条件写：能让 modify 发现并重试冲突。
            write_if_match: true,
            write_if_not_exists: true,
        }
    }

    fn host_root(&self) -> Option<&Path> {
        Some(&self.root)
    }

    fn lock_scope(&self) -> Option<&str> {
        Some(&self.scope)
    }

    async fn cross_process_lock(
        &self,
        key: &str,
        timeout: std::time::Duration,
    ) -> Result<Option<crate::CrossProcessGuard>, VfsError> {
        crate::CrossProcessGuard::acquire(&self.scope, key, timeout).await
    }
}
