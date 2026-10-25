//! 兼容性再导出：视图模型现在归 `tower-agent-plugin-ui` 所有。

pub use tower_agent_plugin_ui::render_message;
pub use tower_agent_plugin_ui::{Entry, EntryKind, ToolEntry, ToolResultView, UiModel};

/// 共享 UI 模型的向后兼容终端名称。
pub use tower_agent_plugin_ui::UiModel as TuiState;
