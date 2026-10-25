//! tower-agent 的前端无关 UI 后端。
//!
//! 本 crate 负责交互式前端中面向 agent 的那一半：
//!
//! - [`UiModel`] 将 [`AgentEvent`] 归约为 transcript 视图模型。
//! - [`AgentUi`] 应用事件、执行斜杠命令，并把编辑器文本转换为宿主动作
//!   （`submit`、`handled` 或 `quit`）。
//! - [`CommandHost`] 是由 CLI、GUI 或服务端宿主实现的轻量同步会话控制端口。
//! - [`AgentUi`] 同时实现 [`StaticPlugin`]，因此前端可以把同一状态归约器注册为
//!   tower-agent 插件。
//!
//! 本 crate 刻意不依赖渲染库。`tower-agent-tui` 消费它完成终端渲染；GUI 和 axum
//! 宿主可以直接用它获取快照，或将 [`UiModel`] 序列化为 JSON。

pub mod command;
pub mod controller;
pub mod model;

pub use command::{
    BUILTIN_SLASH_COMMANDS, CommandHost, SlashCommand, hotkeys, lookup, matching, menu,
};
pub use controller::{AgentUi, CommandOutcome, UiAction, execute_command};
pub use model::{Entry, EntryKind, ToolEntry, ToolResultView, UiModel, render_message};
pub use tower_agent_core::{
    AgentEvent, AgentMessage, AgentToolResult, Panel, PanelAnchor, StatusSegment, ToolRenderer,
    UiContribution, UiState, render_template,
};
pub use tower_agent_plugin_sdk::StaticPlugin;
pub use tower_agent_provider::{ContentBlock, JsonValue, Message, ToolResultMessage, UserContent};
pub use tower_agent_runtime::Subscription;
