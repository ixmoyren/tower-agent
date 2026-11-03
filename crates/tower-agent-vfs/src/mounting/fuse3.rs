//! Unix FUSE3 adapter for [`MountFs`](super::MountFs).

use std::{
    ffi::OsStr,
    num::NonZeroU32,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use fuse3::{
    FileType, MountOptions as FuseMountOptions, SetAttr,
    path::{
        PathFilesystem, Request, Session,
        reply::{
            DirectoryEntry, DirectoryEntryPlus, FileAttr, ReplyAttr, ReplyCreated, ReplyData,
            ReplyDirectory, ReplyDirectoryPlus, ReplyEntry, ReplyInit, ReplyOpen, ReplyStatFs,
            ReplyWrite,
        },
    },
};
use futures_util::stream;

use super::{MountFileAttr, MountFs, MountHandle, MountOptions, OpenDalMountFs};
use crate::{VfsError, VfsKind, VfsPath};

const TTL: Duration = Duration::from_secs(1);
const MAX_WRITE: u32 = 128 * 1024;

/// Mount an OpenDAL workspace through FUSE3.
///
/// 非 root 用户走 `fusermount3`（需要 fuse3 的 `unprivileged` feature 与
/// setuid 的 `fusermount3`）；root 直接 `mount(2)`。
///
/// # Runtime
///
/// 挂载后的 FUSE 服务作为任务运行在**调用 `mount` 时的 tokio runtime** 上。
/// 因此不要在 current-thread runtime 的线程里做阻塞式文件操作（`std::fs`）：
/// 服务任务无法被调度，操作会一直挂起。要么用 multi-thread runtime，要么把
/// 阻塞操作放到 `spawn_blocking`。
///
/// # Unmount
///
/// 卸载先尝试 `fusermount3 -u`；挂载点仍被打开时会退化为惰性卸载
/// `fusermount3 -u -z`，失败则保留挂载点（绝不递归删除）。
pub async fn mount(
    workspace: crate::Workspace,
    options: MountOptions,
    mountpoint: Option<PathBuf>,
) -> Result<MountHandle, VfsError> {
    let (mountpoint, owned_mountpoint) = prepare_mountpoint(mountpoint)?;

    let fs = OpenDalMountFs::new(workspace, options.clone());
    let adapter = Fuse3Adapter { fs };
    let mut fuse_options = FuseMountOptions::default();
    fuse_options.fs_name("tower-agent-vfs");
    fuse_options.read_only(options.read_only);

    // 非 root 必须走 fusermount3（setuid）这条 unprivileged 路径；直接
    // `mount(2)` 在普通用户下只会得到 EPERM。
    let session = Session::new(fuse_options);
    let mounted = if rustix::process::getuid().is_root() {
        session.mount(adapter, &mountpoint).await
    } else {
        session.mount_with_unprivileged(adapter, &mountpoint).await
    };
    let handle = match mounted {
        Ok(handle) => handle,
        Err(error) => {
            if owned_mountpoint {
                let _ = std::fs::remove_dir(&mountpoint);
            }
            return Err(VfsError::Backend(format!("fuse mount: {error}")));
        }
    };

    let task_mountpoint = mountpoint.clone();
    tokio::spawn(async move {
        let _ = handle.await;
        let _ = task_mountpoint;
    });

    let unmount_point = mountpoint.clone();
    Ok(MountHandle::new(mountpoint, move || {
        let unmounted = run_fusermount(&unmount_point, false);
        match unmounted {
            Ok(()) => {
                // 只清理库自己创建的目录，且只在卸载成功后删除。
                // 绝不能递归删除：调用方传入的目录可能包含用户数据。
                if owned_mountpoint {
                    let _ = std::fs::remove_dir(&unmount_point);
                }
            }
            Err(error) => {
                // 还有打开的句柄时普通卸载会 EBUSY；退化为惰性卸载（-z），
                // 让挂载立即从命名空间分离、由内核在最后一个引用关闭后清理。
                // 仍然失败则保留挂载点，绝不递归删除。
                match run_fusermount(&unmount_point, true) {
                    Ok(()) => {
                        if owned_mountpoint {
                            let _ = std::fs::remove_dir(&unmount_point);
                        }
                    }
                    Err(lazy_error) => {
                        eprintln!(
                            "tower-agent-vfs: 卸载 FUSE {unmount_point:?} 失败（{error}）；\
                             惰性卸载也失败（{lazy_error}）；保留挂载点"
                        );
                    }
                }
            }
        }
    }))
}

/// 调用 `fusermount3` 卸载；`lazy` 为真时加 `-z`。
fn run_fusermount(mountpoint: &std::path::Path, lazy: bool) -> Result<(), String> {
    let mut command = std::process::Command::new("fusermount3");
    command.arg("-u");
    if lazy {
        command.arg("-z");
    }
    match command.arg(mountpoint).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(status.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

/// 返回挂载点，以及该目录是否由本库创建。
///
/// 只有本库创建的目录才允许在卸载成功后删除；调用方传入的路径即使为空也
/// 保持原样，避免误删用户目录。
fn prepare_mountpoint(mountpoint: Option<PathBuf>) -> Result<(PathBuf, bool), VfsError> {
    let path = mountpoint.unwrap_or_else(default_mountpoint);
    if path.exists() {
        if !path.is_dir() {
            return Err(VfsError::Backend(format!(
                "mountpoint {} is not a directory",
                path.display()
            )));
        }
        return Ok((path, false));
    }
    std::fs::create_dir_all(&path)
        .map_err(|error| VfsError::Backend(format!("mountpoint {}: {error}", path.display())))?;
    Ok((path, true))
}

fn default_mountpoint() -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("tower-agent-vfs-{}-{seq}", std::process::id()))
}

struct Fuse3Adapter {
    fs: Arc<OpenDalMountFs>,
}

fn path_from_os(path: &OsStr) -> Result<VfsPath, fuse3::Errno> {
    // 虚拟路径是 UTF-8 字符串；非 UTF-8 文件名不能被 `to_string_lossy`
    // 静默映射（两个不同的非法名可能折叠到同一个路径，从而读写错文件）。
    let Some(text) = path.to_str() else {
        return Err(libc::EILSEQ.into());
    };
    VfsPath::parse(text).map_err(|_| libc::ENOENT.into())
}

/// 把父路径与目录项名拼成虚拟路径；非 UTF-8 名字返回 `EILSEQ`。
fn join_name(parent: &VfsPath, name: &OsStr) -> Result<VfsPath, fuse3::Errno> {
    let Some(name) = name.to_str() else {
        return Err(libc::EILSEQ.into());
    };
    parent.join(name).map_err(|_| libc::EINVAL.into())
}

fn kind_from_vfs(kind: VfsKind) -> FileType {
    match kind {
        VfsKind::File => FileType::RegularFile,
        VfsKind::Directory => FileType::Directory,
    }
}

fn attr_from_vfs(attr: &MountFileAttr) -> FileAttr {
    let mtime = attr
        .mtime
        .and_then(|seconds| u64::try_from(seconds).ok())
        .map_or(SystemTime::now(), |seconds| {
            UNIX_EPOCH + Duration::from_secs(seconds)
        });
    FileAttr {
        size: attr.len,
        blocks: attr.len.div_ceil(512),
        atime: mtime,
        mtime,
        ctime: mtime,
        #[cfg(target_os = "macos")]
        crtime: mtime,
        kind: kind_from_vfs(attr.kind),
        perm: attr.mode as u16,
        nlink: 1,
        uid: rustix::process::getuid().as_raw(),
        gid: rustix::process::getgid().as_raw(),
        rdev: 0,
        #[cfg(target_os = "macos")]
        flags: 0,
        blksize: 4096,
    }
}

impl From<VfsError> for fuse3::Errno {
    fn from(error: VfsError) -> Self {
        io_error(error)
    }
}

fn io_error(error: VfsError) -> fuse3::Errno {
    match error {
        VfsError::NotFound(_) => libc::ENOENT.into(),
        VfsError::PermissionDenied(_) | VfsError::ReadOnly(_) => libc::EACCES.into(),
        VfsError::DirectoryNotEmpty(_) => libc::ENOTEMPTY.into(),
        VfsError::ConditionNotMatch(_) => libc::EAGAIN.into(),
        VfsError::NotADirectory(_) => libc::ENOTDIR.into(),
        VfsError::IsADirectory(_) => libc::EISDIR.into(),
        VfsError::MountHasChildren(_) => libc::EBUSY.into(),
        VfsError::QuotaExceeded => libc::ENOSPC.into(),
        VfsError::LockTimeout(_) => libc::EBUSY.into(),
        VfsError::Unsupported { .. } => libc::EOPNOTSUPP.into(),
        VfsError::InvalidPath(_) => libc::EINVAL.into(),
        _ => libc::EIO.into(),
    }
}

impl PathFilesystem for Fuse3Adapter {
    async fn init(&self, _req: Request) -> fuse3::Result<ReplyInit> {
        Ok(ReplyInit {
            max_write: NonZeroU32::new(MAX_WRITE).expect("MAX_WRITE"),
        })
    }

    async fn destroy(&self, _req: Request) {}

    async fn lookup(
        &self,
        _req: Request,
        parent: &OsStr,
        name: &OsStr,
    ) -> fuse3::Result<ReplyEntry> {
        let parent = path_from_os(parent)?;
        let attr = self.fs.lookup(&parent, name).await.map_err(io_error)?;
        Ok(ReplyEntry {
            ttl: TTL,
            attr: attr_from_vfs(&attr),
        })
    }

    async fn getattr(
        &self,
        _req: Request,
        path: Option<&OsStr>,
        _fh: Option<u64>,
        _flags: u32,
    ) -> fuse3::Result<ReplyAttr> {
        let path = match path {
            Some(path) => path_from_os(path)?,
            None => VfsPath::root(),
        };
        let attr = self.fs.getattr(&path).await.map_err(io_error)?;
        Ok(ReplyAttr {
            ttl: TTL,
            attr: attr_from_vfs(&attr),
        })
    }

    async fn setattr(
        &self,
        _req: Request,
        path: Option<&OsStr>,
        _fh: Option<u64>,
        set_attr: SetAttr,
    ) -> fuse3::Result<ReplyAttr> {
        let path = path.ok_or_else(|| fuse3::Errno::from(libc::EBADF))?;
        let path = path_from_os(path)?;
        let attr = match set_attr.size {
            Some(size) => self.fs.set_len(&path, size).await.map_err(io_error)?,
            None => self.fs.getattr(&path).await.map_err(io_error)?,
        };
        Ok(ReplyAttr {
            ttl: TTL,
            attr: attr_from_vfs(&attr),
        })
    }

    async fn mkdir(
        &self,
        _req: Request,
        parent: &OsStr,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
    ) -> fuse3::Result<ReplyEntry> {
        let path = join_name(&path_from_os(parent)?, name)?;
        let attr = self.fs.mkdir(&path).await.map_err(io_error)?;
        Ok(ReplyEntry {
            ttl: TTL,
            attr: attr_from_vfs(&attr),
        })
    }

    async fn unlink(&self, _req: Request, parent: &OsStr, name: &OsStr) -> fuse3::Result<()> {
        let path = join_name(&path_from_os(parent)?, name)?;
        self.fs.unlink(&path).await.map_err(io_error)
    }

    async fn rmdir(&self, _req: Request, parent: &OsStr, name: &OsStr) -> fuse3::Result<()> {
        let path = join_name(&path_from_os(parent)?, name)?;
        self.fs.rmdir(&path).await.map_err(io_error)
    }

    async fn rename(
        &self,
        _req: Request,
        origin_parent: &OsStr,
        origin_name: &OsStr,
        parent: &OsStr,
        name: &OsStr,
    ) -> fuse3::Result<()> {
        let from = join_name(&path_from_os(origin_parent)?, origin_name)?;
        let to = join_name(&path_from_os(parent)?, name)?;
        self.fs.rename(&from, &to).await.map_err(io_error)
    }

    async fn open(&self, _req: Request, path: &OsStr, flags: u32) -> fuse3::Result<ReplyOpen> {
        let path = path_from_os(path)?;
        let read = flags & (libc::O_ACCMODE as u32) != libc::O_WRONLY as u32;
        let write = flags & (libc::O_ACCMODE as u32) != libc::O_RDONLY as u32;
        let truncate = flags & (libc::O_TRUNC as u32) != 0;
        let create = flags & (libc::O_CREAT as u32) != 0;
        let fh = self
            .fs
            .open(&path, read, write, truncate, create)
            .await
            .map_err(io_error)?;
        Ok(ReplyOpen { fh, flags: 0 })
    }

    async fn create(
        &self,
        _req: Request,
        parent: &OsStr,
        name: &OsStr,
        _mode: u32,
        _flags: u32,
    ) -> fuse3::Result<ReplyCreated> {
        let path = join_name(&path_from_os(parent)?, name)?;
        let fh = self
            .fs
            .open(&path, true, true, true, true)
            .await
            .map_err(io_error)?;
        let attr = self.fs.getattr(&path).await.map_err(io_error)?;
        Ok(ReplyCreated {
            ttl: TTL,
            attr: attr_from_vfs(&attr),
            generation: 0,
            fh,
            // 不要把 open(2) 的 flags 原样回给内核：位定义不同
            // （例如 O_WRONLY=1 会被当成 FOPEN_DIRECT_IO）。
            flags: 0,
        })
    }

    async fn read(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        offset: u64,
        size: u32,
    ) -> fuse3::Result<ReplyData> {
        let data = self.fs.read(fh, offset, size).await.map_err(io_error)?;
        Ok(ReplyData { data: data.into() })
    }

    async fn write(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        offset: u64,
        data: &[u8],
        _write_flags: u32,
        _flags: u32,
    ) -> fuse3::Result<ReplyWrite> {
        let written = self.fs.write(fh, offset, data).await.map_err(io_error)?;
        Ok(ReplyWrite { written })
    }

    async fn flush(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        _lock_owner: u64,
    ) -> fuse3::Result<()> {
        self.fs.flush(fh).await.map_err(io_error)
    }

    async fn fsync(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        _datasync: bool,
    ) -> fuse3::Result<()> {
        self.fs.flush(fh).await.map_err(io_error)
    }

    async fn release(
        &self,
        _req: Request,
        _path: Option<&OsStr>,
        fh: u64,
        _flags: u32,
        _lock_owner: u64,
        _flush: bool,
    ) -> fuse3::Result<()> {
        self.fs.release(fh).await.map_err(io_error)
    }

    async fn opendir(
        &self,
        _req: Request,
        path: &OsStr,
        _flags: u32,
    ) -> fuse3::Result<ReplyOpen> {
        // 目录必须能被 open，否则内核在 readdir 之前就以 ENOSYS 失败。
        // 这里用无状态目录 I/O（fh = 0），readdir 每次按 offset 重新列举。
        let path = path_from_os(path)?;
        // 先确认目录存在，让 open 的失败语义与 POSIX 一致。
        let attr = self.fs.getattr(&path).await.map_err(io_error)?;
        if attr.kind != VfsKind::Directory {
            return Err(libc::ENOTDIR.into());
        }
        Ok(ReplyOpen { fh: 0, flags: 0 })
    }

    async fn readdir<'a>(
        &'a self,
        _req: Request,
        path: &'a OsStr,
        _fh: u64,
        offset: i64,
    ) -> fuse3::Result<
        ReplyDirectory<
            impl futures_util::stream::Stream<Item = fuse3::Result<DirectoryEntry>> + Send + 'a,
        >,
    > {
        let path = path_from_os(path)?;
        // `MountFs::readdir` 已经返回 `.` 与 `..`，这里不能再补一遍。
        let entries = self.fs.readdir(&path).await.map_err(io_error)?;
        let skip = usize::try_from(offset.max(0)).unwrap_or(0);
        let entries = entries
            .into_iter()
            .enumerate()
            .skip(skip)
            .map(|(index, entry)| {
                Ok(DirectoryEntry {
                    kind: kind_from_vfs(entry.kind),
                    name: entry.name,
                    offset: (index + 1) as i64,
                })
            })
            .collect::<Vec<_>>();
        Ok(ReplyDirectory {
            entries: stream::iter(entries),
        })
    }

    async fn readdirplus<'a>(
        &'a self,
        _req: Request,
        path: &'a OsStr,
        _fh: u64,
        offset: u64,
        _lock_owner: u64,
    ) -> fuse3::Result<
        ReplyDirectoryPlus<
            impl futures_util::stream::Stream<Item = fuse3::Result<DirectoryEntryPlus>> + Send + 'a,
        >,
    > {
        // 内核会启用 FUSE_DO_READDIRPLUS；不实现它会让 `read_dir` 直接
        // 拿到 ENOSYS（fuse3 的默认实现就是 ENOSYS）。
        let path = path_from_os(path)?;
        // `MountFs::readdir` 已经返回 `.` 与 `..`，这里不能再补一遍。
        let entries = self.fs.readdir(&path).await.map_err(io_error)?;
        let skip = usize::try_from(offset).unwrap_or(0);
        let mut out = Vec::with_capacity(entries.len());
        for (index, entry) in entries.into_iter().enumerate().skip(skip) {
            let child = match path.join(&entry.name.to_string_lossy()) {
                Ok(child) => child,
                Err(_) => continue,
            };
            let attr = match self.fs.getattr(&child).await {
                Ok(attr) => attr,
                Err(VfsError::NotFound(_)) => continue,
                Err(error) => return Err(io_error(error)),
            };
            out.push(Ok(DirectoryEntryPlus {
                // 路径桥会自己分配 inode，这里只需要属性。
                kind: kind_from_vfs(entry.kind),
                name: entry.name,
                offset: (index + 1) as i64,
                attr: attr_from_vfs(&attr),
                entry_ttl: TTL,
                attr_ttl: TTL,
            }));
        }
        Ok(ReplyDirectoryPlus {
            entries: stream::iter(out),
        })
    }

    async fn statfs(&self, _req: Request, _path: &OsStr) -> fuse3::Result<ReplyStatFs> {
        let stats = self.fs.statfs().await.map_err(io_error)?;
        Ok(ReplyStatFs {
            blocks: stats.blocks,
            bfree: stats.blocks_free,
            bavail: stats.blocks_free,
            files: 1,
            ffree: 1,
            bsize: stats.block_size,
            namelen: 255,
            frsize: stats.block_size,
        })
    }
}
