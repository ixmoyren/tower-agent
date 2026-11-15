//! `bashkit::FileSystem` 适配器：bashkit 直接读写 [`tower_agent_plugin_sdk::vfs::Workspace`]。
//!
//! bashkit 的路径是 POSIX 绝对路径（工作区根 = `/`），所有操作都经过
//! `Workspace`，因此挂载表、只读挂载、配额、审计、路径包含性自动生效。
//! 不支持的能力（如 `mkfifo`、快照）沿用 bashkit 的默认实现。

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    time::SystemTime,
};

use bashkit::{
    DirEntry, FileSystem, FileSystemExt, FileType, FsLimits, FsUsage, Metadata, async_trait,
};
use bashkit::Result as BashkitResult;

use tower_agent_plugin_sdk::vfs::{VfsError, VfsKind, VfsPath, Workspace};

/// 用 [`Workspace`] 作为 bashkit 文件系统的适配器。
#[derive(Debug, Clone)]
pub struct WorkspaceFs {
    workspace: Workspace,
}

impl WorkspaceFs {
    /// 用工作区构造。
    #[must_use]
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }

    /// 底层工作区。
    #[must_use]
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    fn vpath(path: &Path) -> std::io::Result<VfsPath> {
        let raw = path.to_string_lossy();
        let absolute = if raw.starts_with('/') {
            raw.into_owned()
        } else {
            format!("/{raw}")
        };
        VfsPath::parse(&absolute).map_err(|error| {
            std::io::Error::new(
                ErrorKind::InvalidInput,
                format!("{}: {error}", path.display()),
            )
        })
    }

    async fn metadata(&self, path: &VfsPath) -> BashkitResult<Metadata> {
        let metadata = self.workspace.stat(path).await.map_err(|error| map_error(path, error))?;
        let modified = metadata.last_modified.unwrap_or_else(SystemTime::now);
        Ok(Metadata {
            file_type: match metadata.kind {
                VfsKind::Directory => FileType::Directory,
                VfsKind::File => FileType::File,
            },
            size: metadata.len,
            mode: metadata
                .mode
                .unwrap_or(if metadata.kind == VfsKind::Directory { 0o755 } else { 0o644 }),
            modified,
            created: modified,
        })
    }
}

#[async_trait]
impl FileSystemExt for WorkspaceFs {
    fn usage(&self) -> FsUsage {
        FsUsage::new(self.workspace.used_bytes(), 0, 0)
    }

    fn limits(&self) -> FsLimits {
        let quota = self.workspace.quota();
        FsLimits {
            max_total_bytes: quota.max_total_bytes.unwrap_or(u64::MAX),
            max_file_size: quota.max_write_bytes.unwrap_or(u64::MAX),
            ..FsLimits::unlimited()
        }
    }

    fn backend_kind(&self) -> &'static str {
        "tower-agent-workspace"
    }
}

#[async_trait]
impl FileSystem for WorkspaceFs {
    async fn read_file(&self, path: &Path) -> BashkitResult<Vec<u8>> {
        let path = Self::vpath(path)?;
        self.workspace
            .read(&path)
            .await
            .map_err(|error| map_error(&path, error))
    }

    async fn write_file(&self, path: &Path, content: &[u8]) -> BashkitResult<()> {
        let path = Self::vpath(path)?;
        self.workspace
            .write(&path, content)
            .await
            .map_err(|error| map_error(&path, error))
    }

    async fn append_file(&self, path: &Path, content: &[u8]) -> BashkitResult<()> {
        let path = Self::vpath(path)?;
        match self
            .workspace
            .modify(&path, 5, |bytes| {
                let mut next = bytes.to_vec();
                next.extend_from_slice(content);
                Some(next)
            })
            .await
        {
            Ok(_) => Ok(()),
            Err(VfsError::NotFound(_)) => self
                .workspace
                .write(&path, content)
                .await
                .map_err(|error| map_error(&path, error)),
            Err(error) => Err(map_error(&path, error)),
        }
    }

    async fn mkdir(&self, path: &Path, recursive: bool) -> BashkitResult<()> {
        let path = Self::vpath(path)?;
        if !recursive {
            return self
                .workspace
                .create_dir(&path)
                .await
                .map_err(|error| map_error(&path, error));
        }
        let mut pending = Vec::new();
        let mut current = Some(path.clone());
        while let Some(directory) = current {
            if directory.is_root() {
                break;
            }
            pending.push(directory.clone());
            current = directory.parent();
        }
        pending.reverse();
        for directory in pending {
            match self.workspace.stat(&directory).await {
                Ok(metadata) if metadata.kind == VfsKind::Directory => {}
                Ok(_) => {
                    return Err(std::io::Error::new(
                        ErrorKind::AlreadyExists,
                        format!("{directory}: exists and is not a directory"),
                    )
                    .into());
                }
                Err(VfsError::NotFound(_)) => {
                    self.workspace
                        .create_dir(&directory)
                        .await
                        .map_err(|error| map_error(&directory, error))?;
                }
                Err(error) => return Err(map_error(&directory, error)),
            }
        }
        Ok(())
    }

    async fn remove(&self, path: &Path, recursive: bool) -> BashkitResult<()> {
        let path = Self::vpath(path)?;
        self.workspace
            .remove(&path, recursive)
            .await
            .map_err(|error| map_error(&path, error))
    }

    async fn stat(&self, path: &Path) -> BashkitResult<Metadata> {
        let path = Self::vpath(path)?;
        self.metadata(&path).await
    }

    async fn read_dir(&self, path: &Path) -> BashkitResult<Vec<DirEntry>> {
        let path = Self::vpath(path)?;
        let entries = self
            .workspace
            .list(&path, false)
            .await
            .map_err(|error| map_error(&path, error))?;
        let mut result = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(name) = entry.path.file_name() else {
                continue;
            };
            let metadata = self.metadata(&entry.path).await?;
            result.push(DirEntry {
                name: name.to_owned(),
                metadata,
            });
        }
        Ok(result)
    }

    async fn exists(&self, path: &Path) -> BashkitResult<bool> {
        let path = Self::vpath(path)?;
        Ok(self.workspace.stat(&path).await.is_ok())
    }

    async fn rename(&self, from: &Path, to: &Path) -> BashkitResult<()> {
        let from = Self::vpath(from)?;
        let to = Self::vpath(to)?;
        self.workspace
            .rename(&from, &to)
            .await
            .map_err(|error| map_error(&from, error))
    }

    async fn copy(&self, from: &Path, to: &Path) -> BashkitResult<()> {
        let from = Self::vpath(from)?;
        let to = Self::vpath(to)?;
        self.workspace
            .copy(&from, &to)
            .await
            .map_err(|error| map_error(&from, error))
    }

    async fn symlink(&self, target: &Path, link: &Path) -> BashkitResult<()> {
        let target = Self::vpath(target)?;
        let link = Self::vpath(link)?;
        self.workspace
            .symlink(&target, &link)
            .await
            .map_err(|error| map_error(&link, error))
    }

    async fn read_link(&self, path: &Path) -> BashkitResult<PathBuf> {
        let path = Self::vpath(path)?;
        Ok(PathBuf::from(
            self.workspace
                .read_link(&path)
                .await
                .map_err(|error| map_error(&path, error))?,
        ))
    }

    async fn chmod(&self, path: &Path, mode: u32) -> BashkitResult<()> {
        let path = Self::vpath(path)?;
        self.workspace
            .set_mode(&path, mode)
            .await
            .map_err(|error| map_error(&path, error))
    }

    async fn set_modified_time(&self, path: &Path, time: SystemTime) -> BashkitResult<()> {
        let path = Self::vpath(path)?;
        self.workspace
            .set_times(&path, None, Some(time))
            .await
            .map_err(|error| map_error(&path, error))
    }
}

fn map_error(path: &VfsPath, error: VfsError) -> bashkit::Error {
    let kind = match &error {
        VfsError::NotFound(_) => ErrorKind::NotFound,
        VfsError::PermissionDenied(_) | VfsError::ReadOnly(_) => ErrorKind::PermissionDenied,
        VfsError::ConditionNotMatch(_) | VfsError::MountHasChildren(_) => ErrorKind::AlreadyExists,
        VfsError::IsADirectory(_) => ErrorKind::IsADirectory,
        VfsError::NotADirectory(_) => ErrorKind::NotADirectory,
        VfsError::DirectoryNotEmpty(_) => ErrorKind::DirectoryNotEmpty,
        VfsError::InvalidPath(_) | VfsError::InvalidMount(_) => ErrorKind::InvalidInput,
        VfsError::QuotaExceeded => ErrorKind::StorageFull,
        VfsError::Unsupported { .. } | VfsError::LockTimeout(_) | VfsError::Backend(_) => {
            ErrorKind::Other
        }
    };
    std::io::Error::new(kind, format!("{path}: {error}")).into()
}
