//! 自定义 `wasi:filesystem` 实现：guest 的路径直接落到 [`tower_agent_vfs::Workspace`]。
//!
//! 这部分从 eryx-vfs 的设计移植并改为直接使用 `wasmtime` / `wasmtime-wasi`
//! 的绑定（不再依赖 `eryx-vfs` crate）：保留 `wasi:filesystem` 的 descriptor、
//! preopen、stream、错误码映射，存储后端换成 [`WorkspaceStorage`]。
//!
//! 适配器在标准 WASI linker 之后覆盖 `wasi:filesystem`，其余接口（clocks/
//! random/stdio/sockets）仍由 `wasmtime-wasi` 提供。

mod bindings;
mod error;
mod host;
mod linker;
mod perms;
mod storage;
mod streams;
mod wasi_impl;
mod workspace_storage;

mod runner;

pub use bindings::{DirPerms, FilePerms, VfsFilesystem};
pub use error::{VfsError, VfsResult};
pub use linker::{VfsView, add_vfs_to_linker};
pub use runner::{CommandResult, SandboxError, VfsCommandSandbox, VfsSandboxOptions};
pub use storage::{DirEntry, Metadata, VfsStorage};
pub use wasi_impl::{VfsCtx, VfsState};
pub use workspace_storage::{WorkspaceStorage, vfs_ctx};
