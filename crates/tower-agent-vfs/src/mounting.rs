//! 平台无关的挂载抽象，以及 OpenDAL 的 POSIX 适配。
//!
//! `MountFs` 是 fuse3 / winfsp 适配器共同实现的 path-based 接口；业务逻辑只写一次。
//! 当前版本先提供 `OpenDalMountFs`（文件操作 + 句柄缓冲），平台适配器随后接入。

#[cfg(all(feature = "mount-unix", unix))]
mod fuse3;
#[cfg(all(feature = "mount-windows", windows))]
mod winfsp;

#[cfg(all(feature = "mount-unix", unix))]
pub use fuse3::mount as mount_unix;
#[cfg(all(feature = "mount-windows", windows))]
pub use winfsp::mount as mount_windows;

use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;

use crate::{VfsError, VfsKind, VfsPath, Workspace};

/// 挂载选项。
#[derive(Debug, Clone, Default)]
pub struct MountOptions {
    /// 只读挂载。
    pub read_only: bool,
}

/// 文件属性（跨平台子集）。
#[derive(Debug, Clone)]
pub struct MountFileAttr {
    /// 虚拟路径。
    pub path: VfsPath,
    /// 文件/目录。
    pub kind: VfsKind,
    /// 字节数。
    pub len: u64,
    /// 最后修改时间（Unix 秒）。
    pub mtime: Option<i64>,
    /// 权限位（合成值）。
    pub mode: u32,
}

/// 目录项。
#[derive(Debug, Clone)]
pub struct MountDirEntry {
    /// 名字。
    pub name: OsString,
    /// 文件/目录。
    pub kind: VfsKind,
}

/// 文件系统统计。
#[derive(Debug, Clone, Copy, Default)]
pub struct MountStatFs {
    /// 块大小。
    pub block_size: u32,
    /// 总块数。
    pub blocks: u64,
    /// 可用块数。
    pub blocks_free: u64,
}

/// 一个已打开的文件句柄（挂载层的写回缓冲）。
struct OpenFile {
    path: VfsPath,
    data: Vec<u8>,
    dirty: bool,
    read_only: bool,
    /// 每次写入/截断递增；`flush` 只清除自己快照对应的 dirty。
    generation: u64,
}

/// 平台无关的 path-based 挂载接口。
#[async_trait]
pub trait MountFs: Send + Sync {
    /// 获取属性。
    async fn getattr(&self, path: &VfsPath) -> Result<MountFileAttr, VfsError>;
    /// 查找目录项。
    async fn lookup(
        &self,
        parent: &VfsPath,
        name: &std::ffi::OsStr,
    ) -> Result<MountFileAttr, VfsError>;
    /// 打开文件。
    ///
    /// `create` 对应 `O_CREAT`：文件不存在时允许创建；`truncate` 对应
    /// `O_TRUNC`。平台适配器负责把 kernel flags 翻译成这三个布尔值。
    async fn open(
        &self,
        path: &VfsPath,
        read: bool,
        write: bool,
        truncate: bool,
        create: bool,
    ) -> Result<u64, VfsError>;
    /// 读取。
    async fn read(&self, handle: u64, offset: u64, size: u32) -> Result<Vec<u8>, VfsError>;
    /// 写入。
    async fn write(&self, handle: u64, offset: u64, data: &[u8]) -> Result<u32, VfsError>;
    /// 刷新。
    async fn flush(&self, handle: u64) -> Result<(), VfsError>;
    /// 关闭。
    async fn release(&self, handle: u64) -> Result<(), VfsError>;
    /// 列目录。
    async fn readdir(&self, path: &VfsPath) -> Result<Vec<MountDirEntry>, VfsError>;
    /// 创建目录。
    async fn mkdir(&self, path: &VfsPath) -> Result<MountFileAttr, VfsError>;
    /// 删除目录。
    async fn rmdir(&self, path: &VfsPath) -> Result<(), VfsError>;
    /// 删除文件。
    async fn unlink(&self, path: &VfsPath) -> Result<(), VfsError>;
    /// 重命名。
    async fn rename(&self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError>;
    /// 截断/设置属性。
    async fn set_len(&self, path: &VfsPath, len: u64) -> Result<MountFileAttr, VfsError>;
    /// 统计。
    async fn statfs(&self) -> Result<MountStatFs, VfsError>;
}

/// 挂载句柄；由平台适配器创建，Drop 时卸载。
///
/// 卸载（`fusermount3 -u` / WinFsp `host.stop()`）是阻塞调用，可能因为
/// 内核 busy、残留句柄或驱动卡住而长时间不返回：
///
/// - [`MountHandle::unmount`] 在后台线程执行，带超时；
/// - `Drop` 也把卸载放到独立线程，最多等待 [`DEFAULT_UNMOUNT_TIMEOUT`]，
///   超时后**不再阻塞**调用方，后台线程继续完成卸载。
pub struct MountHandle {
    mountpoint: PathBuf,
    unmount: Option<Box<dyn FnOnce() + Send>>,
    timeout: Duration,
}

/// `Drop`/同步卸载默认等待时长。
pub const DEFAULT_UNMOUNT_TIMEOUT: Duration = Duration::from_secs(10);

impl std::fmt::Debug for MountHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountHandle")
            .field("mountpoint", &self.mountpoint)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl MountHandle {
    /// 由平台适配器构造。
    #[must_use]
    pub fn new(mountpoint: PathBuf, unmount: impl FnOnce() + Send + 'static) -> Self {
        Self {
            mountpoint,
            unmount: Some(Box::new(unmount)),
            timeout: DEFAULT_UNMOUNT_TIMEOUT,
        }
    }

    /// 覆盖卸载超时。
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// 挂载点。
    #[must_use]
    pub fn mountpoint(&self) -> &std::path::Path {
        &self.mountpoint
    }

    /// 主动卸载（同步，最多阻塞 `timeout`）。
    ///
    /// 超时不会取消后台卸载线程，只是不让调用方继续等待。
    pub fn unmount(mut self) {
        self.run_unmount();
    }

    /// 主动卸载（异步）。卸载在工作线程执行，等待受 `timeout` 约束。
    pub async fn unmount_async(mut self) {
        let took = self.unmount.take();
        let Some(unmount) = took else {
            return;
        };
        let timeout = self.timeout;
        let mountpoint = self.mountpoint.clone();
        let waited = tokio::time::timeout(
            timeout,
            tokio::task::spawn_blocking(move || run_unmount_closure(unmount, &mountpoint)),
        )
        .await;
        match waited {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!(
                    "tower-agent-vfs: 卸载任务异常 {:?}: {error}",
                    self.mountpoint
                );
            }
            Err(_) => {
                eprintln!(
                    "tower-agent-vfs: 卸载 {timeout:?} 内未完成，后台线程继续卸载 {:?}",
                    self.mountpoint
                );
            }
        }
    }

    fn run_unmount(&mut self) {
        let Some(unmount) = self.unmount.take() else {
            return;
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        let mountpoint = self.mountpoint.clone();
        let spawned = std::thread::Builder::new()
            .name("tower-agent-vfs-unmount".to_owned())
            .spawn(move || {
                run_unmount_closure(unmount, &mountpoint);
                let _ = sender.send(());
            });
        if spawned.is_err() {
            eprintln!(
                "tower-agent-vfs: 无法为 {:?} 启动卸载线程；挂载点可能仍挂载",
                self.mountpoint
            );
            return;
        }
        // 超时后线程继续运行，句柄不再等待。
        if receiver.recv_timeout(self.timeout).is_err() {
            eprintln!(
                "tower-agent-vfs: 卸载 {:?} 超过 {:?} 未完成，后台线程继续卸载",
                self.mountpoint, self.timeout
            );
        }
    }
}

fn run_unmount_closure(unmount: Box<dyn FnOnce() + Send>, mountpoint: &Path) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(unmount));
    if result.is_err() {
        eprintln!("tower-agent-vfs: 卸载 {mountpoint:?} 时卸载回调 panic");
    }
}

impl Drop for MountHandle {
    fn drop(&mut self) {
        self.run_unmount();
    }
}

/// OpenDAL Workspace 的挂载适配器。
///
/// 写入先进入 per-handle 缓冲，`flush`/`release` 时整对象写回 Workspace；
/// 因此支持随机 offset 与截断，而不要求 OpenDAL 做随机写。
pub struct OpenDalMountFs {
    workspace: Workspace,
    options: MountOptions,
    handles: Mutex<HashMap<u64, OpenFile>>,
    next_handle: AtomicU64,
}

impl OpenDalMountFs {
    /// 构造。
    #[must_use]
    pub fn new(workspace: Workspace, options: MountOptions) -> Arc<Self> {
        Arc::new(Self {
            workspace,
            options,
            handles: Mutex::new(HashMap::new()),
            next_handle: AtomicU64::new(1),
        })
    }

    /// 共享的工作区。
    #[must_use]
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// 按写入后的文件长度检查工作区配额；超额返回 `QuotaExceeded`（映射 ENOSPC）。
    fn ensure_quota_headroom(&self, handle: u64, end: usize) -> Result<(), VfsError> {
        let Some(max) = self.workspace.quota().max_total_bytes else {
            return Ok(());
        };
        let old_len = self.with_handle(handle, |file| file.data.len())?;
        let delta = u64::try_from(end.saturating_sub(old_len)).unwrap_or(u64::MAX);
        if self.workspace.used_bytes().saturating_add(delta) > max {
            return Err(VfsError::QuotaExceeded);
        }
        Ok(())
    }

    fn with_handle<T>(
        &self,
        handle: u64,
        f: impl FnOnce(&mut OpenFile) -> T,
    ) -> Result<T, VfsError> {
        let mut handles = self
            .handles
            .lock()
            .map_err(|_| VfsError::Backend("mount handle table poisoned".to_owned()))?;
        let file = handles
            .get_mut(&handle)
            .ok_or_else(|| VfsError::NotFound(format!("mount handle {handle}")))?;
        Ok(f(file))
    }

    /// 如果该路径有 dirty 的打开句柄，返回基于缓冲区的合成属性。
    ///
    /// 没有这一步，`open(O_TRUNC)` / `create` 之后，`getattr` 仍会读到旧对象
    /// （或 `NotFound`），FUSE/WinFsp 的 create 就会失败。
    fn pending_attr(&self, path: &VfsPath) -> Result<Option<MountFileAttr>, VfsError> {
        let handles = self
            .handles
            .lock()
            .map_err(|_| VfsError::Backend("mount handle table poisoned".to_owned()))?;
        for file in handles.values() {
            if file.path == *path && file.dirty {
                return Ok(Some(MountFileAttr {
                    path: path.clone(),
                    kind: VfsKind::File,
                    len: u64::try_from(file.data.len()).unwrap_or(u64::MAX),
                    mtime: None,
                    mode: if file.read_only { 0o444 } else { 0o644 },
                }));
            }
        }
        Ok(None)
    }
}

fn attrs(path: &VfsPath, metadata: &crate::VfsMetadata) -> MountFileAttr {
    // 本地 Fs 能拿到真实权限位；对象存储回退到 0o644/0o755（保留可读/可执行语义）。
    let fallback = if metadata.kind == VfsKind::Directory {
        0o755
    } else {
        0o644
    };
    MountFileAttr {
        path: path.clone(),
        kind: metadata.kind,
        len: metadata.len,
        mtime: metadata.last_modified.and_then(|time| {
            time.duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|duration| duration.as_secs() as i64)
        }),
        mode: metadata.mode.unwrap_or(fallback) & 0o7777,
    }
}

#[async_trait]
impl MountFs for OpenDalMountFs {
    async fn getattr(&self, path: &VfsPath) -> Result<MountFileAttr, VfsError> {
        if path.is_root() {
            return Ok(MountFileAttr {
                path: path.clone(),
                kind: VfsKind::Directory,
                len: 0,
                mtime: None,
                mode: 0o755,
            });
        }
        if let Some(pending) = self.pending_attr(path)? {
            return Ok(pending);
        }
        let metadata = self.workspace.stat(path).await?;
        Ok(attrs(path, &metadata))
    }

    async fn lookup(
        &self,
        parent: &VfsPath,
        name: &std::ffi::OsStr,
    ) -> Result<MountFileAttr, VfsError> {
        let name = name
            .to_str()
            .ok_or_else(|| VfsError::InvalidPath("non-UTF-8 path component".to_owned()))?;
        if name == "." {
            return self.getattr(parent).await;
        }
        if name == ".." {
            return self
                .getattr(&parent.parent().unwrap_or_else(VfsPath::root))
                .await;
        }
        let path = parent.join(name)?;
        self.getattr(&path).await
    }

    async fn open(
        &self,
        path: &VfsPath,
        read: bool,
        write: bool,
        truncate: bool,
        create: bool,
    ) -> Result<u64, VfsError> {
        if truncate && !write {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        if write && self.options.read_only {
            return Err(VfsError::ReadOnly(path.to_string()));
        }

        let exists = match self.workspace.stat(path).await {
            Ok(_) => true,
            Err(VfsError::NotFound(_)) => false,
            Err(error) => return Err(error),
        };
        if !exists && !create {
            return Err(VfsError::NotFound(path.to_string()));
        }

        let (data, dirty) = if truncate {
            // O_TRUNC：不要先读旧内容；缓冲区从空开始，flush/release 时写回空对象。
            (Vec::new(), true)
        } else if exists {
            let data = if read || write {
                self.workspace.read(path).await?
            } else {
                Vec::new()
            };
            (data, false)
        } else {
            // O_CREAT 且文件不存在：空缓冲区，release 时创建空文件。
            (Vec::new(), true)
        };

        let handle = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.handles
            .lock()
            .map_err(|_| VfsError::Backend("mount handle table poisoned".to_owned()))?
            .insert(
                handle,
                OpenFile {
                    path: path.clone(),
                    data,
                    dirty,
                    read_only: !write,
                    generation: 0,
                },
            );
        Ok(handle)
    }

    async fn read(&self, handle: u64, offset: u64, size: u32) -> Result<Vec<u8>, VfsError> {
        self.with_handle(handle, |file| {
            let start = usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(file.data.len());
            let end = start.saturating_add(size as usize).min(file.data.len());
            file.data[start..end].to_vec()
        })
    }

    async fn write(&self, handle: u64, offset: u64, data: &[u8]) -> Result<u32, VfsError> {
        let start = usize::try_from(offset)
            .map_err(|_| VfsError::InvalidPath(format!("offset {offset} is too large")))?;
        let end = start
            .checked_add(data.len())
            .ok_or_else(|| VfsError::InvalidPath(format!("offset {offset} overflows")))?;
        let written = u32::try_from(data.len())
            .map_err(|_| VfsError::InvalidPath("write is too large".to_owned()))?;
        // 配额要在 write 时就拒绝：挂载层是整文件缓冲，数据要到 flush/release
        // 才写回 Workspace；那时再报错，调用方已经拿到成功返回值了。
        self.ensure_quota_headroom(handle, end)?;
        self.with_handle(handle, |file| {
            if file.read_only {
                return Err(VfsError::ReadOnly(file.path.to_string()));
            }
            if start > file.data.len() {
                file.data.resize(start, 0);
            }
            if end > file.data.len() {
                file.data.resize(end, 0);
            }
            file.data[start..end].copy_from_slice(data);
            file.dirty = true;
            file.generation = file.generation.wrapping_add(1);
            Ok(written)
        })?
    }

    async fn flush(&self, handle: u64) -> Result<(), VfsError> {
        let (path, data, dirty, generation) = {
            let handles = self
                .handles
                .lock()
                .map_err(|_| VfsError::Backend("mount handle table poisoned".to_owned()))?;
            let file = handles
                .get(&handle)
                .ok_or_else(|| VfsError::NotFound(format!("mount handle {handle}")))?;
            (
                file.path.clone(),
                file.data.clone(),
                file.dirty,
                file.generation,
            )
        };
        if dirty {
            self.workspace.write(&path, &data).await?;
            // 写回期间可能又有写入：只在 generation 未变时清除 dirty，
            // 否则会丢掉 flush 快照之后到达的数据。
            self.with_handle(handle, |file| {
                if file.generation == generation {
                    file.dirty = false;
                }
            })?;
        }
        Ok(())
    }

    async fn release(&self, handle: u64) -> Result<(), VfsError> {
        let file = self
            .handles
            .lock()
            .map_err(|_| VfsError::Backend("mount handle table poisoned".to_owned()))?
            .remove(&handle)
            .ok_or_else(|| VfsError::NotFound(format!("mount handle {handle}")))?;
        if file.dirty {
            self.workspace.write(&file.path, &file.data).await?;
        }
        Ok(())
    }

    async fn readdir(&self, path: &VfsPath) -> Result<Vec<MountDirEntry>, VfsError> {
        let mut entries = vec![
            MountDirEntry {
                name: OsString::from("."),
                kind: VfsKind::Directory,
            },
            MountDirEntry {
                name: OsString::from(".."),
                kind: VfsKind::Directory,
            },
        ];
        for entry in self.workspace.list(path, false).await? {
            if let Some(name) = entry.path.file_name() {
                entries.push(MountDirEntry {
                    name: OsString::from(name),
                    kind: entry.kind,
                });
            }
        }
        Ok(entries)
    }

    async fn mkdir(&self, path: &VfsPath) -> Result<MountFileAttr, VfsError> {
        if self.options.read_only {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        self.workspace.create_dir(path).await?;
        match self.getattr(path).await {
            Ok(attr) => Ok(attr),
            // 对象存储可能不会物化空目录；mkdir 仍应成功。
            Err(VfsError::NotFound(_)) => Ok(MountFileAttr {
                path: path.clone(),
                kind: VfsKind::Directory,
                len: 0,
                mtime: None,
                mode: 0o755,
            }),
            Err(error) => Err(error),
        }
    }

    async fn rmdir(&self, path: &VfsPath) -> Result<(), VfsError> {
        if self.options.read_only {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        let entries = self.workspace.list(path, false).await?;
        if !entries.is_empty() {
            return Err(VfsError::DirectoryNotEmpty(path.to_string()));
        }
        // 已确认目录为空；用递归删除清理对象存储里可能存在的 `d/` 目录标记。
        self.workspace.remove(path, true).await
    }

    async fn unlink(&self, path: &VfsPath) -> Result<(), VfsError> {
        if self.options.read_only {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        // POSIX：unlink 只接受非目录（目录由 rmdir 负责）；并发下内核可能先
        // 把路径做成目录，这里显式报 EISDIR 而不是把它删掉。
        if let Ok(metadata) = self.workspace.stat(path).await
            && metadata.kind == VfsKind::Directory
        {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        self.workspace.remove(path, false).await
    }

    async fn rename(&self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        if self.options.read_only {
            return Err(VfsError::ReadOnly(from.to_string()));
        }
        self.workspace.rename(from, to).await
    }

    async fn set_len(&self, path: &VfsPath, len: u64) -> Result<MountFileAttr, VfsError> {
        if self.options.read_only {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        let len = usize::try_from(len)
            .map_err(|_| VfsError::InvalidPath("file size is too large".to_owned()))?;

        // 增长同样要在返回前检查配额（原因同 write）。
        {
            let current = {
                let handles = self
                    .handles
                    .lock()
                    .map_err(|_| VfsError::Backend("mount handle table poisoned".to_owned()))?;
                handles
                    .values()
                    .find(|file| file.path == *path)
                    .map(|file| file.data.len())
            };
            let current = match current {
                Some(len) => len,
                None => usize::try_from(
                    self.workspace
                        .stat(path)
                        .await
                        .map(|metadata| metadata.len)
                        .unwrap_or(0),
                )
                .unwrap_or(0),
            };
            if let Some(max) = self.workspace.quota().max_total_bytes {
                let delta = u64::try_from(len.saturating_sub(current)).unwrap_or(u64::MAX);
                if self.workspace.used_bytes().saturating_add(delta) > max {
                    return Err(VfsError::QuotaExceeded);
                }
            }
        }
        // 有打开句柄时改缓冲区，不能先改对象再让 release 用旧缓冲覆盖回去。
        let mut updated_handle = false;
        {
            let mut handles = self
                .handles
                .lock()
                .map_err(|_| VfsError::Backend("mount handle table poisoned".to_owned()))?;
            for file in handles.values_mut() {
                if file.path == *path {
                    if file.read_only {
                        return Err(VfsError::ReadOnly(path.to_string()));
                    }
                    file.data.resize(len, 0);
                    file.dirty = true;
                    file.generation = file.generation.wrapping_add(1);
                    updated_handle = true;
                }
            }
        }
        if !updated_handle {
            let mut data = self.workspace.read(path).await?;
            data.resize(len, 0);
            self.workspace.write(path, &data).await?;
        }
        self.getattr(path).await
    }

    async fn statfs(&self) -> Result<MountStatFs, VfsError> {
        const BLOCK_SIZE: u64 = 4096;
        // 没有配额时报告一个足够大的合成容量；有配额时按「剩余额度」报告，
        // `df` 才不会显示总容量 4 KiB。
        let total_bytes = self
            .workspace
            .quota()
            .max_total_bytes
            .unwrap_or(1 << 40);
        let used = self.workspace.used_bytes().min(total_bytes);
        let blocks = total_bytes / BLOCK_SIZE;
        let blocks_free = if self.options.read_only {
            0
        } else {
            (total_bytes - used) / BLOCK_SIZE
        };
        Ok(MountStatFs {
            block_size: u32::try_from(BLOCK_SIZE).unwrap_or(4096),
            blocks,
            blocks_free,
        })
    }
}

#[cfg(all(test, feature = "opendal"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn open_dal_mount_fs_buffers_random_writes() {
        let workspace = Workspace::memory().unwrap();
        let path = workspace.resolve("/a.txt").unwrap();
        workspace.write(&path, b"hello world").await.unwrap();
        let fs = OpenDalMountFs::new(workspace.clone(), MountOptions::default());
        let handle = fs.open(&path, true, true, false, false).await.unwrap();
        fs.write(handle, 6, b"WORLD").await.unwrap();
        fs.flush(handle).await.unwrap();
        assert_eq!(workspace.read(&path).await.unwrap(), b"hello WORLD");
        fs.release(handle).await.unwrap();
    }

    #[tokio::test]
    async fn read_only_mount_rejects_writes() {
        let workspace = Workspace::memory().unwrap();
        let path = workspace.resolve("/a.txt").unwrap();
        workspace.write(&path, b"x").await.unwrap();
        let fs = OpenDalMountFs::new(workspace, MountOptions { read_only: true });
        assert!(matches!(
            fs.open(&path, false, true, true, false).await,
            Err(VfsError::ReadOnly(_))
        ));
    }

    #[tokio::test]
    async fn create_new_file_through_mount() {
        let workspace = Workspace::memory().unwrap();
        let path = workspace.resolve("/new.txt").unwrap();
        let fs = OpenDalMountFs::new(workspace.clone(), MountOptions::default());
        let handle = fs.open(&path, true, true, true, true).await.unwrap();
        assert_eq!(fs.getattr(&path).await.unwrap().len, 0);
        fs.write(handle, 0, b"hello").await.unwrap();
        fs.release(handle).await.unwrap();
        assert_eq!(workspace.read(&path).await.unwrap(), b"hello");
    }

    #[tokio::test]
    async fn open_without_create_on_missing_file_is_not_found() {
        let workspace = Workspace::memory().unwrap();
        let path = workspace.resolve("/missing.txt").unwrap();
        let fs = OpenDalMountFs::new(workspace, MountOptions::default());
        assert!(matches!(
            fs.open(&path, true, true, false, false).await,
            Err(VfsError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn truncate_is_visible_immediately_and_survives_release() {
        let workspace = Workspace::memory().unwrap();
        let path = workspace.resolve("/a.txt").unwrap();
        workspace.write(&path, b"0123456789").await.unwrap();
        let fs = OpenDalMountFs::new(workspace.clone(), MountOptions::default());
        let handle = fs.open(&path, true, true, true, false).await.unwrap();
        assert_eq!(fs.getattr(&path).await.unwrap().len, 0);
        assert!(fs.read(handle, 0, 16).await.unwrap().is_empty());
        fs.write(handle, 0, b"new").await.unwrap();
        fs.release(handle).await.unwrap();
        assert_eq!(workspace.read(&path).await.unwrap(), b"new");
    }

    #[tokio::test]
    async fn set_len_with_open_handle_is_not_overwritten_by_release() {
        let workspace = Workspace::memory().unwrap();
        let path = workspace.resolve("/b.txt").unwrap();
        workspace.write(&path, b"0123456789").await.unwrap();
        let fs = OpenDalMountFs::new(workspace.clone(), MountOptions::default());
        let handle = fs.open(&path, true, true, false, false).await.unwrap();
        fs.write(handle, 0, b"AB").await.unwrap();
        fs.set_len(&path, 2).await.unwrap();
        assert_eq!(fs.getattr(&path).await.unwrap().len, 2);
        fs.release(handle).await.unwrap();
        assert_eq!(workspace.read(&path).await.unwrap(), b"AB");
    }

    #[tokio::test]
    async fn readdir_returns_dot_entries_exactly_once() {
        let workspace = Workspace::memory().unwrap();
        workspace
            .write_with(
                &workspace.resolve("d/f.txt").unwrap(),
                b"x",
                crate::WriteOptions {
                    create_parent: true,
                    ..crate::WriteOptions::default()
                },
            )
            .await
            .unwrap();
        let fs = OpenDalMountFs::new(workspace, MountOptions::default());
        let entries = fs.readdir(&VfsPath::parse("/d").unwrap()).await.unwrap();
        let names: Vec<String> = entries
            .iter()
            .map(|entry| entry.name.to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![".", "..", "f.txt"]);
    }

    #[tokio::test]
    async fn rmdir_non_empty_is_rejected() {
        let workspace = Workspace::memory().unwrap();
        workspace
            .write_with(
                &workspace.resolve("d/f").unwrap(),
                b"x",
                crate::WriteOptions {
                    create_parent: true,
                    ..crate::WriteOptions::default()
                },
            )
            .await
            .unwrap();
        let fs = OpenDalMountFs::new(workspace, MountOptions::default());
        assert!(matches!(
            fs.rmdir(&VfsPath::parse("/d").unwrap()).await,
            Err(VfsError::DirectoryNotEmpty(_))
        ));
    }

    #[tokio::test]
    async fn rmdir_empty_directory_succeeds() {
        let workspace = Workspace::memory().unwrap();
        let path = VfsPath::parse("/d").unwrap();
        workspace.create_dir(&path).await.unwrap();
        let fs = OpenDalMountFs::new(workspace, MountOptions::default());
        fs.rmdir(&path).await.unwrap();
        assert!(fs.getattr(&path).await.is_err());
    }
}

#[cfg(test)]
mod unmount_tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    use super::MountHandle;

    #[test]
    fn drop_does_not_block_past_the_timeout() {
        let finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&finished);
        let handle = MountHandle::new(
            std::env::temp_dir().join("tower-agent-vfs-timeout-test"),
            move || {
                // 模拟卸载卡住。
                std::thread::sleep(Duration::from_millis(600));
                flag.store(true, Ordering::SeqCst);
            },
        )
        .with_timeout(Duration::from_millis(50));

        let start = Instant::now();
        drop(handle);
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "drop blocked for {:?}",
            start.elapsed()
        );

        // 后台线程最终仍会完成卸载。
        let deadline = Instant::now() + Duration::from_secs(5);
        while !finished.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(finished.load(Ordering::SeqCst), "detached unmount never ran");
    }

    #[test]
    fn explicit_unmount_runs_the_closure_once() {
        let calls = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&calls);
        let handle = MountHandle::new(
            std::env::temp_dir().join("tower-agent-vfs-unmount-test"),
            move || flag.store(true, Ordering::SeqCst),
        );
        handle.unmount();
        assert!(calls.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn async_unmount_completes() {
        let calls = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&calls);
        let handle = MountHandle::new(
            std::env::temp_dir().join("tower-agent-vfs-async-unmount-test"),
            move || flag.store(true, Ordering::SeqCst),
        );
        handle.unmount_async().await;
        assert!(calls.load(Ordering::SeqCst));
    }
}
