//! `Workspace` → local `VfsStorage` 适配器。

use std::time::SystemTime;

use async_trait::async_trait;

use super::error::{VfsError as WasiError, VfsResult};
use super::storage::{DirEntry, Metadata, VfsStorage};
use tower_agent_vfs::{VfsError, VfsKind, VfsPath, Workspace};

/// 用 [`Workspace`] 作为 WASI 文件系统的存储后端。
#[derive(Debug, Clone)]
pub struct WorkspaceStorage {
    workspace: Workspace,
}

impl WorkspaceStorage {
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

    fn path(path: &str) -> VfsResult<VfsPath> {
        if !path.starts_with('/') {
            return Err(WasiError::InvalidPath(path.to_owned()));
        }
        VfsPath::parse(path).map_err(map_error)
    }

    async fn metadata(&self, path: &VfsPath) -> VfsResult<Metadata> {
        let metadata = self.workspace.stat(path).await.map_err(map_error)?;
        let modified = metadata.last_modified.unwrap_or_else(SystemTime::now);
        Ok(Metadata {
            is_dir: metadata.kind == VfsKind::Directory,
            size: metadata.len,
            created: modified,
            modified,
            accessed: modified,
        })
    }

    async fn ensure_parent(&self, path: &VfsPath) -> VfsResult<()> {
        let Some(parent) = path.parent() else {
            return Ok(());
        };
        if parent.is_root() {
            return Ok(());
        }
        match self.workspace.stat(&parent).await {
            Ok(metadata) if metadata.kind == VfsKind::Directory => Ok(()),
            Ok(_) => Err(WasiError::NotDirectory(parent.to_string())),
            Err(VfsError::NotFound(_)) => Err(WasiError::NotFound(parent.to_string())),
            Err(error) => Err(map_error(error)),
        }
    }
}

#[async_trait]
impl VfsStorage for WorkspaceStorage {
    async fn read(&self, path: &str) -> VfsResult<Vec<u8>> {
        let path = Self::path(path)?;
        self.workspace.read(&path).await.map_err(map_error)
    }

    async fn read_at(&self, path: &str, offset: u64, len: u64) -> VfsResult<Vec<u8>> {
        let path = Self::path(path)?;
        self.workspace
            .read_range(&path, offset, offset.saturating_add(len))
            .await
            .map_err(map_error)
    }

    async fn write(&self, path: &str, data: &[u8]) -> VfsResult<()> {
        let path = Self::path(path)?;
        self.ensure_parent(&path).await?;
        self.workspace.write(&path, data).await.map_err(map_error)
    }

    async fn write_at(&self, path: &str, offset: u64, data: &[u8]) -> VfsResult<()> {
        let path = Self::path(path)?;
        self.ensure_parent(&path).await?;
        self.workspace
            .write_at(&path, offset, data)
            .await
            .map_err(map_error)
    }

    async fn set_size(&self, path: &str, size: u64) -> VfsResult<()> {
        let path = Self::path(path)?;
        self.workspace.set_len(&path, size).await.map_err(map_error)
    }

    async fn delete(&self, path: &str) -> VfsResult<()> {
        let path = Self::path(path)?;
        match self.workspace.stat(&path).await {
            Ok(metadata) if metadata.kind == VfsKind::Directory => {
                Err(WasiError::NotFile(path.to_string()))
            }
            Ok(_) => self.workspace.remove(&path, false).await.map_err(map_error),
            Err(VfsError::NotFound(_)) => Err(WasiError::NotFound(path.to_string())),
            Err(error) => Err(map_error(error)),
        }
    }

    async fn exists(&self, path: &str) -> VfsResult<bool> {
        let path = Self::path(path)?;
        match self.workspace.stat(&path).await {
            Ok(_) => Ok(true),
            Err(VfsError::NotFound(_)) => Ok(false),
            Err(error) => Err(map_error(error)),
        }
    }

    async fn list(&self, path: &str) -> VfsResult<Vec<DirEntry>> {
        let path = Self::path(path)?;
        let entries = self.workspace.list(&path, false).await.map_err(map_error)?;
        let mut result = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(name) = entry.path.file_name() else {
                continue;
            };
            result.push(DirEntry {
                name: name.to_owned(),
                metadata: self.metadata(&entry.path).await?,
            });
        }
        Ok(result)
    }

    async fn stat(&self, path: &str) -> VfsResult<Metadata> {
        let path = Self::path(path)?;
        self.metadata(&path).await
    }

    async fn mkdir(&self, path: &str) -> VfsResult<()> {
        let path = Self::path(path)?;
        self.ensure_parent(&path).await?;
        self.workspace.create_dir(&path).await.map_err(map_error)
    }

    async fn rmdir(&self, path: &str) -> VfsResult<()> {
        let path = Self::path(path)?;
        match self.workspace.stat(&path).await {
            Ok(metadata) if metadata.kind == VfsKind::Directory => {
                self.workspace.remove(&path, false).await.map_err(map_error)
            }
            Ok(_) => Err(WasiError::NotDirectory(path.to_string())),
            Err(VfsError::NotFound(_)) => Err(WasiError::NotFound(path.to_string())),
            Err(error) => Err(map_error(error)),
        }
    }

    async fn rename(&self, from: &str, to: &str) -> VfsResult<()> {
        let from = Self::path(from)?;
        let to = Self::path(to)?;
        self.workspace.rename(&from, &to).await.map_err(map_error)
    }

    async fn symlink(&self, target: &str, link: &str) -> VfsResult<()> {
        let target = Self::path(target)?;
        let link = Self::path(link)?;
        self.workspace
            .symlink(&target, &link)
            .await
            .map_err(map_error)
    }

    async fn read_link(&self, path: &str) -> VfsResult<String> {
        let path = Self::path(path)?;
        self.workspace.read_link(&path).await.map_err(map_error)
    }

    async fn set_times(
        &self,
        path: &str,
        accessed: Option<SystemTime>,
        modified: Option<SystemTime>,
    ) -> VfsResult<()> {
        let path = Self::path(path)?;
        self.workspace
            .set_times(&path, accessed, modified)
            .await
            .map_err(map_error)
    }

    fn mkdir_sync(&self, _path: &str) -> VfsResult<()> {
        Err(WasiError::Unsupported("mkdir_sync".to_owned()))
    }
}

fn map_error(error: VfsError) -> WasiError {
    match error {
        VfsError::NotFound(path) => WasiError::NotFound(path),
        VfsError::PermissionDenied(path) => WasiError::PermissionDenied(path),
        VfsError::ReadOnly(path) => WasiError::AccessDenied(path),
        VfsError::ConditionNotMatch(path) | VfsError::MountHasChildren(path) => {
            WasiError::AlreadyExists(path)
        }
        VfsError::IsADirectory(path) => WasiError::NotFile(path),
        VfsError::NotADirectory(path) => WasiError::NotDirectory(path),
        VfsError::DirectoryNotEmpty(path) => WasiError::DirectoryNotEmpty(path),
        VfsError::InvalidPath(path) => WasiError::InvalidPath(path),
        VfsError::Unsupported { message, .. } => WasiError::Unsupported(message),
        VfsError::QuotaExceeded => WasiError::QuotaExceeded("workspace quota".to_owned()),
        VfsError::LockTimeout(path) => WasiError::Busy(path),
        VfsError::InvalidMount(message) => WasiError::Storage(message),
        VfsError::Backend(message) => WasiError::Storage(message),
    }
}

/// 按工作区挂载表生成 preopen 列表。
pub fn vfs_ctx(
    workspace: &Workspace,
) -> Result<super::wasi_impl::VfsCtx<WorkspaceStorage>, WasiError> {
    use super::bindings::{DirPerms, FilePerms};
    let storage = WorkspaceStorage::new(workspace.clone());
    let mut ctx = super::wasi_impl::VfsCtx::new(storage);
    let mounts = workspace.mounts().map_err(map_error)?;
    for mount in mounts {
        if mount.is_root() {
            continue;
        }
        let writable = workspace
            .capabilities_at(&mount)
            .map_err(map_error)?
            .write;
        let (dir_perms, file_perms) = if writable {
            (DirPerms::all(), FilePerms::all())
        } else {
            (DirPerms::READ, FilePerms::READ)
        };
        ctx.preopen(mount.as_str().to_owned(), dir_perms, file_perms);
    }
    Ok(ctx)
}
