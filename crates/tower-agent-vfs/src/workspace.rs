//! 工作区：挂载、路径解析与文件操作。

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{
    Backend, Mount, MountMode, MountTable, Resolved, StdFsBackend, VfsError, VfsPath,
};
use crate::backend::WriteOptions;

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

/// Fs 后端原子写使用的临时目录名；对工作区命名空间隐藏。
const ATOMIC_WRITE_DIR: &str = ".tower-agent-atomic";

/// 工作区配额。
///
/// 语义是「当前占用」而不是「历史累计」：覆盖成更短内容、删除文件都会回收。
/// 预留（reservation）是原子的，并发写不会共同越过上限；但进程重启后不持久化。
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkspaceQuota {
    /// 单次写入最大字节数。
    pub max_write_bytes: Option<u64>,
    /// 工作区当前占用字节数上限。
    pub max_total_bytes: Option<u64>,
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
    pub last_modified: Option<std::time::SystemTime>,
    /// Content-Type（后端支持时）。
    pub content_type: Option<String>,
    /// POSIX 权限位（仅本地 `Fs` 挂载且宿主可 stat 时提供）。
    ///
    /// 对象存储没有权限位，此时为 `None`，挂载层回退到 0o644/0o755。
    pub mode: Option<u32>,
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

/// [`Workspace::modify`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModifyOutcome {
    /// 是否真的写回了内容（`false` 表示闭包放弃或内容未变）。
    pub changed: bool,
    /// 实际尝试次数（CAS 冲突会重试）。
    pub attempts: u32,
}

/// 一次修改操作的审计事件。
///
/// 只记录「尝试」：被拒绝的调用同样会产生事件，方便定位越权/越界尝试；
/// 具体错误由调用方通过返回值处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VfsAuditEvent {
    /// 操作名（`write` / `create_dir` / `remove` / `rename` / `copy` / `mount` / `unmount`）。
    pub operation: &'static str,
    /// 被操作的虚拟路径（`rename`/`copy` 的源路径）。
    pub path: VfsPath,
    /// `rename`/`copy` 的目标路径。
    pub target: Option<VfsPath>,
    /// 触发者（插件名等）；内置工具/宿主为 `None`。
    pub actor: Option<String>,
}

/// 审计回调；由宿主注入（日志、指标、持久化都行）。
pub type AuditSink = Arc<dyn Fn(&VfsAuditEvent) + Send + Sync>;

/// 工作区能力（由挂载模式与后端能力共同决定）。
///
/// `rename`/`copy` 表示**逻辑**能力：后端不支持原生操作时，`Workspace`
/// 仍会用 copy + delete 或递归复制实现，因此这里在可写时恒为 `true`。
/// 需要判断后端是否原生支持时看 `native_rename`/`native_copy`。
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
    /// 后端原生支持 `rename`（否则走 copy + delete）。
    pub native_rename: bool,
    /// 后端原生支持服务端 `copy`（否则逐文件读写）。
    pub native_copy: bool,
    /// 写支持 `if_not_exists`（`overwrite: false` 依赖它）。
    pub write_if_not_exists: bool,
}

struct Inner {
    id: WorkspaceId,
    mounts: RwLock<MountTable>,
    quota: WorkspaceQuota,
    used_bytes: AtomicU64,
    /// 独立计量的 temp 目录（VFS 语义）；每个 scope 一个 root，按最长前缀匹配。
    temp: RwLock<Vec<Arc<TempQuota>>>,
    host_root: Option<PathBuf>,
    audit: Option<AuditSink>,
}

/// temp 目录的独立配额状态。
struct TempQuota {
    root: VfsPath,
    quota: WorkspaceQuota,
    used_bytes: AtomicU64,
}

enum QuotaRef {
    Workspace,
    Temp(Arc<TempQuota>),
}

impl QuotaRef {
    fn used<'a>(&'a self, workspace_used: &'a AtomicU64) -> &'a AtomicU64 {
        match self {
            Self::Workspace => workspace_used,
            Self::Temp(temp) => &temp.used_bytes,
        }
    }

    fn limits(&self, workspace_quota: WorkspaceQuota) -> (Option<u64>, Option<u64>) {
        match self {
            Self::Workspace => (workspace_quota.max_total_bytes, workspace_quota.max_write_bytes),
            Self::Temp(temp) => (temp.quota.max_total_bytes, temp.quota.max_write_bytes),
        }
    }
}

/// 一次操作持有的锁：进程内路径锁 + 跨进程文件锁。
struct HeldLocks {
    _local: Vec<tokio::sync::OwnedMutexGuard<()>>,
    _cross: Vec<crate::CrossProcessGuard>,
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
    temp: Option<(VfsPath, WorkspaceQuota)>,
    host_root: Option<PathBuf>,
    audit: Option<AuditSink>,
}

impl WorkspaceBuilder {
    /// 新建构建器。
    #[must_use]
    pub fn new(id: WorkspaceId) -> Self {
        Self {
            id,
            mounts: MountTable::new(),
            quota: WorkspaceQuota::default(),
            temp: None,
            host_root: None,
            audit: None,
        }
    }

    /// 在 `/` 以外挂载一个 OpenDAL `Operator`（`opendal` feature）。
    #[cfg(feature = "opendal")]
    pub fn mount(
        mut self,
        path: VfsPath,
        operator: opendal::Operator,
        mode: MountMode,
    ) -> Result<Self, VfsError> {
        self.mounts.insert(Mount::new(path, operator, mode))?;
        Ok(self)
    }

    /// 在 `/` 以外挂载任意 [`Backend`]。
    pub fn mount_backend(
        mut self,
        path: VfsPath,
        backend: Arc<dyn Backend>,
        mode: MountMode,
    ) -> Result<Self, VfsError> {
        self.mounts
            .insert(Mount::from_backend(path, backend, mode))?;
        Ok(self)
    }

    /// 挂载一个已经构造好的 [`Mount`]。
    ///
    /// 需要携带宿主根目录（本地 `Fs`）或挂载标签时使用；普通场景用
    /// [`WorkspaceBuilder::mount`] 即可。
    pub fn add_mount(mut self, mount: Mount) -> Result<Self, VfsError> {
        self.mounts.insert(mount)?;
        Ok(self)
    }

    /// 挂载带 prefix 的 OpenDAL `Operator`（`opendal` feature）。
    #[cfg(feature = "opendal")]
    pub fn mount_with_prefix(
        mut self,
        path: VfsPath,
        operator: opendal::Operator,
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

    /// 安装审计回调；每次修改操作（含被拒绝的尝试）都会触发。
    #[must_use]
    pub fn audit_sink(mut self, sink: impl Fn(&VfsAuditEvent) + Send + Sync + 'static) -> Self {
        self.audit = Some(Arc::new(sink));
        self
    }

    /// 标记这是某个宿主目录的本地工作区（仅供物化 fast path / `host_root()` 查询）。
    ///
    /// 包含性检查、`host_path()` 和 `execution_root()` 只认挂载自身携带的
    /// host root（见 [`Mount::with_host_root`]）；手工构造本地工作区时应使用
    /// [`WorkspaceBuilder::add_mount`] 并显式设置 host root。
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
                used_bytes: AtomicU64::new(0),
                temp: RwLock::new(
                    self.temp
                        .map(|(root, quota)| {
                            Arc::new(TempQuota {
                                root,
                                quota,
                                used_bytes: AtomicU64::new(0),
                            })
                        })
                        .into_iter()
                        .collect(),
                ),
                host_root: self.host_root,
                audit: self.audit,
            }),
        })
    }
}

impl Workspace {
    /// CLI 默认实现：原生 `std::fs`，root 为给定目录。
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

        let backend = StdFsBackend::new(root.clone());
        WorkspaceBuilder::new(WorkspaceId::from_path(&root))
            .add_mount(
                Mount::from_backend(
                    VfsPath::root(),
                    Arc::new(backend),
                    MountMode::ReadWrite,
                )
                .with_host_root(root.clone()),
            )?
            .host_root(&root)
            .build()
    }

    /// 内存工作区，适合测试或 axum 临时任务（`opendal` feature）。
    #[cfg(feature = "opendal")]
    pub fn memory() -> Result<Self, VfsError> {
        WorkspaceBuilder::new(WorkspaceId::new("memory"))
            .mount(VfsPath::root(), crate::memory_operator(), MountMode::ReadWrite)?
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

    /// 当前挂载数量（含根挂载）。
    pub fn mount_count(&self) -> Result<usize, VfsError> {
        Ok(self
            .inner
            .mounts
            .read()
            .map_err(|_| VfsError::Backend("mount table poisoned".to_owned()))?
            .mounts()
            .len())
    }

    /// 是否存在根挂载之外的额外挂载。
    pub fn has_extra_mounts(&self) -> Result<bool, VfsError> {
        Ok(self.mount_count()? > 1)
    }

    pub(crate) fn root_mount(&self) -> Result<Mount, VfsError> {
        self.inner
            .mounts
            .read()
            .map_err(|_| VfsError::Backend("mount table poisoned".to_owned()))?
            .mounts()
            .into_iter()
            .find(|mount| mount.path().is_root())
            .cloned()
            .ok_or_else(|| VfsError::InvalidMount("workspace has no root mount".to_owned()))
    }

    /// 把虚拟路径映射到其挂载的宿主路径；非本地 `Fs` 挂载返回 `None`。
    ///
    /// 只用于本地 Fs 的 `ignore` 遍历 / 物化 fast path，不向工具暴露。
    /// 返回前会做一次包含性检查；符号链接逃出该挂载根目录时返回 `None`。
    #[must_use]
    pub fn host_path(&self, path: &VfsPath) -> Option<PathBuf> {
        // 有额外挂载时，宿主目录视图与 Workspace 视图不一致；让 find/grep
        // 走虚拟路径遍历，避免漏掉挂载点或读到被 shadow 的宿主内容。
        if self.has_extra_mounts().ok()? {
            return None;
        }
        let resolved = self.resolve_path(path).ok()?;
        let host_root = resolved.host_root.clone()?;
        self.ensure_contained(path, &resolved).ok()?;
        Some(host_root.join(resolved.key.trim_matches('/')))
    }

    /// 解析一个用户输入的路径。
    ///
    /// - 相对路径从 `/` 开始；
    /// - 落在某个挂载 `host_root` 之下的**宿主绝对路径**会被映射回虚拟路径
    ///   （取最长匹配的挂载，避免根挂载吞掉嵌套挂载）；
    /// - 其余绝对路径按虚拟路径处理。
    pub fn resolve(&self, input: &str) -> Result<VfsPath, VfsError> {
        if let Some(path) = self.resolve_host_absolute(input)? {
            return Ok(path);
        }
        VfsPath::parse(input)
    }

    fn resolve_host_absolute(&self, input: &str) -> Result<Option<VfsPath>, VfsError> {
        let normalized = normalize_host(input);
        if !normalized.starts_with('/') {
            return Ok(None);
        }
        let mounts: Vec<Mount> = self
            .inner
            .mounts
            .read()
            .map_err(|_| VfsError::Backend("mount table poisoned".to_owned()))?
            .mounts()
            .into_iter()
            .cloned()
            .collect();
        let haystack = fold_for_compare(&normalized);
        let mut best: Option<(usize, VfsPath)> = None;
        for mount in mounts {
            let Some(host) = mount.host_root() else {
                continue;
            };
            let host = normalize_host(&host.to_string_lossy());
            let host = host.trim_end_matches('/');
            if host.is_empty() {
                continue;
            }
            let needle = fold_for_compare(host);
            // 大小写折叠后长度可能变化（极少见的 Unicode）；此时放弃宿主路径映射。
            if needle.len() != host.len() {
                continue;
            }
            let matches = haystack == needle
                || (haystack.starts_with(&needle)
                    && haystack.as_bytes().get(needle.len()) == Some(&b'/'));
            if !matches {
                continue;
            }
            let relative = normalized[needle.len()..].trim_start_matches('/');
            let candidate = if relative.is_empty() {
                mount.path().clone()
            } else {
                mount.path().join(relative)?
            };
            if best
                .as_ref()
                .is_none_or(|(length, _)| host.len() > *length)
            {
                best = Some((host.len(), candidate));
            }
        }
        Ok(best.map(|(_, path)| path))
    }

    /// 当前挂载点列表（按路径排序）。
    pub fn mounts(&self) -> Result<Vec<VfsPath>, VfsError> {
        Ok(self
            .inner
            .mounts
            .read()
            .map_err(|_| VfsError::Backend("mount table poisoned".to_owned()))?
            .mounts()
            .into_iter()
            .map(|mount| mount.path().clone())
            .collect())
    }

    /// 卸载一个挂载点；根挂载与其下有子挂载的挂载点会被拒绝。
    pub fn unmount(&self, path: &VfsPath) -> Result<(), VfsError> {
        self.audit("unmount", path, None);
        tracing::debug!(mount = %path, "vfs unmount");
        self.inner
            .mounts
            .write()
            .map_err(|_| VfsError::Backend("mount table poisoned".to_owned()))?
            .remove(path)
            .map(|_| ())
    }

    /// 添加挂载（运行时授权新目录时使用）。
    pub fn mount(&self, mount: Mount) -> Result<(), VfsError> {
        self.audit("mount", mount.path(), None);
        tracing::debug!(mount = %mount.path(), "vfs mount");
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
        let backend = StdFsBackend::new(host.clone());
        self.mount(
            Mount::from_backend(virtual_path, Arc::new(backend), mode)
                .with_host_root(host.to_path_buf()),
        )
    }

    /// 能力查询（挂载模式 + 后端能力）。
    pub fn capabilities_at(&self, path: &VfsPath) -> Result<WorkspaceCapabilities, VfsError> {
        let resolved = self.resolve_path(path)?;
        let capability = resolved.backend.capabilities();
        let writable = resolved.mode.writable();
        Ok(WorkspaceCapabilities {
            read: capability.read,
            write: capability.write && writable,
            list: capability.list,
            // 逻辑能力：fallback 覆盖了后端缺失的原生操作。
            rename: capability.write && writable,
            copy: capability.read && capability.write && writable,
            create_dir: capability.write && writable,
            append: capability.append && writable,
            read_if_match: capability.read_if_match,
            write_if_match: capability.write_if_match && writable,
            native_rename: capability.rename && writable,
            native_copy: capability.copy && writable,
            write_if_not_exists: capability.write_if_not_exists && writable,
        })
    }

    /// 读取整个文件。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "read", vfs.path = %path))]
    pub async fn read(&self, path: &VfsPath) -> Result<Vec<u8>, VfsError> {
        let resolved = self.resolve_path(path)?;
        self.ensure_contained(path, &resolved)?;
        let data = resolved.backend.read(&resolved.key).await?;
        tracing::event!(
                target: "tower_metrics",
                tracing::Level::INFO,
                {
                    monotonic_counter.agent_vfs_bytes = data.len() as u64,
                    op = "read",
                }
        );
        Ok(data)
    }

    /// 读取 `[start, end)` 字节区间。
    ///
    /// 后端不支持 range 时退化为整文件读取再切片，保证语义一致。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "read_range", vfs.path = %path, vfs.range.start = start, vfs.range.end = end))]
    pub async fn read_range(
        &self,
        path: &VfsPath,
        start: u64,
        end: u64,
    ) -> Result<Vec<u8>, VfsError> {
        let resolved = self.resolve_path(path)?;
        self.ensure_contained(path, &resolved)?;
        if end <= start {
            return Ok(Vec::new());
        }
        let len = resolved.backend.stat(&resolved.key).await?.len;
        if start >= len {
            return Ok(Vec::new());
        }
        let end = end.min(len);
        resolved
            .backend
            .read_range(&resolved.key, start, end)
            .await
    }

    /// 写整个文件。
    pub async fn write(&self, path: &VfsPath, data: &[u8]) -> Result<(), VfsError> {
        self.write_with(path, data, WriteOptions::default()).await
    }

    fn audit(&self, operation: &'static str, path: &VfsPath, target: Option<&VfsPath>) {
        if let Some(sink) = &self.inner.audit {
            sink(&VfsAuditEvent {
                operation,
                path: path.clone(),
                target: target.cloned(),
                actor: None,
            });
        }
    }

    /// 当前配额配置。
    #[must_use]
    pub fn quota(&self) -> WorkspaceQuota {
        self.inner.quota
    }

    fn quota_ref(&self, path: &VfsPath) -> QuotaRef {
        let best = self.inner.temp.read().ok().and_then(|temps| {
            temps
                .iter()
                .filter(|temp| path.starts_with_mount(&temp.root))
                .max_by_key(|temp| temp.root.as_str().len())
                .cloned()
        });
        match best {
            Some(temp) => QuotaRef::Temp(temp),
            None => QuotaRef::Workspace,
        }
    }

    /// 原子预留配额；超额返回 [`VfsError::QuotaExceeded`]。
    fn reserve_at(used: &AtomicU64, max: Option<u64>, bytes: u64) -> Result<u64, VfsError> {
        let Some(max) = max else {
            return Ok(0);
        };
        let mut current = used.load(Ordering::Relaxed);
        loop {
            let next = match current.checked_add(bytes) {
                Some(next) if next <= max => next,
                _ => return Err(VfsError::QuotaExceeded),
            };
            match used.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Ok(bytes),
                Err(actual) => current = actual,
            }
        }
    }

    /// 预留成功但写入失败时退回预留额度。
    fn release_at(used: &AtomicU64, reservation: u64) {
        if reservation > 0 {
            used.fetch_sub(reservation, Ordering::AcqRel);
        }
    }

    /// 写入成功后释放预留，并按带符号的净增量修正占用。
    fn commit_at(used: &AtomicU64, reservation: u64, delta: i64) {
        Self::release_at(used, reservation);
        if delta > 0 {
            used.fetch_add(delta.unsigned_abs(), Ordering::AcqRel);
        } else if delta < 0 {
            let _ = used.try_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
                Some(current.saturating_sub(delta.unsigned_abs()))
            });
        }
    }

    /// 当前 workspace（不含 temp）的已占用字节数。
    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        self.inner.used_bytes.load(Ordering::Relaxed)
    }

    /// 当前 temp 的已占用字节数（未配置 temp 时与 workspace 相同来源）。
    #[must_use]
    pub fn temp_used_bytes(&self) -> u64 {
        self.inner
            .temp
            .read()
            .map(|temps| {
                temps
                    .iter()
                    .map(|temp| temp.used_bytes.load(Ordering::Relaxed))
                    .sum()
            })
            .unwrap_or_else(|_| self.used_bytes())
    }

    /// 配置 temp 目录的独立配额（宿主可覆盖 builder 配置）。
    pub fn configure_temp_quota(&self, root: VfsPath, quota: WorkspaceQuota) {
        if let Ok(mut temps) = self.inner.temp.write() {
            let used = temps
                .iter()
                .find(|temp| temp.root == root)
                .map_or(0, |temp| temp.used_bytes.load(Ordering::Relaxed));
            let entry = Arc::new(TempQuota {
                root: root.clone(),
                quota,
                used_bytes: AtomicU64::new(used),
            });
            if let Some(slot) = temps.iter_mut().find(|temp| temp.root == root) {
                *slot = entry;
            } else {
                temps.push(entry);
            }
        }
    }

    /// 带选项写整个文件。    /// 带选项写整个文件。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "write", vfs.path = %path, vfs.bytes = data.len()))]
    pub async fn write_with(
        &self,
        path: &VfsPath,
        data: &[u8],
        options: WriteOptions,
    ) -> Result<(), VfsError> {
        self.audit("write", path, None);
        tracing::debug!(path = %path, bytes = data.len(), "vfs write");
        let _guards = self.lock_paths(&[path]).await?;
        let result = self.write_inner(path, data, options).await;
        if result.is_ok() {
            tracing::event!(
                    target: "tower_metrics",
                    tracing::Level::INFO,
                    {
                        monotonic_counter.agent_vfs_bytes = data.len() as u64,
                        op = "write",
                    }
            );
        }
        result
    }

    /// 写实现；组合操作（`copy`）内部复用，避免审计里出现重复的子事件。
    async fn write_inner(
        &self,
        path: &VfsPath,
        data: &[u8],
        options: WriteOptions,
    ) -> Result<(), VfsError> {
        let resolved = self.resolve_path(path)?;
        self.ensure_not_root(path, &resolved)?;
        self.ensure_contained(path, &resolved)?;
        if !resolved.mode.writable() {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        let quota = self.quota_ref(path);
        let (max_total, max_write) = quota.limits(self.inner.quota);
        if let Some(max) = max_write
            && data.len() as u64 > max
        {
            tracing::warn!(path = %path, bytes = data.len(), max, "vfs quota exceeded");
            return Err(VfsError::QuotaExceeded);
        }
        // 先做所有可能提前返回的校验，再预留配额：预留之后只允许走
        // commit/release，避免提前返回把额度永久算在 used_bytes 上。
        if !options.overwrite {
            // `if_not_exists(true)` 是 OpenDAL 的「不存在才写」语义；
            // 后端不支持时会返回 `Unsupported`，不会静默覆盖。
            if options.if_match.is_some() {
                return Err(VfsError::InvalidPath(format!(
                    "{path}: overwrite=false 与 if_match 不能同时使用"
                )));
            }
            if options.atomic {
                return Err(VfsError::InvalidPath(format!(
                    "{path}: overwrite=false 与 atomic=true 不能同时使用"
                )));
            }
        }
        if options.create_parent {
            self.ensure_parent(&resolved).await?;
        }
        // 配额按「替换后的净占用」计算，并先做原子 reservation，
        // 避免并发写共同越过上限。
        let new_len = data.len() as u64;
        // 直接查后端而不是 `stat`：`stat` 会做 namespace 合成与包含性检查，
        // 且这里只需要长度，不必走完整元数据路径。
        let old_len = resolved
            .backend
            .stat(&resolved.key)
            .await
            .ok()
            .filter(|metadata| metadata.kind == VfsKind::File)
            .map_or(0, |metadata| metadata.len);
        let delta = i64::try_from(new_len).unwrap_or(i64::MAX)
            - i64::try_from(old_len).unwrap_or(i64::MAX);
        let used = quota.used(&self.inner.used_bytes);
        let reservation = Self::reserve_at(
            used,
            max_total,
            u64::try_from(delta.max(0)).unwrap_or(0),
        )?;
        if let Err(error) = resolved.backend.write(&resolved.key, data, &options).await {
            Self::release_at(used, reservation);
            return Err(error);
        }
        Self::commit_at(used, reservation, delta);
        Ok(())
    }

    /// 从指定偏移写入（不存在时创建）。
    ///
    /// 与 [`Workspace::write_with`] 一样经过路径锁、包含性检查、只读与配额；
    /// 后端支持 seek 时直接写，否则退化为读-改-写。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "write_at", vfs.path = %path, vfs.offset = offset, vfs.bytes = data.len()))]
    pub async fn write_at(
        &self,
        path: &VfsPath,
        offset: u64,
        data: &[u8],
    ) -> Result<(), VfsError> {
        self.audit("write_at", path, None);
        tracing::debug!(path = %path, offset, bytes = data.len(), "vfs write_at");
        let _guards = self.lock_paths(&[path]).await?;
        let resolved = self.resolve_path(path)?;
        self.ensure_not_root(path, &resolved)?;
        self.ensure_contained(path, &resolved)?;
        if !resolved.mode.writable() {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        let quota = self.quota_ref(path);
        let (max_total, max_write) = quota.limits(self.inner.quota);
        if let Some(max) = max_write
            && data.len() as u64 > max
        {
            return Err(VfsError::QuotaExceeded);
        }
        let old_len = resolved
            .backend
            .stat(&resolved.key)
            .await
            .ok()
            .filter(|metadata| metadata.kind == VfsKind::File)
            .map_or(0, |metadata| metadata.len);
        let new_len = old_len.max(offset.saturating_add(data.len() as u64));
        let delta = i64::try_from(new_len).unwrap_or(i64::MAX)
            - i64::try_from(old_len).unwrap_or(i64::MAX);
        let used = quota.used(&self.inner.used_bytes);
        let reservation = Self::reserve_at(
            used,
            max_total,
            u64::try_from(delta.max(0)).unwrap_or(0),
        )?;
        if let Err(error) = resolved.backend.write_at(&resolved.key, offset, data).await {
            Self::release_at(used, reservation);
            return Err(error);
        }
        Self::commit_at(used, reservation, delta);
        Ok(())
    }

    /// 截断/扩展到指定长度。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "set_len", vfs.path = %path, vfs.len = len))]
    pub async fn set_len(&self, path: &VfsPath, len: u64) -> Result<(), VfsError> {
        self.audit("set_len", path, None);
        tracing::debug!(path = %path, len, "vfs set_len");
        let _guards = self.lock_paths(&[path]).await?;
        let resolved = self.resolve_path(path)?;
        self.ensure_not_root(path, &resolved)?;
        self.ensure_contained(path, &resolved)?;
        if !resolved.mode.writable() {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        let old_len = resolved
            .backend
            .stat(&resolved.key)
            .await
            .ok()
            .filter(|metadata| metadata.kind == VfsKind::File)
            .map_or(0, |metadata| metadata.len);
        let delta = i64::try_from(len).unwrap_or(i64::MAX)
            - i64::try_from(old_len).unwrap_or(i64::MAX);
        let quota = self.quota_ref(path);
        let (max_total, _) = quota.limits(self.inner.quota);
        let used = quota.used(&self.inner.used_bytes);
        let reservation = Self::reserve_at(
            used,
            max_total,
            u64::try_from(delta.max(0)).unwrap_or(0),
        )?;
        if let Err(error) = resolved.backend.set_len(&resolved.key, len).await {
            Self::release_at(used, reservation);
            return Err(error);
        }
        Self::commit_at(used, reservation, delta);
        Ok(())
    }

    /// 设置访问/修改时间。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "set_times", vfs.path = %path))]
    pub async fn set_times(
        &self,
        path: &VfsPath,
        accessed: Option<std::time::SystemTime>,
        modified: Option<std::time::SystemTime>,
    ) -> Result<(), VfsError> {
        self.audit("set_times", path, None);
        let _guards = self.lock_paths(&[path]).await?;
        let resolved = self.resolve_path(path)?;
        self.ensure_not_root(path, &resolved)?;
        self.ensure_contained(path, &resolved)?;
        if !resolved.mode.writable() {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        resolved
            .backend
            .set_times(&resolved.key, accessed, modified)
            .await
    }

    /// 设置 POSIX 权限位。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "set_mode", vfs.path = %path, vfs.mode = mode))]
    pub async fn set_mode(&self, path: &VfsPath, mode: u32) -> Result<(), VfsError> {
        self.audit("set_mode", path, None);
        let _guards = self.lock_paths(&[path]).await?;
        let resolved = self.resolve_path(path)?;
        self.ensure_not_root(path, &resolved)?;
        self.ensure_contained(path, &resolved)?;
        if !resolved.mode.writable() {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        resolved.backend.set_mode(&resolved.key, mode).await
    }

    /// 读取符号链接的目标。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "read_link", vfs.path = %path))]
    pub async fn read_link(&self, path: &VfsPath) -> Result<String, VfsError> {
        let resolved = self.resolve_path(path)?;
        self.ensure_contained(path, &resolved)?;
        resolved.backend.read_link(&resolved.key).await
    }

    /// 创建符号链接：`link` 指向工作区内的 `target`。
    ///
    /// 两个路径必须落在同一个挂载内；链接内容存为相对路径，避免宿主绝对路径
    /// 泄漏到工作区。跨挂载、根路径、只读挂载都会被拒绝。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "symlink", vfs.target = %target, vfs.link = %link))]
    pub async fn symlink(&self, target: &VfsPath, link: &VfsPath) -> Result<(), VfsError> {
        self.audit("symlink", link, Some(target));
        let _guards = self.lock_paths(&[link]).await?;
        let link_resolved = self.resolve_path(link)?;
        let target_resolved = self.resolve_path(target)?;
        self.ensure_not_root(link, &link_resolved)?;
        self.ensure_contained(link, &link_resolved)?;
        self.ensure_contained(target, &target_resolved)?;
        if !link_resolved.mode.writable() {
            return Err(VfsError::ReadOnly(link.to_string()));
        }
        if link_resolved.mount != target_resolved.mount {
            return Err(VfsError::InvalidPath(format!(
                "symlink target `{target}` must be in the same mount as `{link}`"
            )));
        }
        if link == target {
            return Err(VfsError::InvalidPath(format!(
                "refusing to link `{link}` to itself"
            )));
        }
        self.ensure_parent(&link_resolved).await?;
        let base = link.parent().unwrap_or_else(VfsPath::root);
        let relative = relative_between(&base, target);
        link_resolved
            .backend
            .symlink(&relative, &link_resolved.key)
            .await
    }

    /// 读取文件内容及可用的 ETag（用于 compare-and-swap）。
    ///
    /// 先后端读取内容、再取 ETag；两次调用之间若有并发写入，CAS 会在写回时
    /// 失败并重试，而不是静默覆盖。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "read_with_etag", vfs.path = %path))]
    pub async fn read_with_etag(
        &self,
        path: &VfsPath,
    ) -> Result<(Vec<u8>, Option<String>), VfsError> {
        let data = self.read(path).await?;
        let etag = self.stat(path).await.ok().and_then(|meta| meta.etag);
        Ok((data, etag))
    }

    /// 取一组路径的锁：进程内互斥 + 跨进程 advisory 锁。
    ///
    /// 锁按「后端作用域 + key」注册在进程级表里（见 [`crate::locks`]）：
    /// 同一宿主目录上的多个 `Workspace` 实例（多会话 / subagent）会共享同一
    /// 把锁；原生 `Fs` 后端再叠加 `flock`，让多个 `tower-agent` 进程也串行化。
    ///
    /// 多路径（`rename`）按 key 排序后依次获取，避免 ABBA 死锁。
    async fn lock_paths(&self, paths: &[&VfsPath]) -> Result<HeldLocks, VfsError> {
        let mut entries: Vec<(String, Arc<dyn Backend>, String)> = Vec::with_capacity(paths.len());
        for path in paths {
            let resolved = self.resolve_path(path)?;
            let scope = resolved
                .backend
                .lock_scope()
                .map(str::to_owned)
                .unwrap_or_else(|| self.inner.id.as_str().to_owned());
            let key = resolved.key.trim_matches('/').to_owned();
            entries.push((format!("{scope}\u{0}{key}"), resolved.backend, key));
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries.dedup_by(|left, right| left.0 == right.0);

        let mut local = Vec::with_capacity(entries.len());
        let mut cross = Vec::with_capacity(entries.len());
        for (sort_key, backend, key) in entries {
            let lock = crate::locks::global_lock(&sort_key);
            let guard = tokio::time::timeout(crate::locks::LOCK_TIMEOUT, lock.lock_owned())
                .await
                .map_err(|_| {
                    VfsError::LockTimeout(format!(
                        "waiting for path lock timed out after {:?}",
                        crate::locks::LOCK_TIMEOUT
                    ))
                })?;
            local.push(guard);
            if let Some(guard) = backend
                .cross_process_lock(&key, crate::locks::LOCK_TIMEOUT)
                .await?
            {
                cross.push(guard);
            }
        }
        Ok(HeldLocks {
            _local: local,
            _cross: cross,
        })
    }

    /// 读-改-写（compare-and-swap）。
    ///
    /// `f` 接收当前内容，返回 `Some(new)` 表示写回、`None` 表示放弃。
    ///
    /// 一致性保证分两层：
    /// - 同一个 `Workspace` 进程内按路径互斥，并发的 `modify` 不会互相覆盖；
    /// - 后端支持 `write_with_if_match` 时再带上读到的 ETag，冲突时重试
    ///   （最多 `max_attempts` 次），可以挡住其他进程的写入。
    ///
    /// 后端不支持条件写（本地 `Fs`、`Memory` 都属于这一类）时只有进程内保证，
    /// 跨进程仍是最后写入者获胜。
    pub async fn modify<F>(
        &self,
        path: &VfsPath,
        max_attempts: u32,
        f: F,
    ) -> Result<ModifyOutcome, VfsError>
    where
        F: Fn(&[u8]) -> Option<Vec<u8>>,
    {
        self.audit("modify", path, None);
        tracing::debug!(path = %path, "vfs modify");
        let _guards = self.lock_paths(&[path]).await?;
        let attempts = max_attempts.max(1);
        for attempt in 1..=attempts {
            let (data, etag) = self.read_with_etag(path).await?;
            let Some(new_content) = f(&data) else {
                return Ok(ModifyOutcome {
                    changed: false,
                    attempts: attempt,
                });
            };
            if new_content == data {
                return Ok(ModifyOutcome {
                    changed: false,
                    attempts: attempt,
                });
            }
            let supports_if_match = self.capabilities_at(path)?.write_if_match;
            let conditional = etag.filter(|_| supports_if_match);
            match self
                .write_inner(
                    path,
                    &new_content,
                    WriteOptions {
                        overwrite: true,
                        atomic: true,
                        if_match: conditional,
                        ..WriteOptions::default()
                    },
                )
                .await
            {
                Ok(()) => {
                    return Ok(ModifyOutcome {
                        changed: true,
                        attempts: attempt,
                    });
                }
                // 期间有人改过：重读再试。
                Err(VfsError::ConditionNotMatch(_)) if attempt < attempts => continue,
                Err(error) => return Err(error),
            }
        }
        Err(VfsError::ConditionNotMatch(format!(
            "{path}: 重试 {attempts} 次仍未取得一致的快照"
        )))
    }

    /// 读取元数据。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "stat", vfs.path = %path))]
    pub async fn stat(&self, path: &VfsPath) -> Result<VfsMetadata, VfsError> {
        let resolved = self.resolve_path(path)?;
        if is_hidden_internal(path) {
            return Err(VfsError::NotFound(path.to_string()));
        }
        // 挂载点及挂载点的祖先目录在根后端里通常不存在，必须合成。
        if self.is_namespace_dir(path)? {
            return Ok(synthetic_dir(path));
        }
        self.ensure_contained(path, &resolved)?;
        let metadata = resolved.backend.stat(&resolved.key).await?;
        Ok(VfsMetadata {
            path: path.clone(),
            kind: metadata.kind,
            len: metadata.len,
            etag: metadata.etag,
            last_modified: metadata.last_modified,
            content_type: metadata.content_type,
            mode: metadata.mode,
        })
    }

    /// 列出目录。
    ///
    /// 返回的是挂载命名空间的联合视图：合成挂载点及其祖先目录，隐藏被
    /// 更深挂载 shadow 的根后端条目。`recursive` 会继续进入子挂载。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "list", vfs.path = %path, vfs.recursive = recursive))]
    pub async fn list(&self, path: &VfsPath, recursive: bool) -> Result<Vec<VfsEntry>, VfsError> {
        let resolved = self.resolve_path(path)?;
        self.ensure_contained(path, &resolved)?;
        let namespace_dir = self.is_namespace_dir(path)?;
        let entries = match resolved.backend.list(&resolved.key, recursive).await {
            Ok(entries) => entries,
            // 合成目录在根后端里可能根本不存在；它不是错误。
            Err(VfsError::NotFound(_)) if namespace_dir => Vec::new(),
            Err(error) => return Err(error),
        };

        if entries.is_empty() && !recursive && !namespace_dir {
            // 后端对文件的 list 可能返回空列表；用 stat 区分“文件/空目录”。
            match self.stat(path).await {
                Ok(metadata) if metadata.kind == VfsKind::File => {
                    return Err(VfsError::NotADirectory(path.to_string()));
                }
                Ok(_) => {}
                Err(VfsError::NotFound(_)) => {
                    return Err(VfsError::NotFound(path.to_string()));
                }
                Err(_) => {}
            }
        }

        let mut result: BTreeMap<VfsPath, VfsEntry> = BTreeMap::new();
        let base = resolved.key.trim_matches('/');
        for entry in entries {
            let key = entry.key.trim_matches('/');
            if key == base {
                // 有些后端（Fs）会把被列出的目录本身也返回。
                continue;
            }
            let relative = if base.is_empty() {
                key
            } else {
                key.strip_prefix(base).unwrap_or(key).trim_start_matches('/')
            };
            if relative.is_empty() {
                continue;
            }
            let vpath = path.join(relative)?;
            if self.is_shadowed_by_child_mount(&resolved.mount, &vpath)? {
                continue;
            }
            if is_hidden_internal(&vpath) {
                continue;
            }
            result.insert(
                vpath.clone(),
                VfsEntry {
                    path: vpath,
                    kind: entry.kind,
                    len: entry.len,
                },
            );
        }

        let children = self.child_mount_dirs(path)?;
        for child in &children {
            result.insert(
                child.clone(),
                VfsEntry {
                    path: child.clone(),
                    kind: VfsKind::Directory,
                    len: 0,
                },
            );
        }
        if recursive {
            for child in children {
                for entry in Box::pin(self.list(&child, true)).await? {
                    result.insert(entry.path.clone(), entry);
                }
            }
        }

        Ok(result.into_values().collect())
    }

    /// 挂载点及其祖先目录（在根后端里可能不存在）。
    fn is_namespace_dir(&self, path: &VfsPath) -> Result<bool, VfsError> {
        if path.is_root() {
            return Ok(true);
        }
        let mounts = self
            .inner
            .mounts
            .read()
            .map_err(|_| VfsError::Backend("mount table poisoned".to_owned()))?;
        Ok(mounts.mounts().iter().any(|mount| {
            mount.path() == path || (mount.path().starts_with_mount(path) && mount.path() != path)
        }))
    }

    /// 当前目录下需要合成的直接子目录（来自更深挂载点的第一段路径）。
    fn child_mount_dirs(&self, parent: &VfsPath) -> Result<Vec<VfsPath>, VfsError> {
        let mounts = self
            .inner
            .mounts
            .read()
            .map_err(|_| VfsError::Backend("mount table poisoned".to_owned()))?;
        let mut children = std::collections::BTreeSet::new();
        for mount in mounts.mounts() {
            if mount.path().is_root() || !mount.path().starts_with_mount(parent) {
                continue;
            }
            if mount.path() == parent {
                continue;
            }
            let relative = mount.path().strip_mount(parent).unwrap_or_default();
            let Some(first) = relative.split('/').next().filter(|part| !part.is_empty()) else {
                continue;
            };
            children.insert(parent.join(first)?);
        }
        Ok(children.into_iter().collect())
    }

    /// 某个根后端条目是否被更深的子挂载 shadow。
    fn is_shadowed_by_child_mount(
        &self,
        current_mount: &VfsPath,
        entry: &VfsPath,
    ) -> Result<bool, VfsError> {
        let mounts = self
            .inner
            .mounts
            .read()
            .map_err(|_| VfsError::Backend("mount table poisoned".to_owned()))?;
        Ok(mounts.mounts().iter().any(|mount| {
            let path = mount.path();
            !path.is_root()
                && path != current_mount
                && path.starts_with_mount(current_mount)
                && entry.starts_with_mount(path)
                && entry != path
        }))
    }

    /// 创建目录。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "create_dir", vfs.path = %path))]
    pub async fn create_dir(&self, path: &VfsPath) -> Result<(), VfsError> {
        self.audit("create_dir", path, None);
        tracing::debug!(path = %path, "vfs create_dir");
        let _guards = self.lock_paths(&[path]).await?;
        self.create_dir_inner(path).await
    }

    /// 创建目录实现；`copy`（在 `rename` 已持锁时）复用，避免重复加锁。
    async fn create_dir_inner(&self, path: &VfsPath) -> Result<(), VfsError> {
        let resolved = self.resolve_path(path)?;
        self.ensure_not_root(path, &resolved)?;
        self.ensure_contained(path, &resolved)?;
        if !resolved.mode.writable() {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        resolved.backend.create_dir(&resolved.key).await
    }

    /// 删除文件或目录。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "remove", vfs.path = %path, vfs.recursive = recursive))]
    pub async fn remove(&self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        self.audit("remove", path, None);
        tracing::debug!(path = %path, recursive, "vfs remove");
        let _guards = self.lock_paths(&[path]).await?;
        self.remove_inner(path, recursive).await
    }

    /// 删除实现；`rename` 在已持有锁时复用。
    async fn remove_inner(&self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        let resolved = self.resolve_path(path)?;
        self.ensure_not_root(path, &resolved)?;
        self.ensure_contained(path, &resolved)?;
        if !resolved.mode.writable() {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        // 目录下有子挂载时，递归删除只影响根后端的部分，会把挂载点变成孤儿；
        // 明确拒绝，让调用方先 `unmount`。
        let mounts = self.mounts()?;
        if let Some(child) = mounts
            .iter()
            .find(|mount| *mount != path && mount.starts_with_mount(path))
        {
            return Err(VfsError::MountHasChildren(format!("{path} (contains {child})")));
        }
        // 非递归删除只需要一次 stat：既用来回收配额，也用来判断是不是目录。
        let existing = if recursive {
            None
        } else {
            self.stat(path).await.ok()
        };
        // 删除要回收配额占用；先取大小，失败则不阻塞删除。递归删除只统计
        // 本挂载内的文件（子挂载的内容不会被这次删除影响）。
        let freed = if recursive {
            match self.list(path, true).await {
                Ok(entries) => {
                    let mut freed = 0u64;
                    for entry in entries {
                        if entry.kind != VfsKind::File {
                            continue;
                        }
                        match self.resolve_path(&entry.path) {
                            Ok(child) if child.mount == resolved.mount => {
                                freed = freed.saturating_add(entry.len);
                            }
                            _ => {}
                        }
                    }
                    freed
                }
                Err(_) => 0,
            }
        } else {
            existing
                .as_ref()
                .filter(|metadata| metadata.kind == VfsKind::File)
                .map_or(0, |metadata| metadata.len)
        };
        // 非递归删除目录：有内容报 `DirectoryNotEmpty`，空目录按递归删除清掉
        // 对象存储的 `d/` 标记（否则 Memory 会返回 Ok 但目录仍在）。
        if !recursive
            && existing
                .as_ref()
                .is_some_and(|metadata| metadata.kind == VfsKind::Directory)
        {
            let entries = self.list(path, false).await?;
            if !entries.is_empty() {
                return Err(VfsError::DirectoryNotEmpty(path.to_string()));
            }
            return resolved.backend.delete(&resolved.key, true).await;
        }
        resolved.backend.delete(&resolved.key, recursive).await?;
        if freed > 0 {
            // `used_bytes` 只统计本进程写入；删除外部创建的文件时不能直接
            // `fetch_sub`（会下溢），用饱和减法。temp 路径走独立计数。
            let quota = self.quota_ref(path);
            quota
                .used(&self.inner.used_bytes)
                .try_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
                    Some(current.saturating_sub(freed))
                })
                .ok();
        }
        Ok(())
    }

    /// 重命名/移动。
    ///
    /// 跨挂载或后端不支持 `rename` 时退化为 copy + delete。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "rename", vfs.from = %from, vfs.to = %to))]
    pub async fn rename(&self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.audit("rename", from, Some(to));
        tracing::debug!(from = %from, to = %to, "vfs rename");
        let _guards = self.lock_paths(&[from, to]).await?;
        let from_resolved = self.resolve_path(from)?;
        let to_resolved = self.resolve_path(to)?;
        self.ensure_not_root(from, &from_resolved)?;
        self.ensure_not_root(to, &to_resolved)?;
        self.ensure_contained(from, &from_resolved)?;
        self.ensure_contained(to, &to_resolved)?;
        if from == to {
            return Ok(());
        }
        if to.starts_with_mount(from) {
            return Err(VfsError::InvalidPath(format!(
                "refusing to move `{from}` into its own descendant `{to}`"
            )));
        }
        if !from_resolved.mode.writable() || !to_resolved.mode.writable() {
            return Err(VfsError::ReadOnly(format!("{from} -> {to}")));
        }
        self.ensure_destination_writable(to)?;
        if from_resolved.mount == to_resolved.mount {
            match from_resolved
                .backend
                .rename(&from_resolved.key, &to_resolved.key)
                .await
            {
                Ok(()) => return Ok(()),
                Err(VfsError::Unsupported { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        self.copy(from, to).await?;
        self.remove_inner(from, true).await
    }

    /// 复制文件或目录。
    #[tracing::instrument(level = "debug", name = "vfs.op", skip_all, fields(vfs.op = "copy", vfs.from = %from, vfs.to = %to))]
    pub async fn copy(&self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.audit("copy", from, Some(to));
        tracing::debug!(from = %from, to = %to, "vfs copy");
        let from_resolved = self.resolve_path(from)?;
        let to_resolved = self.resolve_path(to)?;
        self.ensure_not_root(from, &from_resolved)?;
        self.ensure_not_root(to, &to_resolved)?;
        self.ensure_contained(from, &from_resolved)?;
        self.ensure_contained(to, &to_resolved)?;
        if from == to {
            return Ok(());
        }
        if to.starts_with_mount(from) {
            return Err(VfsError::InvalidPath(format!(
                "refusing to copy `{from}` into its own descendant `{to}`"
            )));
        }
        if !to_resolved.mode.writable() {
            return Err(VfsError::ReadOnly(to.to_string()));
        }
        self.ensure_destination_writable(to)?;
        let metadata = match self.stat(from).await {
            Ok(metadata) => metadata,
            Err(VfsError::NotFound(_)) => {
                let entries = self.list(from, true).await?;
                if entries.is_empty() {
                    return Err(VfsError::NotFound(from.to_string()));
                }
                VfsMetadata {
                    path: from.clone(),
                    kind: VfsKind::Directory,
                    len: 0,
                    etag: None,
                    last_modified: None,
                    content_type: None,
                    mode: None,
                }
            }
            Err(error) => return Err(error),
        };
        if metadata.kind == VfsKind::Directory {
            self.create_dir_inner(to).await?;
            for entry in self.list(from, true).await? {
                let Some(relative) = entry.path.strip_mount(from) else {
                    continue;
                };
                let target = to.join(&relative)?;
                if entry.kind == VfsKind::Directory {
                    self.create_dir_inner(&target).await?;
                } else {
                    let data = self.read(&entry.path).await?;
                    self.write_inner(
                        &target,
                        &data,
                        WriteOptions {
                            create_parent: true,
                            ..WriteOptions::default()
                        },
                    )
                    .await?;
                }
            }
            return Ok(());
        }

        let data = self.read(from).await?;
        self.write_inner(
            to,
            &data,
            WriteOptions {
                create_parent: true,
                ..WriteOptions::default()
            },
        )
        .await
    }

    fn resolve_path(&self, path: &VfsPath) -> Result<Resolved, VfsError> {
        self.inner
            .mounts
            .read()
            .map_err(|_| VfsError::Backend("mount table poisoned".to_owned()))?
            .resolve(path)
    }

    /// 目标路径下若有只读子挂载，复制/重命名会中途失败并留下半成品；
    /// 提前检查，保证要么成功要么不动。
    fn ensure_destination_writable(&self, to: &VfsPath) -> Result<(), VfsError> {
        let mounts = self.mounts()?;
        for mount in mounts {
            if mount != *to && mount.starts_with_mount(to) {
                let resolved = self.resolve_path(&mount)?;
                if !resolved.mode.writable() {
                    return Err(VfsError::ReadOnly(format!(
                        "{to} contains read-only mount {mount}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// 拒绝修改工作区根或某个挂载的根。
    fn ensure_not_root(&self, path: &VfsPath, resolved: &Resolved) -> Result<(), VfsError> {
        if path.is_root() || path == &resolved.mount {
            return Err(VfsError::InvalidPath(format!(
                "refusing to modify workspace or mount root `{path}`"
            )));
        }
        Ok(())
    }

    /// 本地 Fs 挂载：拒绝通过符号链接逃出该挂载的根目录。
    ///
    /// 检查从目标路径开始，向上找到第一个存在的祖先再做 canonicalize。这样
    /// `link/newdir/file` 这种“目标本身不存在、但祖先是指向外部的 symlink”的
    /// 情况也能被拦住；如果路径本身是 symlink，canonicalize 会解析其最终目标。
    fn ensure_contained(&self, path: &VfsPath, resolved: &Resolved) -> Result<(), VfsError> {
        let Some(root) = resolved.host_root.as_deref() else {
            return Ok(());
        };
        let root = root
            .canonicalize()
            .map_err(|_| VfsError::PermissionDenied(path.to_string()))?;
        let candidate = root.join(resolved.key.trim_matches('/'));

        let mut probe = candidate.as_path();
        loop {
            match std::fs::symlink_metadata(probe) {
                Ok(_) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let Some(parent) = probe.parent() else {
                        return Err(VfsError::PermissionDenied(path.to_string()));
                    };
                    if parent == root {
                        // 根目录本身必然存在；直接用它作为 probe。
                        probe = &root;
                        break;
                    }
                    if !parent.starts_with(&root) {
                        return Err(VfsError::PermissionDenied(path.to_string()));
                    }
                    probe = parent;
                }
                Err(_) => return Err(VfsError::PermissionDenied(path.to_string())),
            }
        }

        let canonical = probe
            .canonicalize()
            .map_err(|_| VfsError::PermissionDenied(path.to_string()))?;
        if !canonical.starts_with(&root) {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        Ok(())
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
            // 对象存储可能不支持目录（create_dir 是 no-op），本地 Fs 则创建目录。
            resolved.backend.create_dir(&dir).await?;
        }
        Ok(())
    }
}

/// 从 `base` 目录到 `target` 的相对路径（POSIX `..` 形式）。
fn relative_between(base: &VfsPath, target: &VfsPath) -> String {
    let split = |path: &VfsPath| -> Vec<String> {
        path.as_str()
            .trim_matches('/')
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let base = split(base);
    let target = split(target);
    let common = base
        .iter()
        .zip(target.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let mut parts: Vec<String> = vec!["..".to_owned(); base.len() - common];
    parts.extend(target[common..].iter().cloned());
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

fn parent_key(key: &str) -> Option<String> {
    let key = key.trim_matches('/');
    if key.is_empty() {
        return None;
    }
    key.rsplit_once('/').map(|(parent, _)| parent.to_owned())
}


fn normalize_host(input: &str) -> String {
    input.replace('\\', "/")
}

fn fold_for_compare(input: &str) -> String {
    if cfg!(windows) {
        // Windows 路径大小写不敏感；仅用于比较，切片仍用原串。
        input.to_lowercase()
    } else {
        input.to_owned()
    }
}


fn is_hidden_internal(path: &VfsPath) -> bool {
    path.key().split('/').any(|segment| {
        // 历史工作区可能留有 OpenDAL 原子写目录；原生后端的临时文件也要隐藏。
        segment == ATOMIC_WRITE_DIR || segment.starts_with(".tower-agent-tmp-")
    })
}

fn synthetic_dir(path: &VfsPath) -> VfsMetadata {
    VfsMetadata {
        path: path.clone(),
        kind: VfsKind::Directory,
        len: 0,
        etag: None,
        last_modified: None,
        content_type: None,
        mode: Some(0o755),
    }
}



#[cfg(all(test, feature = "opendal"))]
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
                    ..WriteOptions::default()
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
    async fn lists_implicit_directory_non_recursively() {
        let workspace = Workspace::memory().unwrap();
        let file = workspace.resolve("d/f").unwrap();
        workspace
            .write_with(
                &file,
                b"x",
                WriteOptions {
                    create_parent: true,
                    ..WriteOptions::default()
                },
            )
            .await
            .unwrap();

        let dir = workspace.resolve("d").unwrap();
        let metadata = workspace.stat(&dir).await.unwrap();
        assert_eq!(metadata.kind, VfsKind::Directory);
        let entries = workspace.list(&dir, false).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, file);
    }

    #[tokio::test]
    async fn read_range_falls_back_to_full_read() {
        let workspace = Workspace::memory().unwrap();
        let path = workspace.resolve("a.txt").unwrap();
        workspace.write(&path, b"hello range").await.unwrap();
        assert_eq!(workspace.read_range(&path, 6, 11).await.unwrap(), b"range");
        assert_eq!(workspace.read_range(&path, 2, 2).await.unwrap(), b"");
        assert_eq!(workspace.read_range(&path, 100, 200).await.unwrap(), b"");
    }

    #[tokio::test]
    async fn copy_directory_is_recursive() {
        let workspace = Workspace::memory().unwrap();
        let from = workspace.resolve("src").unwrap();
        let to = workspace.resolve("dst").unwrap();
        workspace
            .write_with(
                &workspace.resolve("src/a.txt").unwrap(),
                b"a",
                WriteOptions {
                    create_parent: true,
                    ..WriteOptions::default()
                },
            )
            .await
            .unwrap();
        workspace
            .write_with(
                &workspace.resolve("src/nested/b.txt").unwrap(),
                b"b",
                WriteOptions {
                    create_parent: true,
                    ..WriteOptions::default()
                },
            )
            .await
            .unwrap();
        workspace.copy(&from, &to).await.unwrap();
        assert_eq!(
            workspace
                .read(&workspace.resolve("dst/a.txt").unwrap())
                .await
                .unwrap(),
            b"a"
        );
        assert_eq!(
            workspace
                .read(&workspace.resolve("dst/nested/b.txt").unwrap())
                .await
                .unwrap(),
            b"b"
        );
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
    #[cfg(unix)]
    async fn symlink_escape_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let workspace = Workspace::local(dir.path()).unwrap();
        let path = workspace.resolve("link/secret").unwrap();
        assert!(matches!(
            workspace.read(&path).await,
            Err(VfsError::PermissionDenied(_))
        ));
    }

    #[cfg(feature = "opendal")]
    #[tokio::test]
    async fn readonly_mount_rejects_writes() {
        let operator = crate::memory_operator();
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
