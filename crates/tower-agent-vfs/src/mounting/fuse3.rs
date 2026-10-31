//! Unix FUSE3 adapter for [`MountFs`](super::MountFs).

use std::{
    ffi::{OsStr, OsString},
    num::NonZeroU32,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use fuse3::{
    FileType, MountOptions as FuseMountOptions,
    path::{
        PathFilesystem, Request, Session,
        reply::{
            DirectoryEntry, FileAttr, ReplyAttr, ReplyCreated, ReplyData, ReplyDirectory,
            ReplyEntry, ReplyInit, ReplyOpen, ReplyStatFs, ReplyWrite, SetAttr,
        },
    },
};
use futures_util::stream;

use super::{MountDirEntry, MountFileAttr, MountFs, MountHandle, MountOptions, OpenDalMountFs};
use crate::{VfsError, VfsKind, VfsPath};

const TTL: Duration = Duration::from_secs(1);
const MAX_WRITE: u32 = 128 * 1024;

/// Mount an OpenDAL workspace through FUSE3.
pub async fn mount(
    workspace: crate::Workspace,
    options: MountOptions,
    mountpoint: Option<PathBuf>,
) -> Result<MountHandle, VfsError> {
    let mountpoint = mountpoint.unwrap_or_else(default_mountpoint);
    std::fs::create_dir_all(&mountpoint)
        .map_err(|error| VfsError::Backend(format!("mountpoint: {error}")))?;

    let fs = OpenDalMountFs::new(workspace, options.clone());
    let adapter = Fuse3Adapter { fs };
    let mut fuse_options = FuseMountOptions::default();
    fuse_options.fs_name("tower-agent-vfs");
    fuse_options.read_only(options.read_only);

    let handle = Session::new(fuse_options)
        .mount(adapter, &mountpoint)
        .await
        .map_err(|error| VfsError::Backend(format!("fuse mount: {error}")))?;

    let task_mountpoint = mountpoint.clone();
    tokio::spawn(async move {
        let _ = handle.await;
        let _ = task_mountpoint;
    });

    let unmount_point = mountpoint.clone();
    Ok(MountHandle::new(mountpoint, move || {
        let _ = std::process::Command::new("fusermount3")
            .arg("-u")
            .arg(&unmount_point)
            .status();
        let _ = std::fs::remove_dir_all(&unmount_point);
    }))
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
    VfsPath::parse(&path.to_string_lossy()).map_err(|_| libc::ENOENT.into())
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
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
        rdev: 0,
        #[cfg(target_os = "macos")]
        flags: 0,
        blksize: 4096,
    }
}

fn io_error(error: VfsError) -> fuse3::Errno {
    match error {
        VfsError::NotFound(_) => libc::ENOENT.into(),
        VfsError::PermissionDenied(_) | VfsError::ReadOnly(_) => libc::EACCES.into(),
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
        let parent = path_from_os(parent)?;
        let path = parent.join(&name.to_string_lossy())?;
        let attr = self.fs.mkdir(&path).await.map_err(io_error)?;
        Ok(ReplyEntry {
            ttl: TTL,
            attr: attr_from_vfs(&attr),
        })
    }

    async fn unlink(&self, _req: Request, parent: &OsStr, name: &OsStr) -> fuse3::Result<()> {
        let path = path_from_os(parent)?.join(&name.to_string_lossy())?;
        self.fs.unlink(&path).await.map_err(io_error)
    }

    async fn rmdir(&self, _req: Request, parent: &OsStr, name: &OsStr) -> fuse3::Result<()> {
        let path = path_from_os(parent)?.join(&name.to_string_lossy())?;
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
        let from = path_from_os(origin_parent)?.join(&origin_name.to_string_lossy())?;
        let to = path_from_os(parent)?.join(&name.to_string_lossy())?;
        self.fs.rename(&from, &to).await.map_err(io_error)
    }

    async fn open(&self, _req: Request, path: &OsStr, flags: u32) -> fuse3::Result<ReplyOpen> {
        let path = path_from_os(path)?;
        let read = flags & (libc::O_ACCMODE as u32) != libc::O_WRONLY as u32;
        let write = flags & (libc::O_ACCMODE as u32) != libc::O_RDONLY as u32;
        let truncate = flags & (libc::O_TRUNC as u32) != 0;
        let fh = self
            .fs
            .open(&path, read, write, truncate)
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
        flags: u32,
    ) -> fuse3::Result<ReplyCreated> {
        let parent = path_from_os(parent)?;
        let path = parent.join(&name.to_string_lossy())?;
        let fh = self
            .fs
            .open(&path, true, true, true)
            .await
            .map_err(io_error)?;
        let attr = self.fs.getattr(&path).await.map_err(io_error)?;
        Ok(ReplyCreated {
            ttl: TTL,
            attr: attr_from_vfs(&attr),
            generation: 0,
            fh,
            flags,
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
        Ok(ReplyData { data })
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
