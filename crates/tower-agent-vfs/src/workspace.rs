//! 工作区：挂载、路径解析与 OpenDAL 操作。

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{Mount, MountMode, MountTable, Resolved, VfsError, VfsPath};
use opendal::{
    EntryMode, ErrorKind, Operator,
    services::{Fs, Memory},
};

/// 工作区稳定标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspaceId(Arc<str>);

impl WorkspaceId {
    /// 从字符串构造。
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(Arc::from(id.into()))
    }

    /// 从宿主目录构造一个本地工作区 id。
    #[must_use]
    pub fn from_path(path: &Path) -> Self {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        Self(Arc::from(format!("local:{}", path.display())))
    }

    /// 字符串形式。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 工作区配额（当前只强制单文件大小与写入总量，文件数由后端保证）。
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkspaceQuota {
    /// 单次写入最大字节数。
    pub max_write_bytes: Option<u64>,
    /// 工作区累计写入字节数上限（近似）。
    pub max_total_bytes: Option<u64>,
}

/// 写选项。
#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    /// 自动创建父目录。
    pub create_parent: bool,
    /// 覆盖已有文件（当前 OpenDAL 默认为覆盖）。
    pub overwrite: bool,
    /// 请求原子写（Fs 后端由 `atomic_write_dir` 保证，其他后端为单对象原子）。
    pub atomic: bool,
}

/// 文件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsKind {
    /// 普通文件。
    File,
    /// 目录。
    Directory,
}

/// 文件元数据。
#[derive(Debug, Clone)]
pub struct VfsMetadata {
    /// 虚拟路径。
    pub path: VfsPath,
    /// 文件类型。
    pub kind: VfsKind,
    /// 字节数（目录为 0）。
    pub len: u64,
    /// ETag（后端支持时）。
    pub etag: Option<String>,
    /// 最后修改时间。
    pub last_modified: Option<String>,
    /// Content-Type（后端支持时）。
    pub content_type: Option<String>,
}

/// 目录项。
#[derive(Debug, Clone)]
pub struct VfsEntry {
    /// 虚拟路径。
    pub path: VfsPath,
    /// 文件类型。
    pub kind: VfsKind,
    /// 字节数。
    pub len: u64,
}

/// 工作区能力（由挂载模式与后端能力共同决定）。
#[derive(Debug, Clone, Copy)]
pub struct WorkspaceCapabilities {
    /// 可读。
    pub read: bool,
    /// 可写。
    pub write: bool,
    /// 可列出目录。
    pub list: bool,
    /// 可重命名。
    pub rename: bool,
    /// 可复制。
    pub copy: bool,
    /// 可创建目录。
    pub create_dir: bool,
    /// 可追加。
    pub append: bool,
    /// 读支持 if-match。
    pub read_if_match: bool,
    /// 写支持 if-match。
    pub write_if_match: bool,
}

struct Inner {
    id: WorkspaceId,
    mounts: RwLock<MountTable>,
    quota: WorkspaceQuota,
    written_bytes: AtomicU64,
    host_root: Option<PathBuf>,
}

/// 一个工作区。
///
/// `Workspace` 是 cheap clone（内部 `Arc`），可跨任务共享。
#[derive(Clone)]
pub struct Workspace {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Workspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workspace")
            .field("id", &self.inner.id)
            .finish_non_exhaustive()
    }
}

/// 工作区构建器。
pub struct WorkspaceBuilder {
    id: WorkspaceId,
    mounts: MountTable,
    quota: WorkspaceQuota,
    host_root: Option<PathBuf>,
}

impl WorkspaceBuilder {
    /// 新建构建器。
    #[must_use]
    pub fn new(id: WorkspaceId) -> Self {
        Self {
            id,
            mounts: MountTable::new(),
            quota: WorkspaceQuota::default(),
            host_root: None,
        }
    }

    /// 在 `/` 以外挂载一个 Operator。
    pub fn mount(
        mut self,
        path: VfsPath,
        operator: Operator,
        mode: MountMode,
    ) -> Result<Self, VfsError> {
        self.mounts.insert(Mount::new(path, operator, mode))?;
        Ok(self)
    }

    /// 挂载带 prefix 的 Operator。
    pub fn mount_with_prefix(
        mut self,
        path: VfsPath,
        operator: Operator,
        prefix: impl Into<String>,
        mode: MountMode,
    ) -> Result<Self, VfsError> {
        self.mounts
            .insert(Mount::new(path, operator, mode).with_prefix(prefix))?;
        Ok(self)
    }

    /// 设置配额。
    #[must_use]
    pub fn quota(mut self, quota: WorkspaceQuota) -> Self {
        self.quota = quota;
        self
    }

    /// 标记这是某个宿主目录的本地工作区（仅供物化 fast path）。
    #[must_use]
    pub fn host_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.host_root = Some(root.into());
        self
    }

    /// 完成构建。
    pub fn build(self) -> Result<Workspace, VfsError> {
        self.mounts.validate()?;
        Ok(Workspace {
            inner: Arc::new(Inner {
                id: self.id,
                mounts: RwLock::new(self.mounts),
                quota: self.quota,
                written_bytes: AtomicU64::new(0),
                host_root: self.host_root,
            }),
        })
    }
}

impl Workspace {
    /// CLI 默认实现：OpenDAL `services::Fs`，root 为给定目录。
    pub fn local(root: impl AsRef<Path>) -> Result<Self, VfsError> {
        let root = root.as_ref();
        let root = if root.is_absolute() {
            root.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|error| VfsError::Backend(error.to_string()))?
                .join(root)
        };
        std::fs::create_dir_all(&root).map_err(|error| VfsError::Backend(error.to_string()))?;
        let root = root.canonicalize().unwrap_or(root);

        let root_string = root.to_string_lossy().into_owned();
        let builder = opendal::services::Fs::default().root(&root_string);
        let operator =
            Operator::new(builder).map_err(|error| VfsError::Backend(error.to_string()))?;

        WorkspaceBuilder::new(WorkspaceId::from_path(&root))
            .mount(VfsPath::root(), operator, MountMode::ReadWrite)?
            .host_root(&root)
            .build()
    }

    /// 内存工作区，适合测试或 axum 临时任务。
    pub fn memory() -> Result<Self, VfsError> {
        let operator = Operator::new(Memory::default())
            .map_err(|error| VfsError::Backend(error.to_string()))?;
        WorkspaceBuilder::new(WorkspaceId::new("memory"))
            .mount(VfsPath::root(), operator, MountMode::ReadWrite)?
            .build()
    }

    /// 工作区 id。
    #[must_use]
    pub fn id(&self) -> &WorkspaceId {
        &self.inner.id
    }

    /// 本地宿主根（仅 `Workspace::local` 有）。
    #[must_use]
    pub fn host_root(&self) -> Option<&Path> {
        self.inner.host_root.as_deref()
    }

    /// 把根挂载下的虚拟路径映射到宿主路径；非本地根挂载返回 `None`。
    ///
    /// 只用于本地 Fs 的 `ignore` 遍历 / 物化 fast path，不向工具暴露。
    #[must_use]
    pub fn host_path(&self, path: &VfsPath) -> Option<PathBuf> {
        let root = self.host_root()?;
        let resolved = self.resolve_path(path).ok()?;
        if !resolved.mount.is_root() {
            return None;
        }
        Some(root.join(resolved.key))
    }

    /// 解析一个用户输入的路径；相对路径从 `/` 开始。
    pub fn resolve(&self, input: &str) -> Result<VfsPath, VfsError> {
        VfsPath::parse(input)
    }

    /// 添加挂载（运行时授权新目录时使用）。
    pub fn mount(&self, mount: Mount) -> Result<(), VfsError> {
        self.inner
            .mounts
            .write()
            .map_err(|_| VfsError::Backend("mount table poisoned".to_owned()))?
            .insert(mount)
    }

    /// 把一个宿主目录挂到虚拟路径。
    ///
    /// CLI 的 `--mount` 与 axum 的“授权目录”都走这里；宿主目录必须已存在。
    pub fn mount_host(
        &self,
        host_path: impl AsRef<Path>,
        virtual_path: VfsPath,
        mode: MountMode,
    ) -> Result<(), VfsError> {
        let host = host_path.as_ref();
        let host = host
            .canonicalize()
            .map_err(|error| VfsError::InvalidMount(format!("{}: {error}", host.display())))?;
        if !host.is_dir() {
            return Err(VfsError::InvalidMount(format!(
                "{} is not a directory",
                host.display()
            )));
        }
        let root = host.to_string_lossy().into_owned();
        let operator = Operator::new(Fs::default().root(&root))
            .map_err(|error| VfsError::Backend(error.to_string()))?;
        self.mount(Mount::new(virtual_path, operator, mode))
    }

    /// 能力查询（挂载模式 + OpenDAL effective capability）。
    pub fn capabilities_at(&self, path: &VfsPath) -> Result<WorkspaceCapabilities, VfsError> {
        let resolved = self.resolve_path(path)?;
        let capability = resolved.operator.info().capability();
        let writable = resolved.mode.writable();
        Ok(WorkspaceCapabilities {
            read: capability.read,
            write: capability.write && writable,
            list: capability.list,
            rename: capability.rename && writable,
            copy: capability.copy && writable,
            create_dir: capability.create_dir && writable,
            append: capability.write_can_append && writable,
            read_if_match: capability.read_with_if_match,
            write_if_match: capability.write_with_if_match && writable,
        })
    }

    /// 读取整个文件。
    pub async fn read(&self, path: &VfsPath) -> Result<Vec<u8>, VfsError> {
        let resolved = self.resolve_path(path)?;
        let buffer = resolved
            .operator
            .read(&resolved.key)
            .await
            .map_err(|error| map_error(path, error))?;
        Ok(buffer.to_vec())
    }

    /// 写整个文件。
    pub async fn write(&self, path: &VfsPath, data: &[u8]) -> Result<(), VfsError> {
        self.write_with(path, data, WriteOptions::default()).await
    }

    /// 带选项写整个文件。
    pub async fn write_with(
        &self,
        path: &VfsPath,
        data: &[u8],
        options: WriteOptions,
    ) -> Result<(), VfsError> {
        let resolved = self.resolve_path(path)?;
        if !resolved.mode.writable() {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        if let Some(max) = self.inner.quota.max_write_bytes
            && data.len() as u64 > max
        {
            return Err(VfsError::QuotaExceeded);
        }
        if let Some(max) = self.inner.quota.max_total_bytes
            && self.inner.written_bytes.load(Ordering::Relaxed) + data.len() as u64 > max
        {
            return Err(VfsError::QuotaExceeded);
        }
        if options.create_parent {
            self.ensure_parent(&resolved).await?;
        }
        let buffer = opendal::Buffer::from(data.to_vec());
        resolved
            .operator
            .write(&resolved.key, buffer)
            .await
            .map_err(|error| map_error(path, error))?;
        self.inner
            .written_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    /// 读取元数据。
    pub async fn stat(&self, path: &VfsPath) -> Result<VfsMetadata, VfsError> {
        let resolved = self.resolve_path(path)?;
        let metadata = resolved
            .operator
            .stat(&resolved.key)
            .await
            .map_err(|error| map_error(path, error))?;
        Ok(metadata_to_vfs(path, &metadata))
    }

    /// 列出目录。
    pub async fn list(&self, path: &VfsPath, recursive: bool) -> Result<Vec<VfsEntry>, VfsError> {
        let resolved = self.resolve_path(path)?;
        let mut entries = resolved
            .operator
            .list_with(&resolved.key)
            .recursive(recursive)
            .await
            .map_err(|error| map_error(path, error))?;

        let mut result = Vec::with_capacity(entries.len());
        for entry in entries.drain(..) {
            let key = entry.path().trim_matches('/');
            if key == resolved.key.trim_matches('/') {
                // 有些后端（Fs）会把被列出的目录本身也返回。
                continue;
            }
            let relative = if resolved.key.is_empty() {
                key
            } else {
                key.strip_prefix(resolved.key.trim_matches('/'))
                    .unwrap_or(key)
                    .trim_start_matches('/')
            };
            let vpath = path.join(relative)?;
            let metadata = entry.metadata();
            result.push(VfsEntry {
                path: vpath,
                kind: kind_from_mode(metadata.mode()),
                len: metadata.content_length(),
            });
        }
        result.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(result)
    }

    /// 创建目录。
    pub async fn create_dir(&self, path: &VfsPath) -> Result<(), VfsError> {
        let resolved = self.resolve_path(path)?;
        if !resolved.mode.writable() {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        match resolved
            .operator
            .create_dir(&format!("{}/", resolved.key.trim_end_matches('/')))
            .await
        {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::Unsupported => Ok(()),
            Err(error) => Err(map_error(path, error)),
        }
    }

    /// 删除文件或目录。
    pub async fn remove(&self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        let resolved = self.resolve_path(path)?;
        if !resolved.mode.writable() {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        if recursive {
            resolved
                .operator
                .delete_with(&resolved.key)
                .recursive(true)
                .await
                .map_err(|error| map_error(path, error))
        } else {
            resolved
                .operator
                .delete(&resolved.key)
                .await
                .map_err(|error| map_error(path, error))
        }
    }

    /// 重命名/移动。
    pub async fn rename(&self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        let from_resolved = self.resolve_path(from)?;
        let to_resolved = self.resolve_path(to)?;
        if !from_resolved.mode.writable() || !to_resolved.mode.writable() {
            return Err(VfsError::ReadOnly(format!("{from} -> {to}")));
        }
        if from_resolved.mount != to_resolved.mount {
            return Err(VfsError::Unsupported {
                operation: "rename".to_owned(),
                message: "cross-mount rename is not supported".to_owned(),
            });
        }
        from_resolved
            .operator
            .rename(&from_resolved.key, &to_resolved.key)
            .await
            .map_err(|error| map_error(from, error))
    }

    /// 复制。
    pub async fn copy(&self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        let from_resolved = self.resolve_path(from)?;
        let to_resolved = self.resolve_path(to)?;
        if !to_resolved.mode.writable() {
            return Err(VfsError::ReadOnly(to.to_string()));
        }
        if from_resolved.mount != to_resolved.mount {
            let data = self.read(from).await?;
            return self.write(to, &data).await;
        }
        from_resolved
            .operator
            .copy(&from_resolved.key, &to_resolved.key)
            .await
            .map(|_| ())
            .map_err(|error| map_error(from, error))
    }

    fn resolve_path(&self, path: &VfsPath) -> Result<Resolved, VfsError> {
        self.inner
            .mounts
            .read()
            .map_err(|_| VfsError::Backend("mount table poisoned".to_owned()))?
            .resolve(path)
    }

    async fn ensure_parent(&self, resolved: &Resolved) -> Result<(), VfsError> {
        let Some(parent) = parent_key(&resolved.key) else {
            return Ok(());
        };
        let mut dirs = Vec::new();
        let mut current = parent;
        loop {
            dirs.push(current.clone());
            match parent_key(&current) {
                Some(next) if !next.is_empty() => current = next,
                _ => break,
            }
        }
        for dir in dirs.into_iter().rev() {
            match resolved.operator.create_dir(&format!("{dir}/")).await {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::Unsupported => {}
                Err(error) => {
                    return Err(map_error(
                        &VfsPath::from_key(&dir).unwrap_or_else(|_| VfsPath::root()),
                        error,
                    ));
                }
            }
        }
        Ok(())
    }
}

fn parent_key(key: &str) -> Option<String> {
    let key = key.trim_matches('/');
    if key.is_empty() {
        return None;
    }
    key.rsplit_once('/').map(|(parent, _)| parent.to_owned())
}

fn kind_from_mode(mode: EntryMode) -> VfsKind {
    match mode {
        EntryMode::DIR => VfsKind::Directory,
        _ => VfsKind::File,
    }
}

fn metadata_to_vfs(path: &VfsPath, metadata: &opendal::Metadata) -> VfsMetadata {
    VfsMetadata {
        path: path.clone(),
        kind: kind_from_mode(metadata.mode()),
        len: metadata.content_length(),
        etag: metadata.etag().map(str::to_owned),
        last_modified: metadata.last_modified().map(|time| time.to_string()),
        content_type: metadata.content_type().map(str::to_owned),
    }
}

fn map_error(path: &VfsPath, error: opendal::Error) -> VfsError {
    match error.kind() {
        ErrorKind::NotFound => VfsError::NotFound(path.to_string()),
        ErrorKind::PermissionDenied => VfsError::PermissionDenied(path.to_string()),
        ErrorKind::Unsupported => VfsError::Unsupported {
            operation: "storage operation".to_owned(),
            message: format!("{path}: {error}"),
        },
        _ => VfsError::Backend(format!("{path}: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_workspace_round_trips_files() {
        let workspace = Workspace::memory().unwrap();
        let path = workspace.resolve("src/main.rs").unwrap();
        workspace
            .write_with(
                &path,
                b"fn main() {}\n",
                WriteOptions {
                    create_parent: true,
                    overwrite: true,
                    atomic: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(workspace.read(&path).await.unwrap(), b"fn main() {}\n");
        let stat = workspace.stat(&path).await.unwrap();
        assert_eq!(stat.kind, VfsKind::File);
        let entries = workspace.list(&VfsPath::root(), true).await.unwrap();
        assert!(entries.iter().any(|entry| entry.path == path));
    }

    #[tokio::test]
    async fn local_workspace_uses_fs_backend() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello").unwrap();
        let workspace = Workspace::local(dir.path()).unwrap();
        let path = workspace.resolve("note.txt").unwrap();
        assert_eq!(workspace.read(&path).await.unwrap(), b"hello");
        assert!(workspace.host_root().is_some());
    }

    #[tokio::test]
    async fn readonly_mount_rejects_writes() {
        let operator = Operator::new(Memory::default()).unwrap();
        let workspace = WorkspaceBuilder::new(WorkspaceId::new("ro"))
            .mount(VfsPath::root(), operator, MountMode::ReadOnly)
            .unwrap()
            .build()
            .unwrap();
        let path = workspace.resolve("x").unwrap();
        assert!(matches!(
            workspace.write(&path, b"x").await,
            Err(VfsError::ReadOnly(_))
        ));
    }
}
