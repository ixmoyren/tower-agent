//! 把 Turso 的同步 `IO`/`File` 接口桥接到 `tower-agent-vfs::Workspace`。
//!
//! Turso 的 VFS 是同步接口；`Workspace` 是异步接口。这里用一个专属的
//! 单线程 runtime 承载 VFS 操作，Turso 调用线程通过 channel 阻塞等待结果，
//! 因此不会在 Tokio runtime 内嵌套 `block_on`。

use std::sync::{Arc, mpsc};

use tower_agent_plugin_sdk::vfs::{
    ScopedWorkspace, VfsError, VfsOpenOptions, VfsPath, VfsWriter as _,
};
use turso::core::{
    Buffer, Clock, Completion, File, IO, LimboError, MonotonicInstant, OpenFlags, WallClockInstant,
    io::FileSyncType,
};

/// Turso 数据库文件所在的 VFS 视图。
pub struct TursoVfs {
    root: VfsPath,
    bridge: Bridge,
}

impl TursoVfs {
    /// 在 `workspace` 的 `root` 目录下提供 Turso 文件。
    pub fn new(workspace: ScopedWorkspace, root: VfsPath) -> Self {
        Self {
            bridge: Bridge::spawn(workspace),
            root,
        }
    }

    fn map(&self, path: &str) -> Result<VfsPath, LimboError> {
        let relative = path.trim_start_matches('/');
        self.root
            .join(relative)
            .map_err(|error| LimboError::InternalError(error.to_string()))
    }
}

impl Clock for TursoVfs {
    fn current_time_monotonic(&self) -> MonotonicInstant {
        MonotonicInstant::now()
    }

    fn current_time_wall_clock(&self) -> WallClockInstant {
        WallClockInstant::now()
    }
}

impl IO for TursoVfs {
    fn open_file(&self, path: &str, flags: OpenFlags, _direct: bool) -> turso::core::Result<Arc<dyn File>> {
        let path = self.map(path)?;
        self.bridge
            .open(path.clone(), flags.contains(OpenFlags::Create))
            .map_err(LimboError::InternalError)?;
        Ok(Arc::new(TursoFile {
            bridge: self.bridge.clone(),
            path,
        }))
    }

    fn remove_file(&self, path: &str) -> turso::core::Result<()> {
        let path = self.map(path)?;
        self.bridge
            .remove(path)
            .map_err(LimboError::InternalError)
    }
}

/// 一个映射到 VFS 路径的 Turso 文件。
struct TursoFile {
    bridge: Bridge,
    path: VfsPath,
}

impl File for TursoFile {
    fn lock_file(&self, _exclusive: bool) -> turso::core::Result<()> {
        Ok(())
    }

    fn unlock_file(&self) -> turso::core::Result<()> {
        Ok(())
    }

    fn pread(&self, pos: u64, c: Completion) -> turso::core::Result<Completion> {
        let read = c.as_read();
        let len = read.buf().len();
        match self.bridge.read(self.path.clone(), pos, len) {
            Ok(data) => {
                let target = read.buf().as_mut_slice();
                target[..data.len()].copy_from_slice(&data);
                c.complete(data.len() as i32);
            }
            Err(_) => c.abort(),
        }
        Ok(c)
    }

    fn pwrite(&self, pos: u64, buffer: Arc<Buffer>, c: Completion) -> turso::core::Result<Completion> {
        let data = buffer.as_slice().to_vec();
        match self.bridge.write(self.path.clone(), pos, data) {
            Ok(written) => c.complete(written as i32),
            Err(_) => c.abort(),
        }
        Ok(c)
    }

    fn sync(&self, c: Completion, _sync_type: FileSyncType) -> turso::core::Result<Completion> {
        c.complete(0);
        Ok(c)
    }

    fn size(&self) -> turso::core::Result<u64> {
        self.bridge
            .size(self.path.clone())
            .map_err(LimboError::InternalError)
    }

    fn truncate(&self, len: u64, c: Completion) -> turso::core::Result<Completion> {
        match self.bridge.truncate(self.path.clone(), len) {
            Ok(()) => c.complete(0),
            Err(_) => c.abort(),
        }
        Ok(c)
    }
}

/// 跨线程执行 Workspace future 的桥。
#[derive(Clone)]
struct Bridge {
    jobs: mpsc::Sender<Job>,
}

enum Job {
    Open {
        path: VfsPath,
        create: bool,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Read {
        path: VfsPath,
        offset: u64,
        len: usize,
        reply: mpsc::Sender<Result<Vec<u8>, String>>,
    },
    Write {
        path: VfsPath,
        offset: u64,
        data: Vec<u8>,
        reply: mpsc::Sender<Result<usize, String>>,
    },
    Size {
        path: VfsPath,
        reply: mpsc::Sender<Result<u64, String>>,
    },
    Truncate {
        path: VfsPath,
        len: u64,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Remove {
        path: VfsPath,
        reply: mpsc::Sender<Result<(), String>>,
    },
}

impl Bridge {
    fn spawn(workspace: ScopedWorkspace) -> Self {
        let (jobs, receiver) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("tower-agent-turso-vfs".to_owned())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                while let Ok(job) = receiver.recv() {
                    runtime.block_on(run_job(&workspace, job));
                }
            })
            .expect("spawn turso vfs worker");
        Self { jobs }
    }

    fn open(&self, path: VfsPath, create: bool) -> Result<(), String> {
        let (reply, result) = mpsc::channel();
        self.send(Job::Open {
            path,
            create,
            reply,
        })?;
        recv(result)
    }

    fn read(&self, path: VfsPath, offset: u64, len: usize) -> Result<Vec<u8>, String> {
        let (reply, result) = mpsc::channel();
        self.send(Job::Read {
            path,
            offset,
            len,
            reply,
        })?;
        recv(result)
    }

    fn write(&self, path: VfsPath, offset: u64, data: Vec<u8>) -> Result<usize, String> {
        let (reply, result) = mpsc::channel();
        self.send(Job::Write {
            path,
            offset,
            data,
            reply,
        })?;
        recv(result)
    }

    fn size(&self, path: VfsPath) -> Result<u64, String> {
        let (reply, result) = mpsc::channel();
        self.send(Job::Size { path, reply })?;
        recv(result)
    }

    fn truncate(&self, path: VfsPath, len: u64) -> Result<(), String> {
        let (reply, result) = mpsc::channel();
        self.send(Job::Truncate { path, len, reply })?;
        recv(result)
    }

    fn remove(&self, path: VfsPath) -> Result<(), String> {
        let (reply, result) = mpsc::channel();
        self.send(Job::Remove { path, reply })?;
        recv(result)
    }

    fn send(&self, job: Job) -> Result<(), String> {
        self.jobs
            .send(job)
            .map_err(|_| "turso vfs worker stopped".to_owned())
    }
}

fn recv<T>(receiver: mpsc::Receiver<Result<T, String>>) -> Result<T, String> {
    receiver
        .recv()
        .map_err(|_| "turso vfs worker stopped".to_owned())?
}

async fn run_job(workspace: &ScopedWorkspace, job: Job) {
    match job {
        Job::Open { path, create, reply } => {
            let result = async {
                match workspace.stat(path.as_str()).await {
                    Ok(_) => Ok(()),
                    Err(VfsError::NotFound(_)) if create => {
                        if let Some(parent) = path.parent().filter(|parent| !parent.is_root()) {
                            workspace
                                .create_dir(parent.as_str())
                                .await
                                .map_err(|error| error.to_string())?;
                        }
                        let mut writer = workspace
                            .open_write(path.as_str(), VfsOpenOptions::create_truncate())
                            .await
                            .map_err(|error| error.to_string())?;
                        writer.close().await.map_err(|error| error.to_string())
                    }
                    Err(VfsError::NotFound(_)) => {
                        Err(format!("{}: not found", path.as_str()))
                    }
                    Err(error) => Err(error.to_string()),
                }
            }
            .await;
            let _ = reply.send(result);
        }
        Job::Read {
            path,
            offset,
            len,
            reply,
        } => {
            let result = match workspace
                .read_range(path.as_str(), offset, offset.saturating_add(len as u64))
                .await
            {
                Ok(data) => Ok(data),
                Err(VfsError::NotFound(_)) => Ok(Vec::new()),
                Err(error) => Err(error.to_string()),
            };
            let _ = reply.send(result);
        }
        Job::Write {
            path,
            offset,
            data,
            reply,
        } => {
            let len = data.len();
            let result = workspace
                .write_at(path.as_str(), offset, &data)
                .await
                .map_err(|error| error.to_string())
                .map(|()| len);
            let _ = reply.send(result);
        }
        Job::Size { path, reply } => {
            let result = match workspace.stat(path.as_str()).await {
                Ok(metadata) => Ok(metadata.len),
                Err(VfsError::NotFound(_)) => Ok(0),
                Err(error) => Err(error.to_string()),
            };
            let _ = reply.send(result);
        }
        Job::Truncate { path, len, reply } => {
            let result = async {
                if matches!(workspace.stat(path.as_str()).await, Err(VfsError::NotFound(_))) {
                    if let Some(parent) = path.parent().filter(|parent| !parent.is_root()) {
                        workspace
                            .create_dir(parent.as_str())
                            .await
                            .map_err(|error| error.to_string())?;
                    }
                    let mut writer = workspace
                        .open_write(path.as_str(), VfsOpenOptions::create_truncate())
                        .await
                        .map_err(|error| error.to_string())?;
                    writer.close().await.map_err(|error| error.to_string())?;
                }
                workspace
                    .set_len(path.as_str(), len)
                    .await
                    .map_err(|error| error.to_string())
            }
            .await;
            let _ = reply.send(result);
        }
        Job::Remove { path, reply } => {
            let result = match workspace.remove(path.as_str(), false).await {
                Ok(()) | Err(VfsError::NotFound(_)) => Ok(()),
                Err(error) => Err(error.to_string()),
            };
            let _ = reply.send(result);
        }
    }
}
