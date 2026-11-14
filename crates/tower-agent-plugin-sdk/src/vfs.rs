//! 插件侧的 scoped vfs 能力。
//!
//! 插件不直接拿 `Workspace`/`Backend`，只拿到按作用域限制的
//! [`ScopedWorkspace`]；读写经过 VFS 的只读、配额、审计与包含性检查。
//! temp 通过 [`ScopedWorkspace::temp_root`] 获得，清理走 VFS 语义。

pub use tower_agent_vfs::{
    DEFAULT_CHUNK_SIZE, MAX_CHUNK_SIZE, ScopedWorkspace, TempRoot, VfsEntry, VfsError, VfsLayout,
    VfsMetadata, VfsOpenOptions, VfsPath, VfsReader, VfsWriter, WorkspaceQuota, WorkspaceReader,
    WorkspaceWriter,
};
