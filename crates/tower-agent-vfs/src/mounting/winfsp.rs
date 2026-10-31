//! Windows WinFsp adapter for [`MountFs`](super::MountFs).

use std::{
    ffi::c_void,
    path::PathBuf,
    sync::{Arc, mpsc},
};

use winfsp::{
    U16CStr,
    filesystem::{
        DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo,
        WideNameInfo,
    },
    host::{CoarseGuard, FileSystemHost, VolumeParams},
    winfsp_init,
};

use super::{MountFileAttr, MountFs, MountHandle, MountOptions, OpenDalMountFs};
use crate::{VfsError, VfsKind, VfsPath};

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

/// Mount an OpenDAL workspace through WinFsp.
pub fn mount(
    workspace: crate::Workspace,
    options: MountOptions,
    mountpoint: Option<PathBuf>,
) -> Result<MountHandle, VfsError> {
    let (mountpoint, owned_mountpoint) = prepare_mountpoint(mountpoint)?;

    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let thread_mountpoint = mountpoint.clone();
    let fs = OpenDalMountFs::new(workspace, options);

    let join = std::thread::Builder::new()
        .name("tower-agent-winfsp".to_owned())
        .spawn(move || {
            let _init = match winfsp_init() {
                Ok(init) => init,
                Err(error) => {
                    let _ = ready_tx.send(Err(format!("winfsp init: {error}")));
                    return;
                }
            };
            let context = WinFspMountFs {
                fs,
                runtime: tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("winfsp runtime"),
            };
            let mut host: FileSystemHost<WinFspMountFs, CoarseGuard> =
                match FileSystemHost::new(VolumeParams::new(), context) {
                    Ok(host) => host,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return;
                    }
                };
            if let Err(error) = host.mount(&thread_mountpoint) {
                let _ = ready_tx.send(Err(error.to_string()));
                return;
            }
            if let Err(error) = host.start() {
                let _ = ready_tx.send(Err(error.to_string()));
                return;
            }
            let _ = ready_tx.send(Ok(()));
            let _ = stop_rx.recv();
            host.stop();
            host.unmount();
        })
        .map_err(|error| VfsError::Backend(format!("winfsp thread: {error}")))?;

    match ready_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            let _ = stop_tx.send(());
            let _ = join.join();
            if owned_mountpoint {
                let _ = std::fs::remove_dir(&mountpoint);
            }
            return Err(VfsError::Backend(format!("winfsp mount: {error}")));
        }
        Err(_) => {
            let _ = join.join();
            if owned_mountpoint {
                let _ = std::fs::remove_dir(&mountpoint);
            }
            return Err(VfsError::Backend("winfsp thread exited".to_owned()));
        }
    }

    let unmount_point = mountpoint.clone();
    Ok(MountHandle::new(mountpoint, move || {
        let _ = stop_tx.send(());
        let joined = join.join();
        if joined.is_ok() && owned_mountpoint {
            // 只清理库自己创建的目录；调用方传入的目录和卸载失败时的挂载点
            // 都不能递归删除（会穿透到工作区 / 删除用户数据）。
            let _ = std::fs::remove_dir(&unmount_point);
        } else if joined.is_err() {
            eprintln!("tower-agent-vfs: WinFsp 线程异常退出，保留挂载点 {unmount_point:?}");
        }
    }))
}

/// 显式 mountpoint 必须已存在；只有默认临时目录由库创建和清理。
fn prepare_mountpoint(mountpoint: Option<PathBuf>) -> Result<(PathBuf, bool), VfsError> {
    match mountpoint {
        Some(path) => {
            if !path.is_dir() {
                return Err(VfsError::Backend(format!(
                    "mountpoint {} is not a directory",
                    path.display()
                )));
            }
            Ok((path, false))
        }
        None => {
            let path = default_mountpoint();
            std::fs::create_dir_all(&path).map_err(|error| {
                VfsError::Backend(format!("mountpoint {}: {error}", path.display()))
            })?;
            Ok((path, true))
        }
    }
}

fn default_mountpoint() -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("tower-agent-winfsp-{}-{seq}", std::process::id()))
}

struct WinFspMountFs {
    fs: Arc<OpenDalMountFs>,
    runtime: tokio::runtime::Runtime,
}

struct WinFspFileContext {
    handle: Option<u64>,
    path: VfsPath,
}

impl WinFspMountFs {
    fn path(file_name: &U16CStr) -> Result<VfsPath, VfsError> {
        let name = file_name
            .to_string()
            .map_err(|_| VfsError::InvalidPath("non-UTF-16 WinFsp path".to_owned()))?;
        VfsPath::parse(&name)
    }

    fn attr(&self, path: &VfsPath) -> Result<MountFileAttr, VfsError> {
        self.runtime.block_on(self.fs.getattr(path))
    }
}

impl FileSystemContext for WinFspMountFs {
    type FileContext = WinFspFileContext;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        let path =
            Self::path(file_name).map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
        let attr = self
            .attr(&path)
            .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: if attr.kind == VfsKind::Directory {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                FILE_ATTRIBUTE_NORMAL
            },
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        granted_access: u32,
        _file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        let path =
            Self::path(file_name).map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
        let attr = self
            .attr(&path)
            .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
        let is_dir = attr.kind == VfsKind::Directory;
        let handle = if is_dir {
            None
        } else {
            let write = granted_access & 0x4000_0000 != 0 || granted_access & 0x0000_0002 != 0;
            Some(
                self.runtime
                    .block_on(self.fs.open(&path, true, write, false, false))
                    .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?,
            )
        };
        Ok(WinFspFileContext { handle, path })
    }

    fn close(&self, context: Self::FileContext) {
        if let Some(handle) = context.handle {
            let _ = self.runtime.block_on(self.fs.release(handle));
        }
    }

    fn create(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        _granted_access: u32,
        _file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        let path =
            Self::path(file_name).map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
        let handle = self
            .runtime
            .block_on(self.fs.open(&path, true, true, true, true))
            .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
        let attr = self
            .attr(&path)
            .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
        fill_file_info(&attr, file_info.as_mut());
        Ok(WinFspFileContext {
            handle: Some(handle),
            path,
        })
    }

    fn get_file_info(
        &self,
        context: &Self::FileContext,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let attr = self
            .attr(&context.path)
            .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
        fill_file_info(&attr, file_info);
        Ok(())
    }

    fn read(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        let Some(handle) = context.handle else {
            return Err(winfsp::FspError::NTSTATUS(0xC000_00A2u32 as i32));
        };
        let data = self
            .runtime
            .block_on(self.fs.read(handle, offset, buffer.len() as u32))
            .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_00A2u32 as i32))?;
        let len = data.len().min(buffer.len());
        buffer[..len].copy_from_slice(&data[..len]);
        Ok(len as u32)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        _write_to_eof: bool,
        _constrained_io: bool,
        _file_info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        let Some(handle) = context.handle else {
            return Err(winfsp::FspError::NTSTATUS(0xC000_00A2u32 as i32));
        };
        self.runtime
            .block_on(self.fs.write(handle, offset, buffer))
            .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_00A2u32 as i32))
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        _set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let attr = self
            .runtime
            .block_on(self.fs.set_len(&context.path, new_size))
            .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_00A2u32 as i32))?;
        fill_file_info(&attr, file_info);
        Ok(())
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        new_file_name: &U16CStr,
        _replace_if_exists: bool,
    ) -> winfsp::Result<()> {
        let to = Self::path(new_file_name)
            .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
        self.runtime
            .block_on(self.fs.rename(&context.path, &to))
            .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        let entries = self
            .runtime
            .block_on(self.fs.readdir(&context.path))
            .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
        let dir_buffer = DirBuffer::new();
        {
            let lock = dir_buffer
                .acquire(true, None)
                .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
            for entry in entries {
                let mut info = DirInfo::<255>::new();
                info.file_info_mut().file_attributes = if entry.kind == VfsKind::Directory {
                    FILE_ATTRIBUTE_DIRECTORY
                } else {
                    FILE_ATTRIBUTE_NORMAL
                };
                info.set_name(entry.name)
                    .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
                lock.write(&mut info)
                    .map_err(|_| winfsp::FspError::NTSTATUS(0xC000_0034u32 as i32))?;
            }
        }
        Ok(dir_buffer.read(marker, buffer))
    }

    fn get_volume_info(
        &self,
        out_volume_info: &mut winfsp::filesystem::VolumeInfo,
    ) -> winfsp::Result<()> {
        out_volume_info.total_size = 1 << 30;
        out_volume_info.free_size = 1 << 30;
        out_volume_info.set_volume_label("tower-agent");
        Ok(())
    }
}

fn fill_file_info(attr: &MountFileAttr, file_info: &mut FileInfo) {
    file_info.file_size = attr.len;
    file_info.allocation_size = attr.len;
    file_info.file_attributes = if attr.kind == VfsKind::Directory {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    let filetime = attr.mtime.unwrap_or(0) as u64 * 10_000_000 + 116_444_736_000_000_000;
    file_info.creation_time = filetime;
    file_info.last_access_time = filetime;
    file_info.last_write_time = filetime;
    file_info.change_time = filetime;
    file_info.index_number = 1;
    file_info.hard_links = 1;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an interactive WinFsp mount (not available in the build sandbox)"]
    fn winfsp_roundtrip() {
        let workspace = crate::Workspace::memory().expect("memory workspace");
        let handle = mount(workspace, MountOptions::default(), None).expect("winfsp mount");
        let path = handle.mountpoint().join("hello.txt");
        std::fs::write(&path, b"hello winfsp").expect("write through winfsp");
        assert_eq!(
            std::fs::read(&path).expect("read through winfsp"),
            b"hello winfsp"
        );
        drop(handle);
    }
}
