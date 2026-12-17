//! `tower-agent` — 面向使用者的门面 crate。
//!
//! 按层再导出，方便 `use tower_agent::{core, runtime, provider, tools, plugins};`：
//!
//! - [`core`]：契约与类型（`AgentRequest` / `AgentResponse` / `AgentEventStream`、消息/事件、
//!   工具边界、钩子层、typed 工具注册）；
//! - [`runtime`]：有状态运行时（`Agent`、编排循环、事件总线）；
//! - [`provider`]：provider Services 与 Models 路由；
//! - [`tools`]：七个内置工具插件（read / edit / write / grep / find / ls / command）；
//! - [`mcp`]：静态内置 MCP client 插件（feature `mcp`）；
//! - [`plugins`]：插件宿主（静态 / 动态 / 热重载）；`plugin_sdk` 再导出作者 SDK；
//!   `ui` feature 打开前端无关的 `tower-agent-plugin-ui` 会话插件。
//!
//! tower-native：`runtime::Agent` 实现 `core::AgentServiceExt`/`Service<AgentRequest>`，
//! 可 `.layer()` 组合或 `.boxed_agent()` 后交给 axum/tonic 等宿主。

pub use tower_agent_command as command;
pub use tower_agent_core as core;
pub use tower_agent_plugin as plugin;
pub use tower_agent_plugin_providers as providers;
pub use tower_agent_plugin_tools as tools;
pub use tower_agent_provider as provider;
pub use tower_agent_runtime as runtime;
pub use tower_agent_sandbox as sandbox;
pub use tower_agent_vfs as vfs;

pub mod assembly;

#[cfg(feature = "observability")]
pub use tower_agent_observability as observability;
#[cfg(feature = "mcp")]
pub use tower_agent_plugin_mcp as mcp;
#[cfg(feature = "monty")]
pub use tower_agent_plugin_monty as monty;
#[cfg(feature = "rquickjs")]
pub use tower_agent_plugin_rquickjs as rquickjs;
#[cfg(any(feature = "storage-turso", feature = "codemode", feature = "jit"))]
pub use tower_agent_plugin_sdk as plugin_sdk;
#[cfg(feature = "storage-turso")]
pub use tower_agent_plugin_turso as turso;
#[cfg(feature = "ui")]
pub use tower_agent_plugin_ui as ui;
#[cfg(feature = "protocol")]
pub use tower_agent_protocol as protocol;

pub use tower_agent_core::{
    AfterToolResultLayer, AgentError, AgentEvent, AgentEventStream, AgentMessage, AgentRequest,
    AgentResponse, AgentServiceExt, AgentTool, AgentToolResult, BeforeToolCallLayer,
    BoxAgentService, BoxError, BoxToolService, SessionStore, ToolCallDecision, ToolCallRequest,
    ToolRegistration, ToolResultStream,
};
pub use tower_agent_plugin_host::{Host, HostCall, ShadowedTool};
pub use tower_agent_runtime::{
    Agent, AgentOptions, AgentPool, AgentService, AgentState, AgentStreamService, EventBus,
    MemorySessionStore, QueueMode, ShutdownCoordinator, ShutdownGuard, ShutdownHook,
    ShutdownOptions, ShutdownReport, ShutdownState,
};
