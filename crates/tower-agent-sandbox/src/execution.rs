//! 工作区到宿主程序的“执行根”。
//!
//! - 本地单根 Fs：直接给宿主目录（`Direct`）；
//! - 其他情况：物化到临时目录（`Materialized`）。
//!
//! 不提供 FUSE/WinFsp 视图；需要宿主路径的执行器要么接受 `Direct`，要么使用
//! [`Workspace::materialize_execution_root`]（或直接走 WASI VFS）。

use std::path::{Path, PathBuf};

use crate::{MaterializeOptions, MaterializedWorkspace, VfsError, Workspace};

/// 宿主程序看到的执行根。
#[derive(Debug)]
pub enum ExecutionRoot {
    /// 本地 Fs 工作区，直接使用宿主目录。
    Direct(PathBuf),
    /// 物化到临时目录的只读/可写副本，Drop 时清理。
    Materialized(MaterializedWorkspace),
}

impl ExecutionRoot {
    /// 宿主路径。
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Direct(path) => path,
            Self::Materialized(materialized) => materialized.path(),
        }
    }
}

impl Workspace {
    /// 只有在“单根挂载、根可写、根挂载的 host root 与工作区一致”时，
    /// 才能把宿主目录直接交给 shell / monty。
    ///
    /// 额外挂载、只读根挂载、或 `host_root` 是 builder 手工标注的假本地工作区
    /// 都会返回 `None`，由调用方选择 mount/materializer，避免执行器看到与
    /// `Workspace` 不一致的文件树。
    fn direct_execution_root(&self) -> Result<Option<PathBuf>, VfsError> {
        let Some(root) = self.host_root() else {
            return Ok(None);
        };
        if self.mount_count()? != 1 {
            return Ok(None);
        }
        let mount = self.root_mount()?;
        if !mount.mode().writable() || mount.host_root() != Some(root) {
            return Ok(None);
        }
        Ok(Some(root.to_path_buf()))
    }

    /// 为只认宿主路径的执行器选择执行根。
    ///
    /// 只有安全的本地单根工作区直接返回 `Direct`；其他情况明确报错，要求
    /// 调用方使用 [`Workspace::materialize_execution_root`]（或走 WASI VFS），
    /// 而不是静默回退到宿主目录。
    pub fn execution_root(&self) -> Result<ExecutionRoot, VfsError> {
        if let Some(root) = self.direct_execution_root()? {
            return Ok(ExecutionRoot::Direct(root));
        }
        let message = if self.host_root().is_some() {
            "workspace cannot expose its host root directly (extra mounts, read-only root, or unverified host root); use materialize_execution_root()"
        } else {
            "workspace has no host root; use materialize_execution_root()"
        };
        Err(VfsError::Unsupported {
            operation: "execution_root".to_owned(),
            message: message.to_owned(),
        })
    }

    /// 物化执行根：不依赖 FUSE/WinFsp，任何平台都可用。
    ///
    /// 安全本地工作区仍然直接返回 `Direct`；其余工作区导出到临时目录。
    /// 需要把改动写回时，对 [`ExecutionRoot::Materialized`] 调用
    /// [`MaterializedWorkspace::flush_back`]。
    pub async fn materialize_execution_root(
        &self,
        options: MaterializeOptions,
    ) -> Result<ExecutionRoot, VfsError> {
        if let Some(root) = self.direct_execution_root()? {
            return Ok(ExecutionRoot::Direct(root));
        }
        Ok(ExecutionRoot::Materialized(self.materialize(options).await?))
    }
}
