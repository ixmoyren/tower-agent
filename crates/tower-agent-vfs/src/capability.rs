//! 面向插件/宿主的 scoped VFS 能力与流式文件句柄。
//!
//! - [`ScopedWorkspace`]：把 `Workspace` 限制在一个作用域根与读写模式下；
//! - [`WorkspaceReader`] / [`WorkspaceWriter`]：分块流式读写，底层仍走
//!   `Workspace`（包含性检查、只读、配额、审计、锁全部生效）；
//! - [`VfsLayout`] / [`TempRoot`]：工作区与 temp 的默认目录；temp 是 VFS 语义，
//!   清理由 `TempRoot` 通过普通 `list` + `remove` 完成，不依赖具体后端。

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use async_trait::async_trait;

use crate::{VfsEntry, VfsError, VfsMetadata, VfsPath, Workspace};

/// 单次流式读写的默认/最大块大小。
pub const DEFAULT_CHUNK_SIZE: usize = 64 * 1024;
/// 单次块的上限；更大的请求会被截断。
pub const MAX_CHUNK_SIZE: usize = 1024 * 1024;

/// VFS 的默认目录布局。
#[derive(Debug, Clone)]
pub struct VfsLayout {
    /// 工作区根（默认 `/`）。
    pub workspace: VfsPath,
    /// temp 根目录；插件/session 的临时文件放在其子目录下。
    pub temp: VfsPath,
}

impl VfsLayout {
    /// 默认布局：工作区 `/`，temp 在隐藏前缀下。
    #[must_use]
    pub fn new(workspace: VfsPath, temp: VfsPath) -> Self {
        Self { workspace, temp }
    }
}

impl Default for VfsLayout {
    fn default() -> Self {
        Self {
            workspace: VfsPath::root(),
            temp: VfsPath::parse("/.tower-agent/tmp").expect("static temp path"),
        }
    }
}

/// 一个按作用域限制的 VFS 视图。
#[derive(Debug, Clone)]
pub struct ScopedWorkspace {
    workspace: Workspace,
    root: VfsPath,
    read_only: bool,
    layout: VfsLayout,
    temp_quota: crate::WorkspaceQuota,
}

impl ScopedWorkspace {
    /// 以 `root` 为作用域构造；`read_only` 为真时拒绝所有写操作。
    #[must_use]
    pub fn new(workspace: Workspace, root: VfsPath, read_only: bool) -> Self {
        let layout = VfsLayout::default();
        Self {
            workspace,
            root,
            read_only,
            layout,
            temp_quota: crate::WorkspaceQuota::default(),
        }
    }

    /// 以默认布局（工作区 `/`，只读）构造。
    #[must_use]
    pub fn read_only(workspace: Workspace) -> Self {
        Self::new(workspace, VfsPath::root(), true)
    }

    /// 以默认布局（工作区 `/`，可写）构造。
    #[must_use]
    pub fn read_write(workspace: Workspace) -> Self {
        Self::new(workspace, VfsPath::root(), false)
    }

    /// 底层工作区（宿主内部使用；不要透传给动态插件）。
    #[must_use]
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// 作用域根。
    #[must_use]
    pub fn root(&self) -> &VfsPath {
        &self.root
    }

    /// 是否只读。
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// 返回一个切换读写模式的副本。
    #[must_use]
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// 目录布局。
    #[must_use]
    pub fn layout(&self) -> &VfsLayout {
        &self.layout
    }

    /// 把作用域切换到另一个子目录（同一底层工作区）。
    #[must_use]
    pub fn with_root(mut self, root: VfsPath) -> Self {
        self.root = root;
        self
    }

    /// 当前 scope 下的 temp 根目录。
    ///
    /// 若 `layout.temp` 已位于 scope root 内则直接使用；否则放到
    /// `<scope>/.tower-agent/tmp`，保证不同插件 scope 的 temp 互相隔离。
    #[must_use]
    pub fn temp_path(&self) -> VfsPath {
        if self.layout.temp.starts_with_mount(&self.root) {
            self.layout.temp.clone()
        } else {
            self.root
                .join(".tower-agent/tmp")
                .unwrap_or_else(|_| self.layout.temp.clone())
        }
    }

    /// 设置 temp 目录（默认 `/.tower-agent/tmp`）。
    #[must_use]
    pub fn with_temp(mut self, temp: VfsPath) -> Self {
        self.layout.temp = temp;
        self
    }

    /// 设置 temp 的独立配额（默认不限；不计入 workspace 配额）。
    #[must_use]
    pub fn with_temp_quota(mut self, quota: crate::WorkspaceQuota) -> Self {
        self.temp_quota = quota;
        self
    }

    fn resolve(&self, path: &str) -> Result<VfsPath, VfsError> {
        let absolute = if path.starts_with('/') {
            VfsPath::parse(path)?
        } else {
            self.root.join(path)?
        };
        // temp 是全局 scratch 命名空间，允许在任意 scope 下使用；workspace
        // 访问仍限制在 scope root 内。
        let temp = self.temp_path();
        if !absolute.starts_with_mount(&self.root) && !absolute.starts_with_mount(&temp) {
            return Err(VfsError::PermissionDenied(format!(
                "{path}: outside scope {}",
                self.root
            )));
        }
        Ok(absolute)
    }

    fn writable(&self, path: &VfsPath) -> Result<(), VfsError> {
        // temp 始终可写（由 temp 独立配额约束），即使工作区 scope 只读。
        if self.read_only && !path.starts_with_mount(&self.temp_path()) {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        Ok(())
    }

    /// 读取整个文件。
    pub async fn read(&self, path: &str) -> Result<Vec<u8>, VfsError> {
        let path = self.resolve(path)?;
        self.workspace.read(&path).await
    }

    /// 文件/目录元数据。
    pub async fn stat(&self, path: &str) -> Result<VfsMetadata, VfsError> {
        let path = self.resolve(path)?;
        self.workspace.stat(&path).await
    }

    /// 目录列表。
    pub async fn read_dir(&self, path: &str) -> Result<Vec<VfsEntry>, VfsError> {
        let path = self.resolve(path)?;
        self.workspace.list(&path, false).await
    }

    /// 打开流式读句柄。
    pub async fn open_read(&self, path: &str) -> Result<WorkspaceReader, VfsError> {
        let path = self.resolve(path)?;
        let metadata = self.workspace.stat(&path).await?;
        if metadata.kind == crate::VfsKind::Directory {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        Ok(WorkspaceReader {
            workspace: self.workspace.clone(),
            path,
            offset: 0,
            closed: false,
        })
    }

    /// 打开流式写句柄。
    pub async fn open_write(
        &self,
        path: &str,
        options: VfsOpenOptions,
    ) -> Result<WorkspaceWriter, VfsError> {
        let path = self.resolve(path)?;
        self.writable(&path)?;
        if options.truncate && options.append {
            return Err(VfsError::InvalidPath(format!(
                "{path}: truncate and append are mutually exclusive"
            )));
        }
        let existing = match self.workspace.stat(&path).await {
            Ok(metadata) => Some(metadata),
            Err(VfsError::NotFound(_)) => None,
            Err(error) => return Err(error),
        };
        if let Some(metadata) = &existing
            && metadata.kind == crate::VfsKind::Directory
        {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        if existing.is_none() && !options.create {
            return Err(VfsError::NotFound(path.to_string()));
        }
        if existing.is_none() || options.truncate {
            self.workspace.write(&path, b"").await?;
        }
        let position = if options.append {
            match self.workspace.stat(&path).await {
                Ok(metadata) => metadata.len,
                Err(VfsError::NotFound(_)) => 0,
                Err(error) => return Err(error),
            }
        } else {
            0
        };
        Ok(WorkspaceWriter {
            workspace: self.workspace.clone(),
            path,
            position,
            closed: false,
        })
    }

    /// 创建目录。
    pub async fn create_dir(&self, path: &str) -> Result<(), VfsError> {
        let path = self.resolve(path)?;
        self.writable(&path)?;
        self.workspace.create_dir(&path).await
    }

    /// 删除文件/目录。
    pub async fn remove(&self, path: &str, recursive: bool) -> Result<(), VfsError> {
        let path = self.resolve(path)?;
        self.writable(&path)?;
        self.workspace.remove(&path, recursive).await
    }

    /// 重命名。
    pub async fn rename(&self, from: &str, to: &str) -> Result<(), VfsError> {
        let from = self.resolve(from)?;
        let to = self.resolve(to)?;
        self.writable(&from)?;
        self.writable(&to)?;
        self.workspace.rename(&from, &to).await
    }

    /// 清理 `layout.temp` 下超过 `max_age` 的陈旧目录（启动时 GC 用）。
    ///
    /// 只删除目录，不删除普通文件；`last_modified` 不可用时跳过，避免误删。
    pub async fn gc_temp(&self, max_age: std::time::Duration) -> Result<usize, VfsError> {
        let now = std::time::SystemTime::now();
        let entries = match self.workspace.list(&self.layout.temp, false).await {
            Ok(entries) => entries,
            Err(VfsError::NotFound(_)) => return Ok(0),
            Err(error) => return Err(error),
        };
        let mut removed = 0;
        for entry in entries {
            if entry.kind != crate::VfsKind::Directory {
                continue;
            }
            let metadata = match self.workspace.stat(&entry.path).await {
                Ok(metadata) => metadata,
                Err(VfsError::NotFound(_)) => continue,
                Err(error) => return Err(error),
            };
            let Some(modified) = metadata.last_modified else {
                continue;
            };
            let Ok(age) = now.duration_since(modified) else {
                continue;
            };
            if age >= max_age {
                self.workspace.remove(&entry.path, true).await?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// 为 `owner` 创建一个独占 temp 子目录。
    pub async fn temp_root(&self, owner: &str) -> Result<TempRoot, VfsError> {
        let temp = self.temp_path();
        self.workspace
            .configure_temp_quota(temp.clone(), self.temp_quota);
        let layout = VfsLayout {
            workspace: self.root.clone(),
            temp,
        };
        TempRoot::create(&self.workspace, &layout, owner).await
    }
}

/// 打开写句柄的选项。
#[derive(Debug, Clone, Copy, Default)]
pub struct VfsOpenOptions {
    /// 不存在时创建。
    pub create: bool,
    /// 打开时截断。
    pub truncate: bool,
    /// 追加模式（位置从 EOF 开始）。
    pub append: bool,
}

impl VfsOpenOptions {
    /// 创建/截断。
    #[must_use]
    pub fn create_truncate() -> Self {
        Self {
            create: true,
            truncate: true,
            append: false,
        }
    }

    /// 追加（不存在时创建）。
    #[must_use]
    pub fn append() -> Self {
        Self {
            create: true,
            truncate: false,
            append: true,
        }
    }
}

/// 流式读句柄。
pub struct WorkspaceReader {
    workspace: Workspace,
    path: VfsPath,
    offset: u64,
    closed: bool,
}

impl std::fmt::Debug for WorkspaceReader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkspaceReader")
            .field("path", &self.path)
            .field("offset", &self.offset)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl VfsReader for WorkspaceReader {
    async fn read_chunk(&mut self, max: usize) -> Result<Option<Vec<u8>>, VfsError> {
        if self.closed {
            return Ok(None);
        }
        let max = max.clamp(1, MAX_CHUNK_SIZE) as u64;
        let end = self.offset.saturating_add(max);
        let data = self
            .workspace
            .read_range(&self.path, self.offset, end)
            .await?;
        if data.is_empty() {
            self.closed = true;
            return Ok(None);
        }
        self.offset = self.offset.saturating_add(data.len() as u64);
        Ok(Some(data))
    }

    async fn seek(&mut self, offset: u64) -> Result<(), VfsError> {
        if self.closed {
            return Err(VfsError::InvalidPath("reader is closed".to_owned()));
        }
        self.offset = offset;
        Ok(())
    }

    async fn close(&mut self) -> Result<(), VfsError> {
        self.closed = true;
        Ok(())
    }
}

/// 流式写句柄。
pub struct WorkspaceWriter {
    workspace: Workspace,
    path: VfsPath,
    position: u64,
    closed: bool,
}

impl std::fmt::Debug for WorkspaceWriter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkspaceWriter")
            .field("path", &self.path)
            .field("position", &self.position)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl VfsWriter for WorkspaceWriter {
    async fn write_chunk(&mut self, data: Vec<u8>) -> Result<(), VfsError> {
        if self.closed {
            return Err(VfsError::InvalidPath("writer is closed".to_owned()));
        }
        if data.is_empty() {
            return Ok(());
        }
        self.workspace
            .write_at(&self.path, self.position, &data)
            .await?;
        self.position = self.position.saturating_add(data.len() as u64);
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), VfsError> {
        if self.closed {
            return Err(VfsError::InvalidPath("writer is closed".to_owned()));
        }
        Ok(())
    }

    async fn close(&mut self) -> Result<(), VfsError> {
        self.closed = true;
        Ok(())
    }
}

/// 流式读接口。
#[async_trait]
pub trait VfsReader: Send {
    /// 读下一块；`None` 表示 EOF。
    async fn read_chunk(&mut self, max: usize) -> Result<Option<Vec<u8>>, VfsError>;
    /// 修改读位置。
    async fn seek(&mut self, offset: u64) -> Result<(), VfsError>;
    /// 关闭句柄。
    async fn close(&mut self) -> Result<(), VfsError>;
}

/// 流式写接口。
#[async_trait]
pub trait VfsWriter: Send {
    /// 写一块。
    async fn write_chunk(&mut self, data: Vec<u8>) -> Result<(), VfsError>;
    /// 刷盘（当前实现无缓冲）。
    async fn flush(&mut self) -> Result<(), VfsError>;
    /// 关闭句柄。
    async fn close(&mut self) -> Result<(), VfsError>;
}

/// 一个 owner 独占的 temp 目录。
///
/// 清理走 VFS 的 `remove(recursive)`，所以对 S3/OpenDAL/本地/内存一视同仁；
/// 不假设宿主文件系统或 `TempDir` 后端。
pub struct TempRoot {
    workspace: Workspace,
    path: VfsPath,
    cleaned: Arc<AtomicBool>,
}

impl std::fmt::Debug for TempRoot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TempRoot")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl TempRoot {
    /// 在 `layout.temp` 下为 `owner` 创建唯一子目录。
    pub async fn create(
        workspace: &Workspace,
        layout: &VfsLayout,
        owner: &str,
    ) -> Result<Self, VfsError> {
        create_dir_all(workspace, &layout.temp).await?;
        let owner: String = owner
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch } else { '_' })
            .collect();
        let owner = if owner.is_empty() { "default" } else { &owner };
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let unique = format!(
            "{}-{}-{}",
            owner,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let path = layout.temp.join(&unique)?;
        workspace.create_dir(&path).await?;
        Ok(Self {
            workspace: workspace.clone(),
            path,
            cleaned: Arc::new(AtomicBool::new(false)),
        })
    }

    /// temp 目录路径。
    #[must_use]
    pub fn path(&self) -> &VfsPath {
        &self.path
    }

    /// 显式清理；host 应在插件卸载 / session 结束时 await。
    pub async fn cleanup(self) -> Result<(), VfsError> {
        self.cleaned.store(true, Ordering::Release);
        match self.workspace.remove(&self.path, true).await {
            Ok(()) | Err(VfsError::NotFound(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        if self.cleaned.swap(true, Ordering::AcqRel) {
            return;
        }
        let workspace = self.workspace.clone();
        let path = self.path.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = workspace.remove(&path, true).await;
            });
        } else {
            tracing::warn!(path = %self.path, "TempRoot dropped without runtime; cleanup skipped");
        }
    }
}

async fn create_dir_all(workspace: &Workspace, path: &VfsPath) -> Result<(), VfsError> {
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
        match workspace.stat(&directory).await {
            Ok(metadata) if metadata.kind == crate::VfsKind::Directory => {}
            Ok(_) => return Err(VfsError::NotADirectory(directory.to_string())),
            Err(VfsError::NotFound(_)) => workspace.create_dir(&directory).await?,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
