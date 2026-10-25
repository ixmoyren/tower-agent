//! 插件 / 扩展体系宿主核心（M1：静态插件 + 注册表 + 解析）。
//!
//! 设计见 `docs/plugins.md`。这里的职责边界：
//!
//! - [`PluginManifest`] / [`PluginKind`] / [`CapabilityId`] 描述插件与能力；
//! - [`PluginRegistry`] 负责注册、同名覆盖（`静态 < 动态 < JIT`）、能力级覆盖、
//!   版本收敛（静态单实例；动态/JIT 按 major 多版本）、依赖图与环检测；
//! - [`StaticPlugin`] 是 M1 唯一有载荷的形态：编译进宿主，`install` 时把工具登记到
//!   [`PluginContext`]；
//! - 插件宿主只负责通用注册、解析、安装、生命周期与 extension slot，不内置任何领域能力；
//!   工具、Provider 等能力由 `tower-agent-plugin-sdk` 和对应插件 crate 提供；
//! - [`Lifecycle`] / [`PluginState`]：生命周期状态机与 in-flight 记账（第 7 节）；
//! - [`HostApi`] / [`PluginAccess`] / [`PermissionPolicy`]：宿主中介调用与运行时权限（第 8、12 节）。

#[cfg(feature = "dynamic")]
#[allow(unsafe_code)] // `libloading` 加载外部代码本质上需要 unsafe。
pub mod dynamic;
#[cfg(feature = "dynamic")]
mod dynamic_loader;
// 动态插件加载流程（目录扫描、dlopen、ABI 适配、工具包装）由本 crate 负责；
// 宿主只提供 HostDispatch 并注册返回的 DynamicPlugin。
mod error;
mod host;
pub mod layer;
mod lifecycle;
mod model;
mod permission;
mod registry;
mod static_plugin;

#[cfg(feature = "dynamic")]
pub use dynamic::{
    AbiBuffer, AbiCapability, AbiHostCall, AbiHostResult, AbiKind, AbiManifest, AbiNode,
    AbiToolCall, AbiToolDescriptor, AbiToolResult, AbiValue, AbiVersion, ArchivedAbiToolCall,
    ArchivedAbiToolResult, ArchivedAbiValue, HostDispatch, HostVTable, LoadedPlugin, PluginVTable,
};
#[cfg(feature = "dynamic")]
pub use dynamic_loader::{DynamicPlugin, load_dynamic_plugins, load_dynamic_plugins_into};
pub use error::PluginError;
pub use host::{HostApi, PluginAccess};
pub use layer::{
    AgentLayer, AgentLayerFn, EventHandler, EventHandlerFn, ToolLayer, ToolLayerFn, agent_layer,
    event_handler, tool_layer, tower_agent_layer, tower_tool_layer,
};
pub use lifecycle::{InflightGuard, Lifecycle, PluginState};
pub use model::{
    CapabilityId, CapabilityOverride, Dependency, Permission, PluginId, PluginKind, PluginManifest,
    ProvidedCapability, ToolDescriptor,
};
pub use permission::{PermissionDecision, PermissionPolicy, PermissionPrompter};
pub use registry::{
    Binding, PluginRegistry, PluginShutdownFailure, Resolution, ResolvedPlugin, ShadowedPlugin,
};
pub use static_plugin::{PluginContext, StaticPlugin};

/// 宿主 SDK/ABI 版本：静态插件清单默认使用它；major 不兼容即拒绝加载。
pub const HOST_ABI: semver::Version = semver::Version::new(0, 1, 0);
