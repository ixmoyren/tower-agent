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
    path::PathBuf,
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
    async fn open(
        &self,
        path: &VfsPath,
        read: bool,
        write: bool,
        truncate: bool,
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
pub struct MountHandle {
    mountpoint: PathBuf,
    unmount: Option<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for MountHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountHandle")
            .field("mountpoint", &self.mountpoint)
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
        }
    }

    /// 挂载点。
    #[must_use]
    pub fn mountpoint(&self) -> &std::path::Path {
        &self.mountpoint
    }

    /// 主动卸载。
    pub fn unmount(mut self) {
        if let Some(unmount) = self.unmount.take() {
            unmount();
        }
    }
}

impl Drop for MountHandle {
    fn drop(&mut self) {
        if let Some(unmount) = self.unmount.take() {
            unmount();
        }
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
}

fn attrs(path: &VfsPath, metadata: &crate::VfsMetadata) -> MountFileAttr {
    MountFileAttr {
        path: path.clone(),
        kind: metadata.kind,
        len: metadata.len,
        mtime: metadata
            .last_modified
            .as_deref()
            .and_then(|value| value.parse::<i64>().ok()),
        mode: if metadata.kind == VfsKind::Directory {
            0o755
        } else {
            0o644
        },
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
        let metadata = self.workspace.stat(path).await?;
        Ok(attrs(path, &metadata))
    }

    async fn lookup(
        &self,
        parent: &VfsPath,
        name: &std::ffi::OsStr,
    ) -> Result<MountFileAttr, VfsError> {
        let name = name.to_string_lossy();
        if name == "." {
            return self.getattr(parent).await;
        }
        if name == ".." {
            return self
                .getattr(&parent.parent().unwrap_or_else(VfsPath::root))
                .await;
        }
        let path = parent.join(&name)?;
        self.getattr(&path).await
    }

    async fn open(
        &self,
        path: &VfsPath,
        read: bool,
        write: bool,
        truncate: bool,
    ) -> Result<u64, VfsError> {
        if write && self.options.read_only {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        let data = if write && !truncate {
            self.workspace.read(path).await.unwrap_or_default()
        } else if read || write {
            self.workspace.read(path).await?
        } else {
            Vec::new()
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
                    dirty: truncate || (write && !read),
                    read_only: !write,
                },
            );
        Ok(handle)
    }

    async fn read(&self, handle: u64, offset: u64, size: u32) -> Result<Vec<u8>, VfsError> {
        self.with_handle(handle, |file| {
            let start = (offset as usize).min(file.data.len());
            let end = (start + size as usize).min(file.data.len());
            file.data[start..end].to_vec()
        })
    }

    async fn write(&self, handle: u64, offset: u64, data: &[u8]) -> Result<u32, VfsError> {
        self.with_handle(handle, |file| {
            if file.read_only {
                return Err(VfsError::ReadOnly(file.path.to_string()));
            }
            let start = offset as usize;
            if start > file.data.len() {
                file.data.resize(start, 0);
            }
            let end = start + data.len();
            if end > file.data.len() {
                file.data.resize(end, 0);
            }
            file.data[start..end].copy_from_slice(data);
            file.dirty = true;
            Ok(data.len() as u32)
        })?
    }

    async fn flush(&self, handle: u64) -> Result<(), VfsError> {
        let (path, data, dirty) = {
            let handles = self
                .handles
                .lock()
                .map_err(|_| VfsError::Backend("mount handle table poisoned".to_owned()))?;
            let file = handles
                .get(&handle)
                .ok_or_else(|| VfsError::NotFound(format!("mount handle {handle}")))?;
            (file.path.clone(), file.data.clone(), file.dirty)
        };
        if dirty {
            self.workspace.write(&path, &data).await?;
            self.with_handle(handle, |file| file.dirty = false)?;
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
        self.getattr(path).await
    }

    async fn rmdir(&self, path: &VfsPath) -> Result<(), VfsError> {
        if self.options.read_only {
            return Err(VfsError::ReadOnly(path.to_string()));
        }
        self.workspace.remove(path, true).await
    }

    async fn unlink(&self, path: &VfsPath) -> Result<(), VfsError> {
        if self.options.read_only {
            return Err(VfsError::ReadOnly(path.to_string()));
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
        let mut data = self.workspace.read(path).await?;
        data.resize(len as usize, 0);
        self.workspace.write(path, &data).await?;
        self.getattr(path).await
    }

    async fn statfs(&self) -> Result<MountStatFs, VfsError> {
        Ok(MountStatFs {
            block_size: 4096,
            blocks: 1,
            blocks_free: u64::from(!self.options.read_only),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn open_dal_mount_fs_buffers_random_writes() {
        let workspace = Workspace::memory().unwrap();
        let path = workspace.resolve("/a.txt").unwrap();
        workspace.write(&path, b"hello world").await.unwrap();
        let fs = OpenDalMountFs::new(workspace.clone(), MountOptions::default());
        let handle = fs.open(&path, true, true, false).await.unwrap();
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
            fs.open(&path, false, true, true).await,
            Err(VfsError::ReadOnly(_))
        ));
    }
}
