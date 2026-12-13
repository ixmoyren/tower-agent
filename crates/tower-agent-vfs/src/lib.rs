//! `tower-agent-vfs` — 工作区虚拟文件系统。
//!
//! 提供工作区语义：`VfsPath`、挂载表、后端（原生 `std::fs` / OpenDAL）、配额、
//! 审计、路径锁、执行根与 materializer。不依赖 sandbox / plugin / wasmtime，
//! 供工具、插件、CLI 与服务端共用。

mod backend;
mod capability;
mod backends;
mod error;
mod gitignore;
mod execution;
mod locks;
mod mount;
mod materialize;
mod path;
mod workspace;

pub use backend::{Backend, BackendCapabilities, BackendEntry, BackendMetadata, WriteOptions};
pub use capability::{
    DEFAULT_CHUNK_SIZE, MAX_CHUNK_SIZE, ScopedWorkspace, TempRoot, VfsLayout, VfsOpenOptions,
    VfsReader, VfsWriter, WorkspaceReader, WorkspaceWriter,
};
pub use backends::StdFsBackend;
#[cfg(feature = "opendal")]
pub use backends::OpenDalBackend;
pub use error::VfsError;
pub use gitignore::VfsIgnores;
pub use execution::ExecutionRoot;
pub use locks::CrossProcessGuard;
pub use materialize::{MaterializeOptions, MaterializeReport, MaterializedWorkspace};
pub use mount::{Mount, MountMode, MountTable, Resolved};
pub use path::VfsPath;
pub use workspace::{
    AuditSink, ModifyOutcome, VfsAuditEvent, VfsEntry, VfsKind, VfsMetadata, Workspace,
    WorkspaceBuilder, WorkspaceCapabilities, WorkspaceId, WorkspaceQuota,
};

/// 构造一个内存后端 [`opendal::Operator`]（`opendal` feature）。
#[cfg(feature = "opendal")]
#[must_use]
pub fn memory_operator() -> opendal::Operator {
    opendal::Operator::new(opendal::services::Memory::default())
        .expect("memory service always builds")
}
