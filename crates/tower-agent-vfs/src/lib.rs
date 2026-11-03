//! `tower-agent-vfs` — 工作区虚拟文件系统。
//!
//! 本 crate 不实现存储引擎：底层是 [OpenDAL](https://opendal.apache.org/) 的
//! [`opendal::Operator`]。这里提供的是工作区语义：
//!
//! - [`VfsPath`]：与宿主无关的虚拟绝对路径；
//! - [`MountTable`]：把虚拟路径路由到不同的 OpenDAL `Operator`；
//! - [`Workspace`]：挂载、权限、能力查询与文件操作；
//! - [`Workspace::local`]：CLI 的默认后端（原生 `std::fs`）；
//! - [`Workspace::memory`]：测试 / axum 临时工作区（OpenDAL，`opendal` feature）。
//!
//! 工具层只依赖 [`Workspace`]，不直接使用 `tokio::fs` 或 OpenDAL 类型。

mod backend;
mod backends;
mod error;
mod execution;
mod locks;
mod mount;
mod mounting;
mod materialize;
mod path;
mod workspace;

pub use backend::{Backend, BackendCapabilities, BackendEntry, BackendMetadata, WriteOptions};
pub use locks::CrossProcessGuard;
pub use backends::StdFsBackend;
#[cfg(feature = "opendal")]
pub use backends::OpenDalBackend;
pub use error::VfsError;
pub use execution::ExecutionRoot;
pub use materialize::{MaterializeOptions, MaterializeReport, MaterializedWorkspace};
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
    AuditSink, ModifyOutcome, VfsAuditEvent, VfsEntry, VfsKind, VfsMetadata, Workspace,
    WorkspaceBuilder, WorkspaceCapabilities, WorkspaceId, WorkspaceQuota,
};

/// 构造一个内存后端 [`opendal::Operator`]（`opendal` feature）。
///
/// 主要用于自定义挂载或测试；普通场景直接用 [`Workspace::memory`]。
///
/// # Panics
///
/// 内存服务构建不会失败；这里保留 `expect` 以满足返回 `Operator` 的便捷签名。
#[cfg(feature = "opendal")]
#[must_use]
pub fn memory_operator() -> opendal::Operator {
    opendal::Operator::new(opendal::services::Memory::default())
        .expect("memory service always builds")
}
