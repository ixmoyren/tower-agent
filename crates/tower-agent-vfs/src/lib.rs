//! `tower-agent-vfs` — 工作区虚拟文件系统。
//!
//! 本 crate 不实现存储引擎：底层是 [OpenDAL](https://opendal.apache.org/) 的
//! [`opendal::Operator`]。这里提供的是工作区语义：
//!
//! - [`VfsPath`]：与宿主无关的虚拟绝对路径；
//! - [`MountTable`]：把虚拟路径路由到不同的 OpenDAL `Operator`；
//! - [`Workspace`]：挂载、权限、能力查询与文件操作；
//! - [`Workspace::local`]：CLI 的默认后端（OpenDAL `services::Fs`，root = cwd）；
//! - [`Workspace::memory`]：测试 / axum 临时工作区。
//!
//! 工具层只依赖 [`Workspace`]，不直接使用 `tokio::fs` 或 OpenDAL 类型。

mod error;
mod execution;
mod mount;
mod mounting;
mod path;
mod workspace;

pub use error::VfsError;
pub use execution::ExecutionRoot;
pub use mount::{Mount, MountMode, MountTable, Resolved};
#[cfg(all(feature = "mount-unix", unix))]
pub use mounting::mount_unix;
#[cfg(all(feature = "mount-windows", windows))]
pub use mounting::mount_windows;
pub use mounting::{
    MountDirEntry, MountFileAttr, MountFs, MountHandle, MountOptions, MountStatFs, OpenDalMountFs,
};
pub use path::VfsPath;
pub use workspace::{
    VfsEntry, VfsKind, VfsMetadata, Workspace, WorkspaceBuilder, WorkspaceCapabilities,
    WorkspaceId, WorkspaceQuota, WriteOptions,
};
