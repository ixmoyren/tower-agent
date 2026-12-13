//! `tower-agent-command` — 建立在 `tower-agent-vfs` 之上的两套“工具面”。
//!
//! 同一个资源抽象（[`Workspace`]）之上有两类消费者：
//!
//! 1. **沙箱命令面**（[`Command`] / [`Registry`] / [`Toolbox`]）：给 wasm guest 的
//!    `exec(name, args, opts)` 当宿主实现，命令集合是 coreutils 风格的
//!    `cat` / `grep` / `sed` / `find` / `ls` / `cp` / `mv` / …；
//! 2. **Agent 工具面**（[`agent`]）：给大模型调用的 `read` / `edit` / `write` /
//!    `grep` / `find` / `ls`，每个都是 [`tower_agent_runtime::AgentTool`]，并各自带一个
//!    静态插件声明。
//!
//! 两套面共享同一份底层语义（挂载、只读、配额、审计、路径锁、`truncate` 规则），
//! 所以「模型看到的文件」与「脚本看到的文件」不会漂移。
//!
//! # 设计约束
//!
//! 1. **只有一份实现来源**：本 crate 是工具与命令的唯一实现。不要再引入第二份 coreutils
//!    （例如内嵌 uutils 组件当命令层）——那会立刻产生两套 `cp`/`rm`/`sed` 语义，
//!    以及「工具面和命令面对同一路径行为不同」的漂移。`wasm/coreutils-wasm` 只保留为
//!    WASI VFS 的端到端测试夹具，不参与分发。
//! 2. **呈现层允许分化，语义层不允许**：`commands/` 与 `agent/` 里同名操作的代码**不合并**
//!    ——前者是 argv → stdout/退出码，后者是 JSON schema → 结构化结果 + 截断 + 图片等，
//!    两套输出契约本来就不同。要统一的是它们**调用的语义**（遍历、忽略规则、读写、
//!    挂载/配额/审计），不是把两个适配器塞进一个函数。新增命令/工具时，语义走
//!    `Workspace`，渲染各写各的。

mod commands;
mod error;
mod registry;
mod util;

/// Agent 工具面（`read`/`edit`/`write`/`grep`/`find`/`ls`）与静态插件声明。
pub mod agent;
/// 工具输出的截断规则（行数 + 字节双限制），两套工具面共用。
pub mod truncate;

pub use error::ToolError;
pub use registry::{Command, CommandContext, CommandOutput, Registry, Toolbox};

pub use agent::{
    DEFAULT_TOOL_NAMES, EditPlugin, EditTool, EditToolOptions, FindPlugin, FindTool, GrepPlugin,
    GrepTool, LsPlugin, LsTool, ReadPlugin, ReadTool, ToolNotFound, ToolRoute, WritePlugin,
    WriteTool, WriteToolOptions, builtin_plugins, builtin_plugins_with_workspace, create_edit_tool,
    create_edit_tool_with_queue, create_edit_tool_with_workspace, create_find_tool,
    create_find_tool_with_workspace, create_grep_tool, create_grep_tool_with_workspace,
    create_ls_tool, create_ls_tool_with_workspace, create_read_tool,
    create_read_tool_with_workspace, create_write_tool, create_write_tool_with_queue,
    create_write_tool_with_workspace,
};
pub use tower_agent_vfs::{VfsPath, Workspace};
pub use truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncatedBy, TruncationOptions, TruncationResult,
    format_size, truncate_head, truncate_line, truncate_tail,
};

/// 单次命令 stdout/stderr 的默认上限（8 MiB，与 WASI 管道一致）。
pub const DEFAULT_MAX_OUTPUT: usize = 8 * 1024 * 1024;

/// 默认的 `exec` 超时（与 codemode 的 `DEFAULT_COMMAND_TIMEOUT` 对齐）。
pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 内建命令名（按注册顺序无关的字典序）。
///
/// 沙箱把它当成「脚本可用的 `utils` 列表」暴露给 guest。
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
