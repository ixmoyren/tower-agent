//! 工作区到宿主程序的“执行根”。
//!
//! - 本地 Fs：直接给宿主目录；
//! - 非本地后端：由平台 mount 适配器提供挂载点。
//!
//! 当前 crate 先提供抽象的 [`MountFs`](crate::mount::MountFs) 与 OpenDAL 实现；
//! fuse3 / winfsp 适配器在对应 feature 下接入。

use std::path::{Path, PathBuf};

use crate::{VfsError, Workspace};

/// 宿主程序看到的执行根。
#[derive(Debug)]
pub enum ExecutionRoot {
    /// 本地 Fs 工作区，直接使用宿主目录。
    Direct(PathBuf),
    /// 挂载点（FUSE/WinFsp），由 `MountHandle` 持有生命周期。
    Mounted(crate::MountHandle),
}

impl ExecutionRoot {
    /// 宿主路径。
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Direct(path) => path,
            Self::Mounted(handle) => handle.mountpoint(),
        }
    }
}

impl Workspace {
    /// 为 wasmtime / monty / brush 选择执行根。
    ///
    /// 本地 Fs 直接返回 `Direct`；没有宿主根的后端需要平台挂载适配器。
    /// 在挂载适配器未接入前，这里明确报错，而不是静默回退 materializer。
    pub fn execution_root(&self) -> Result<ExecutionRoot, VfsError> {
        match self.host_root() {
            Some(root) => Ok(ExecutionRoot::Direct(root.to_path_buf())),
            None => Err(VfsError::Unsupported {
                operation: "execution_root".to_owned(),
                message: "workspace has no host root; use mount_execution_root() with the platform mount feature"
                    .to_owned(),
            }),
        }
    }

    /// Mount the workspace for host programs when it has no host root.
    ///
    /// Local Fs returns `Direct`; Memory/ObjectStore backends go through the
    /// platform adapter (`mount-unix` / `mount-windows`). The returned
    /// `ExecutionRoot` keeps the mount alive.
    pub async fn mount_execution_root(&self) -> Result<ExecutionRoot, VfsError> {
        if let Some(root) = self.host_root() {
            return Ok(ExecutionRoot::Direct(root.to_path_buf()));
        }

        #[cfg(all(feature = "mount-unix", unix))]
        {
            let handle = crate::mount_unix(
                self.clone(),
                crate::MountOptions::default(),
                None,
            )
            .await?;
            return Ok(ExecutionRoot::Mounted(handle));
        }

        #[cfg(all(feature = "mount-windows", windows))]
        {
            let handle = crate::mount_windows(
                self.clone(),
                crate::MountOptions::default(),
                None,
            )?;
            return Ok(ExecutionRoot::Mounted(handle));
        }

        #[allow(unreachable_code)]
        Err(VfsError::Unsupported {
            operation: "mount_execution_root".to_owned(),
            message: "no mount backend enabled (enable mount-unix or mount-windows)".to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_workspace_is_direct() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::local(dir.path()).unwrap();
        let root = workspace.execution_root().unwrap();
        assert!(matches!(root, ExecutionRoot::Direct(_)));
        assert_eq!(root.path(), dir.path().canonicalize().unwrap());
    }

    #[test]
    fn memory_workspace_requires_mount() {
        let workspace = Workspace::memory().unwrap();
        assert!(matches!(
            workspace.execution_root(),
            Err(VfsError::Unsupported { .. })
        ));
    }
}
