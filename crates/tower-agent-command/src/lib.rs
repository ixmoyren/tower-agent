//! `tower-agent-command` — VFS 之上的**命令面**（沙箱 `exec` 的宿主实现）。
//!
//! 定位：给「脚本 / 命令行」用。输入是 argv，输出是字节流 + 退出码，语义是 POSIX 的。
//! 与之并列的 **agent 工具面**（`read`/`edit`/`write`/`grep`/`find`/`ls`，输入是 JSON、
//! 输出是 `ToolResultStream`）在 `tower-agent-plugin-tools`——两者**互不依赖**，
//! 只共享 `tower-agent-vfs` 的 `Workspace` 语义（挂载、只读、配额、审计、路径锁）
//! 和 `tower-agent-plugin-sdk` 的 `truncate` 规则。
//!
//! # 设计约束
//!
//! 1. **只有一份命令实现**：本 crate 是沙箱可见命令的唯一来源。不要再引入第二份
//!    coreutils（例如内嵌 uutils 组件当命令层）——那会立刻产生两套 `cp`/`rm`/`sed`
//!    语义。`wasm/coreutils-wasm` 只保留为 WASI VFS 的端到端测试夹具，不参与分发。
//! 2. **命令集是可增补的子集**：目前 48 个，覆盖 agent 脚本里真正用到的部分（文本、检索、
//!    路径、校验和、编码、算术）。缺命令就按「一个 `impl Command` + `commands/mod.rs` 一行
//!    注册」补，不要为了某个边界语义去引入第二套实现。
//! 3. **只依赖 `tower-agent-vfs`**：本 crate 不认识 agent 栈（runtime / plugin / provider），
//!    所以 `tower-agent-sandbox`（它依赖本 crate 分发 `exec`）不会被迫拖进 agent 依赖。
//! 4. **呈现层分化是有意的**：`grep` / `find` / `ls` / 读文件在命令面和工具面各有一份适配器，
//!    因为两个输出契约不同（argv→stdout vs JSON→结构化结果 + 截断）。要统一的是它们
//!    调用的 `Workspace` 语义，不是把两个适配器塞进一个函数。

mod commands;
mod error;
mod registry;
mod util;

pub use error::ToolError;
pub use registry::{Command, CommandContext, CommandOutput, Registry, Toolbox};

/// 单次命令 stdout/stderr 的默认上限（8 MiB，与 WASI 管道一致）。
pub const DEFAULT_MAX_OUTPUT: usize = 8 * 1024 * 1024;

/// 默认的 `exec` 超时（与 codemode 的 `DEFAULT_COMMAND_TIMEOUT` 对齐）。
pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 内建命令名（字典序）。
///
/// 沙箱把它当成「脚本可用的 `utils` 列表」暴露给 guest，所以**它就是实际分发能力**。
#[must_use]
pub fn builtin_names() -> &'static [&'static str] {
    commands::names()
}

/// 全部内建命令的默认注册表。
#[must_use]
pub fn coreutils() -> Registry {
    commands::registry()
}

/// 按名字取一个内建命令（用于组装子集注册表，见 [`Toolbox::with_registry`]）。
#[must_use]
pub fn command(name: &str) -> Option<std::sync::Arc<dyn Command>> {
    commands::registry().shared(name)
}

/// 工作区类型再导出，方便只依赖本 crate 的调用方（如 `tower-agent-sandbox`）。
pub use tower_agent_vfs::{VfsPath, Workspace};
