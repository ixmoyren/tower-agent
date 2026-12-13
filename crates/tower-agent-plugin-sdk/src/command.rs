//! 命令集能力：`tower-agent-command` 的 SDK 出口。
//!
//! 和 [`crate::vfs`] 一样，这是给**插件作者**用的能力面：在进程内把一组合令
//! （`cat` / `grep` / `sed` / `cp` / `base64` / `sha256sum` / …）跑在自己的
//! `Workspace` 上，不经过 wasm guest、也不 spawn 进程。
//!
//! - 只在 `command` feature 下存在，而 `command = ["vfs", ...]`，所以
//!   **开了它必然同时有 `vfs`**；
//! - 命令只经 `Workspace` 访问文件，因此挂载、只读、配额、审计、路径锁一律生效；
//! - 工作区类型从 [`crate::vfs`] 取：
//!
//! ```ignore
//! use tower_agent_plugin_sdk::command::Toolbox;
//! use tower_agent_plugin_sdk::vfs::Workspace;
//!
//! let workspace = Workspace::local("/srv/workspace")?;
//! let toolbox = Toolbox::new(workspace);
//! let out = toolbox.exec("wc", &["-l".into(), "src/main.rs".into()], b"", None).await?;
//! ```
//!
//! 注意与 [`crate::tool`] 的区别：这里是 **argv → 字节流 + 退出码**（脚本/命令行视角）；
//! 给模型用的 `read`/`edit`/`grep`/… 是 `AgentTool`（JSON → `ToolResultStream`），
//! 在 `tower-agent-plugin-tools` 里。

pub use tower_agent_command::{
    Command, CommandContext, CommandOutput, DEFAULT_MAX_OUTPUT, DEFAULT_TIMEOUT, Registry,
    ToolError, Toolbox, builtin_names, command, coreutils,
};
