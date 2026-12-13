//! VFS 错误。

use thiserror::Error;

/// 工作区文件操作错误。
#[derive(Debug, Error)]
pub enum VfsError {
    /// 路径不合法（越根、含 NUL 等）。
    #[error("invalid virtual path: {0}")]
    InvalidPath(String),
    /// 文件或目录不存在。
    #[error("not found: {0}")]
    NotFound(String),
    /// 权限不足或只读挂载。
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    /// 挂载点是只读的。
    #[error("read-only mount: {0}")]
    ReadOnly(String),
    /// 条件写失败（ETag 不匹配 / 目标已存在）。
    #[error("condition not matched: {0}")]
    ConditionNotMatch(String),
    /// 期望目录，但路径是文件。
    #[error("not a directory: {0}")]
    NotADirectory(String),
    /// 期望文件，但路径是目录。
    #[error("is a directory: {0}")]
    IsADirectory(String),
    /// 路径下有仍在挂载的子挂载，不能整体删除。
    #[error("cannot remove `{0}`: it contains mounted subdirectories")]
    MountHasChildren(String),
    /// 目录非空，不能作为空目录删除。
    #[error("directory not empty: {0}")]
    DirectoryNotEmpty(String),
    /// 后端不支持该操作。
    #[error("unsupported operation `{operation}`: {message}")]
    Unsupported {
        /// 操作名。
        operation: String,
        /// 后端说明。
        message: String,
    },
    /// 等待路径锁超时（同一文件上的另一个修改迟迟不结束）。
    #[error("lock timeout: {0}")]
    LockTimeout(String),
    /// 工作区配额超限。
    #[error("workspace quota exceeded")]
    QuotaExceeded,
    /// 底层 OpenDAL / 服务错误。
    #[error("storage backend error: {0}")]
    Backend(String),
    /// 挂载表配置错误。
    #[error("invalid mount: {0}")]
    InvalidMount(String),
}

impl VfsError {
    /// POSIX `strerror` 风格的文案。
    ///
    /// 命令面（`ls`/`cp` 失败）与工具面（模型看到的错误）共用这一份映射，
    /// 避免同一个错误在两边出现两套说法。
    #[must_use]
    pub fn strerror(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "No such file or directory",
            Self::PermissionDenied(_) | Self::ReadOnly(_) => "Permission denied",
            Self::IsADirectory(_) => "Is a directory",
            Self::NotADirectory(_) => "Not a directory",
            Self::DirectoryNotEmpty(_) => "Directory not empty",
            Self::QuotaExceeded => "No space left on device",
            Self::InvalidPath(_) | Self::InvalidMount(_) => "Invalid argument",
            Self::ConditionNotMatch(_) => "Resource changed",
            Self::LockTimeout(_) => "Resource temporarily unavailable",
            Self::MountHasChildren(_) => "Device or resource busy",
            Self::Unsupported { .. } => "Operation not supported",
            Self::Backend(_) => "Input/output error",
        }
    }
}
