//! `tower-agent-sandbox` — 工作负载的沙箱边界。
//!
//! 三层能力放在同一个 crate：
//!
//! - **工作区 VFS**：`VfsPath`、`MountTable`、`Workspace`、后端（原生 `std::fs` /
//!   OpenDAL）、配额、审计、锁；
//! - **WASI 文件系统**（feature `wasi`）：把 `Workspace` 实现成 `wasi:filesystem`，
//!   guest 经标准 WASI 调用读写工作区；
//! - **wasmtime 沙箱**（feature `wasmtime`）：引擎、实例池、WASI 宿主状态、资源限制。
//!
//! 工具层只依赖 [`Workspace`]，不直接使用 `tokio::fs` 或 OpenDAL 类型。

mod backend;
mod backends;
mod error;
mod execution;
mod locks;
mod mount;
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
pub use path::VfsPath;
pub mod vfs {
    //! 工作区虚拟文件系统的公共 API。
    pub use crate::{
        AuditSink, Backend, BackendCapabilities, BackendEntry, BackendMetadata, ExecutionRoot,
        MaterializeOptions, MaterializeReport, MaterializedWorkspace, ModifyOutcome, Mount,
        MountMode, MountTable, Resolved, StdFsBackend, VfsAuditEvent, VfsEntry, VfsKind,
        VfsMetadata, VfsPath, Workspace, WorkspaceBuilder, WorkspaceCapabilities, WorkspaceId,
        WorkspaceQuota, WriteOptions,
    };
}

#[cfg(feature = "wasmtime")]
pub mod wasm;
#[cfg(feature = "wasi")]
pub mod wasi;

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
