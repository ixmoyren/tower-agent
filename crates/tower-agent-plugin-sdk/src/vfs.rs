//! 插件侧的 scoped vfs 能力。
//!
//! 普通插件应使用按作用域限制的 [`ScopedWorkspace`]；只有 shell / 存储桥等
//! 需要底层文件系统语义的受信任插件才使用 [`Workspace`] 与 [`MountMode`]。
//! temp 通过 [`ScopedWorkspace::temp_root`] 获得，清理走 VFS 语义。

pub use tower_agent_vfs::{
    DEFAULT_CHUNK_SIZE, MAX_CHUNK_SIZE, ExecutionRoot, MaterializeOptions, MaterializeReport,
    MountMode, ScopedWorkspace, TempRoot, VfsAuditEvent, VfsEntry, VfsError, VfsKind, VfsLayout,
    VfsIgnores, VfsMetadata, VfsOpenOptions, VfsPath, VfsReader, VfsWriter, Workspace,
    WorkspaceQuota,
    WorkspaceReader, WorkspaceWriter, WriteOptions,
};
