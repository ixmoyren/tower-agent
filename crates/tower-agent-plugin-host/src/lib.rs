//! 可嵌入的宿主能力中心。
//!
//! 这个 crate 是静态 / 动态 / JIT 三类插件在**宿主侧**的唯一聚合点：
//!
//! - [`Host`]：插件注册表、工具目录、`HostApi`、UI 状态、exec 路由、权限、Hook 与 KV；
//! - [`HostCall`]：插件回调宿主的通用协议（沙箱与动态库共用）；
//! - 动态库（`cdylib`）加载与同步回调桥；
//! - [`Host::shutdown`]：按依赖逆序关闭全部插件。
//!
//! 具体解释器（`tower-agent-plugin-monty` / `tower-agent-plugin-rquickjs`）只做执行，
//! 通过 [`Host`] 暴露的能力面回调宿主；CLI、axum 以及任何 tower 宿主共享同一份实现。
//!
//! ```no_run
//! use tower_agent_plugin_host::{Host, HostCall};
//!
//! # async fn demo() {
//! let host = Host::new(tower_agent_core::UiState::new(), tower_agent_plugin::PluginRegistry::new());
//! let result = host
//!     .dispatch(HostCall {
//!         function: "tool_list".into(),
//!         args: Vec::new(),
//!         kwargs: Default::default(),
//!         setup: false,
//!         plugin: "demo".into(),
//!     })
//!     .await;
//! assert!(result.is_ok());
//! # }
//! ```

#[cfg(feature = "dynamic")]
mod bridge;
mod host;

pub use host::{Host, HostCall, ShadowedTool, config_plugin_dir};
