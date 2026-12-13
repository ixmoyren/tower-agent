//! 工具箱层面的错误（区别于命令自身的退出码 + stderr）。

use tower_agent_vfs::VfsError;

/// 工具箱错误。
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    /// 命令名不在注册表里。
    #[error("unknown command: {0}")]
    UnknownCommand(String),
    /// 命令名为空。
    #[error("empty command name")]
    EmptyCommand,
    /// 单次调用超时。
    #[error("command timed out")]
    Timeout,
    /// 工作区不可用（被禁用、已卸载等）。
    #[error("workspace: {0}")]
    Vfs(#[from] VfsError),
}
