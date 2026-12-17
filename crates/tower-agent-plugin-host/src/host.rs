//! 宿主能力中心：静态 / 动态 / JIT 三类插件共享的注册表、工具目录、UI、exec 路由、
//! 权限、Hook 与 KV 状态。
//!
//! 具体解释器（monty / rquickjs）只做**执行**，通过 [`Host`] 暴露的能力面回调宿主；
//! CLI、axum 以及任何 tower 宿主共享同一份实现，不再各自维护 `ModManager` 式的聚合器。

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(feature = "dynamic")]
use std::path::Path;

use futures_util::StreamExt as _;
use tracing::Instrument as _;
use semver::Version;
use serde_json::{Value, json};
use tower_agent_core::{
    AgentTool, AgentToolResult, Panel, PanelAnchor, StatusSegment, ToolRenderer, UiState,
};
use tower_agent_plugin::{
    AgentLayer, CapabilityId, HostApi, Permission, PermissionPolicy, PluginContext, PluginError,
    PluginId, PluginKind, PluginRegistry, PluginShutdownFailure, ShadowedPlugin, StaticPlugin,
};
use tower_agent_plugin_sdk::codemode::{
    Capability, CapabilityError, CapabilitySurface, ExecOptions, ScriptHookRegistry,
    ScriptPermissions,
};
use tower_agent_provider::{Arguments, ContentBlock, ToolCall};
use tower_agent_runtime::{BoxAgentService, ShutdownHook, ToolCallRequest};
use tower_agent_plugin_sdk::vfs::{
    ScopedWorkspace, TempRoot, VfsLayout, VfsOpenOptions, VfsReader, VfsWriter, Workspace,
    WorkspaceReader, WorkspaceWriter,
};

#[cfg(feature = "dynamic")]
use crate::bridge::host_bridge;

pub use tower_agent_plugin_sdk::jit::{HostCall, ShadowedTool};

/// 动态插件 vfs host 协议版本。
pub const VFS_HOST_PROTOCOL_VERSION: u32 = 1;
/// 插件 vfs 审计回调。
type VfsAuditSink = std::sync::Arc<dyn Fn(&tower_agent_plugin_sdk::vfs::VfsAuditEvent) + Send + Sync>;

/// 可嵌入的宿主能力中心。
///
/// 一个进程通常只有一个 `Arc<Host>`；CLI、axum、测试都从它取工具目录、注册插件、
/// 处理插件回调与停机。
pub struct Host {
    host: HostApi,
    ui: UiState,
    capability_surface: Mutex<Option<Arc<dyn CapabilitySurface>>>,
    permissions: Mutex<BTreeMap<String, ScriptPermissions>>,
    permission_policy: Mutex<PermissionPolicy>,
    registry: Mutex<PluginRegistry>,
    catalog: Mutex<Vec<AgentTool>>,
    shadows: Mutex<Vec<ShadowedPlugin>>,
    shadowed_tools: Mutex<Vec<ShadowedTool>>,
    hook_registry: Mutex<Option<Arc<ScriptHookRegistry>>>,
    kv: Mutex<BTreeMap<String, Value>>,
    /// 供动态插件查询的执行根（宿主目录，或物化出来的临时副本）。
    workspace_root: Mutex<Option<std::path::PathBuf>>,
    /// 可选的工作区 VFS；动态插件通过 `vfs_*` 函数访问。
    vfs: Mutex<Option<ScopedWorkspace>>,
    vfs_temp_quota: Mutex<tower_agent_plugin_sdk::vfs::WorkspaceQuota>,
    vfs_config_quota: Mutex<tower_agent_plugin_sdk::vfs::WorkspaceQuota>,
    vfs_cache_quota: Mutex<tower_agent_plugin_sdk::vfs::WorkspaceQuota>,
    vfs_data_quota: Mutex<tower_agent_plugin_sdk::vfs::WorkspaceQuota>,
    /// 允许写工作区的插件；其余插件在只读 scope 下运行。
    vfs_writable: Mutex<std::collections::BTreeSet<String>>,
    /// 每个插件的子目录 scope；缺省为工作区根。
    vfs_scopes: Mutex<std::collections::BTreeMap<String, tower_agent_plugin_sdk::vfs::VfsPath>>,
    vfs_known_plugins: Mutex<std::collections::BTreeSet<String>>,
    plugin_shutdown_hooks: Mutex<Vec<Arc<dyn ShutdownHook>>>,
    agent_layers: Mutex<Vec<Box<dyn AgentLayer>>>,
    #[cfg(feature = "dynamic")]
    plugin_dirs: Mutex<Vec<tempfile::TempDir>>,
    self_weak: std::sync::OnceLock<std::sync::Weak<Host>>,
    vfs_audit: Mutex<Option<VfsAuditSink>>,
    vfs_handles: tokio::sync::Mutex<VfsHandles>,
    vfs_temps: Mutex<std::collections::BTreeMap<String, Vec<TempRoot>>>,
    closed: AtomicBool,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Host")
            .field("tools", &self.tools().len())
            .field("closed", &self.closed.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl Host {
    /// 用共享 UI 状态与初始插件注册表构造。
    ///
    /// 构造本身不解析、不安装；调用方在注册完宿主插件后调用
    /// [`Host::resolve_and_apply`]（或 [`Host::register_static_plugin`]）。
    #[must_use]
    pub fn new(ui: UiState, registry: PluginRegistry) -> Arc<Self> {
        let host = Arc::new(Self {
            host: HostApi::from_tools(Vec::<AgentTool>::new()),
            ui,
            capability_surface: Mutex::new(None),
            permissions: Mutex::new(BTreeMap::new()),
            permission_policy: Mutex::new(PermissionPolicy::unattended()),
            registry: Mutex::new(registry),
            catalog: Mutex::new(Vec::new()),
            shadows: Mutex::new(Vec::new()),
            shadowed_tools: Mutex::new(Vec::new()),
            hook_registry: Mutex::new(None),
            kv: Mutex::new(BTreeMap::new()),
            workspace_root: Mutex::new(None),
            vfs: Mutex::new(None),
            vfs_temp_quota: Mutex::new(tower_agent_plugin_sdk::vfs::WorkspaceQuota::default()),
            vfs_config_quota: Mutex::new(tower_agent_plugin_sdk::vfs::WorkspaceQuota::default()),
            vfs_cache_quota: Mutex::new(tower_agent_plugin_sdk::vfs::WorkspaceQuota::default()),
            vfs_data_quota: Mutex::new(tower_agent_plugin_sdk::vfs::WorkspaceQuota::default()),
            vfs_writable: Mutex::new(std::collections::BTreeSet::new()),
            vfs_scopes: Mutex::new(std::collections::BTreeMap::new()),
            vfs_known_plugins: Mutex::new(std::collections::BTreeSet::new()),
            plugin_shutdown_hooks: Mutex::new(Vec::new()),
            agent_layers: Mutex::new(Vec::new()),
            #[cfg(feature = "dynamic")]
            plugin_dirs: Mutex::new(Vec::new()),
            self_weak: std::sync::OnceLock::new(),
            vfs_audit: Mutex::new(None),
            vfs_handles: tokio::sync::Mutex::new(VfsHandles::default()),
            vfs_temps: Mutex::new(std::collections::BTreeMap::new()),
            closed: AtomicBool::new(false),
        });
        let _ = host.self_weak.set(Arc::downgrade(&host));
        host
    }

    /// 共享的 UI 状态（前端据此渲染插件贡献）。
    #[must_use]
    pub fn ui(&self) -> UiState {
        self.ui.clone()
    }

    /// 设置插件可见的执行根（宿主工作区目录，或物化出来的临时副本）。
    ///
    /// 动态插件（如 `shell`）通过宿主函数 `workspace_root` 查询它，从而在
    /// 该目录里执行命令，而不是在进程 cwd 里。
    pub fn set_workspace_root(&self, root: impl Into<std::path::PathBuf>) {
        if let Ok(mut slot) = self.workspace_root.lock() {
            *slot = Some(root.into());
        }
    }

    /// 当前插件可见的执行根。
    #[must_use]
    pub fn workspace_root(&self) -> Option<std::path::PathBuf> {
        self.workspace_root
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// 安装动态插件可访问的工作区 VFS。默认只读；`read_only=false` 才允许写。
    pub fn set_vfs_workspace(&self, workspace: Workspace, read_only: bool) {
        let temp_quota = *self.vfs_temp_quota.lock().expect("vfs temp quota poisoned");
        let config_quota = *self.vfs_config_quota.lock().expect("vfs config quota poisoned");
        let cache_quota = *self.vfs_cache_quota.lock().expect("vfs cache quota poisoned");
        let data_quota = *self.vfs_data_quota.lock().expect("vfs data quota poisoned");
        let scope = ScopedWorkspace::new(workspace, tower_agent_plugin_sdk::vfs::VfsPath::root(), read_only)
            .with_temp_quota(temp_quota)
            .with_config_quota(config_quota)
            .with_cache_quota(cache_quota)
            .with_data_quota(data_quota);
        *self.vfs.lock().expect("vfs poisoned") = Some(scope);
    }

    /// 设置 temp 的独立配额（默认不限；不计入 workspace 配额）。
    pub fn set_vfs_temp_quota(&self, quota: tower_agent_plugin_sdk::vfs::WorkspaceQuota) {
        *self.vfs_temp_quota.lock().expect("vfs temp quota poisoned") = quota;
        if let Some(scope) = self.vfs.lock().expect("vfs poisoned").take() {
            *self.vfs.lock().expect("vfs poisoned") = Some(scope.with_temp_quota(quota));
        }
    }

    /// 移除插件可见的 VFS。
    pub fn clear_vfs_workspace(&self) {
        *self.vfs.lock().expect("vfs poisoned") = None;
    }

    /// 把某个插件的 vfs 作用域限制到子目录（例如 `/tenants/a`）。
    pub fn set_vfs_scope(&self, plugin: &str, root: &str) -> Result<(), String> {
        let root = tower_agent_plugin_sdk::vfs::VfsPath::parse(root).map_err(|error| error.to_string())?;
        self.vfs_scopes
            .lock()
            .expect("vfs scopes poisoned")
            .insert(plugin.to_owned(), root);
        Ok(())
    }

    /// 清除插件的子目录 scope（回到工作区根）。
    pub fn clear_vfs_scope(&self, plugin: &str) {
        self.vfs_scopes
            .lock()
            .expect("vfs scopes poisoned")
            .remove(plugin);
    }

    /// 设置 config 的独立配额。
    pub fn set_vfs_config_quota(&self, quota: tower_agent_plugin_sdk::vfs::WorkspaceQuota) {
        *self.vfs_config_quota.lock().expect("vfs config quota poisoned") = quota;
        if let Some(scope) = self.vfs.lock().expect("vfs poisoned").take() {
            *self.vfs.lock().expect("vfs poisoned") = Some(scope.with_config_quota(quota));
        }
    }

    /// 设置 cache 的独立配额。
    pub fn set_vfs_cache_quota(&self, quota: tower_agent_plugin_sdk::vfs::WorkspaceQuota) {
        *self.vfs_cache_quota.lock().expect("vfs cache quota poisoned") = quota;
        if let Some(scope) = self.vfs.lock().expect("vfs poisoned").take() {
            *self.vfs.lock().expect("vfs poisoned") = Some(scope.with_cache_quota(quota));
        }
    }

    /// 设置 data 的独立配额。
    pub fn set_vfs_data_quota(&self, quota: tower_agent_plugin_sdk::vfs::WorkspaceQuota) {
        *self.vfs_data_quota.lock().expect("vfs data quota poisoned") = quota;
        if let Some(scope) = self.vfs.lock().expect("vfs poisoned").take() {
            *self.vfs.lock().expect("vfs poisoned") = Some(scope.with_data_quota(quota));
        }
    }

    /// 允许/禁止某个插件写工作区；默认只读。
    pub fn set_vfs_writable(&self, plugin: &str, writable: bool) {
        let mut set = self.vfs_writable.lock().expect("vfs writable poisoned");
        if writable {
            set.insert(plugin.to_owned());
        } else {
            set.remove(plugin);
        }
    }

    /// 注入插件 vfs 操作的审计回调（actor 为插件名）。
    pub fn set_vfs_audit_sink(
        &self,
        sink: impl Fn(&tower_agent_plugin_sdk::vfs::VfsAuditEvent) + Send + Sync + 'static,
    ) {
        *self.vfs_audit.lock().expect("vfs audit poisoned") = Some(std::sync::Arc::new(sink));
    }

    fn vfs_scope(&self) -> Option<ScopedWorkspace> {
        self.vfs.lock().expect("vfs poisoned").clone()
    }

    fn vfs_scope_for(&self, plugin: &str) -> Option<ScopedWorkspace> {
        let scope = self.vfs_scope()?;
        let writable = self
            .vfs_writable
            .lock()
            .expect("vfs writable poisoned")
            .contains(plugin);
        let root = self
            .vfs_scopes
            .lock()
            .expect("vfs scopes poisoned")
            .get(plugin)
            .cloned()
            .unwrap_or_else(|| scope.root().clone());
        Some(scope.with_root(root).with_read_only(!writable))
    }

    fn audit_vfs(&self, plugin: &str, operation: &'static str, path: &str, target: Option<&str>) {
        let sink = self
            .vfs_audit
            .lock()
            .expect("vfs audit poisoned")
            .clone();
        let Some(sink) = sink else {
            return;
        };
        let Ok(path) = tower_agent_plugin_sdk::vfs::VfsPath::parse(path) else {
            return;
        };
        let target = target.and_then(|target| tower_agent_plugin_sdk::vfs::VfsPath::parse(target).ok());
        sink(&tower_agent_plugin_sdk::vfs::VfsAuditEvent {
            operation,
            path,
            target,
            actor: Some(plugin.to_owned()),
        });
    }

    /// 宿主能力表（含内置工具与解析出来的插件工具）。
    #[must_use]
    pub fn host_api(&self) -> &HostApi {
        &self.host
    }

    /// 注入两个脚本引擎共用的宿主能力面（exec 路由）。
    pub fn set_capability_surface(&self, surface: Arc<dyn CapabilitySurface>) {
        *self
            .capability_surface
            .lock()
            .expect("capability surface poisoned") = Some(surface);
    }

    /// 移除当前注入的宿主能力面（后续能力调用会明确失败）。
    pub fn clear_capability_surface(&self) {
        *self
            .capability_surface
            .lock()
            .expect("capability surface poisoned") = None;
    }

    /// 注册一个静态插件（宿主能力 / 地基），并立刻重新解析安装。
    ///
    /// 与直接操作 [`PluginRegistry`] 不同，这里会立即回写工具目录，因此插件的工具与
    /// **受保护的名字 / 能力**随即对后续 JIT / 动态插件生效；解析失败会回滚候选。
    pub fn register_static_plugin(&self, plugin: Arc<dyn StaticPlugin>) -> Result<(), PluginError> {
        self.ensure_open()?;
        let name = plugin.manifest().name;
        self.registry
            .lock()
            .expect("registry poisoned")
            .register_static(plugin)?;
        if let Err(error) = self.resolve_and_apply() {
            self.registry
                .lock()
                .expect("registry poisoned")
                .remove(&name);
            return Err(error);
        }
        Ok(())
    }

    /// 在统一注册表上执行一次宿主操作（例如加载器直接注册插件）。
    ///
    /// 调用方完成注册后应自行调用 [`Host::resolve_and_apply`]。
    pub fn with_registry_mut<R>(&self, operation: impl FnOnce(&mut PluginRegistry) -> R) -> R {
        let mut registry = self.registry.lock().expect("registry poisoned");
        operation(&mut registry)
    }

    /// 解析并安装当前注册表：回写工具表与工具目录，返回工具集。
    pub fn resolve_and_apply(&self) -> Result<Vec<AgentTool>, PluginError> {
        let tools = self.resolve_inspect(|_context| ()).map(|(tools, ())| tools)?;
        self.reconcile_vfs_plugins();
        Ok(tools)
    }

    /// 注册表解析完成后，对已经消失的插件自动做 vfs 清理。
    fn reconcile_vfs_plugins(&self) {
        let current: std::collections::BTreeSet<String> = self
            .with_registry_mut(|registry| {
                registry.plugin_names().into_iter().collect()
            });
        let removed: Vec<String> = {
            let mut known = self
                .vfs_known_plugins
                .lock()
                .expect("vfs known plugins poisoned");
            let removed = known.difference(&current).cloned().collect();
            *known = current;
            removed
        };
        if removed.is_empty() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current()
            && let Some(host) = self.self_weak.get().and_then(std::sync::Weak::upgrade)
        {
            for plugin in removed {
                let host = Arc::clone(&host);
                handle.spawn(async move {
                    host.cleanup_plugin_vfs(&plugin).await;
                });
            }
        }
    }

    /// 解析、安装，并在丢弃 [`PluginContext`] 前回调一次（组装层提取 provider/storage）。
    pub fn resolve_inspect<R>(
        &self,
        inspect: impl FnOnce(&PluginContext) -> R,
    ) -> Result<(Vec<AgentTool>, R), PluginError> {
        let (tools, sources, shadows, protected_plugins, inspected, plugin_hooks, agent_layers) = {
            let registry = self.registry.lock().expect("registry poisoned");
            let resolution = registry.resolve()?;
            let shadows = resolution.shadows().to_vec();
            let protected_plugins: BTreeSet<String> =
                registry.protected_names().into_iter().collect();
            let mut context = resolution.install()?;
            let hooks = context
                .extensions::<Arc<dyn ShutdownHook>>()
                .map(|extension| Arc::clone(extension.value))
                .collect::<Vec<_>>();
            let inspected = inspect(&context);
            let layers = context.take_agent_layers();
            (
                context.tools().to_vec(),
                context.tool_sources().to_vec(),
                shadows,
                protected_plugins,
                inspected,
                hooks,
                layers,
            )
        };
        *self.plugin_shutdown_hooks.lock().expect("plugin hooks poisoned") = plugin_hooks;
        *self.agent_layers.lock().expect("agent layers poisoned") = agent_layers;
        let (catalog, shadowed_tools) = dedupe_tools(&tools, &sources, &protected_plugins);
        self.host.replace_tools(catalog.clone());
        *self.catalog.lock().expect("catalog poisoned") = catalog.clone();
        *self.shadows.lock().expect("shadows poisoned") = shadows;
        *self.shadowed_tools.lock().expect("shadowed tools poisoned") = shadowed_tools;
        Ok((catalog, inspected))
    }

    /// 当前工具目录（最近一次成功解析 + 安装的结果）。
    #[must_use]
    pub fn tools(&self) -> Vec<AgentTool> {
        self.catalog.lock().expect("catalog poisoned").clone()
    }

    /// 把静态插件登记的 agent 级中间件应用到运行时服务上。
    ///
    /// 先登记的层位于最外层；适合在 `stack::assemble` 之后、保存 `BoxAgentService`
    /// 之前调用。
    #[must_use]
    pub fn apply_agent_layers(&self, inner: BoxAgentService) -> BoxAgentService {
        let layers = self.agent_layers.lock().expect("agent layers poisoned");
        layers
            .iter()
            .rev()
            .fold(inner, |service, layer| layer.apply(service))
    }

    /// 当前解析产生的插件级遮蔽记录（诊断用）。
    #[must_use]
    pub fn shadows(&self) -> Vec<ShadowedPlugin> {
        self.shadows.lock().expect("shadows poisoned").clone()
    }

    /// 当前解析产生的工具级遮蔽记录（诊断用）。
    #[must_use]
    pub fn shadowed_tools(&self) -> Vec<ShadowedTool> {
        self.shadowed_tools
            .lock()
            .expect("shadowed tools poisoned")
            .clone()
    }

    /// 设置某个插件的权限（默认在安装时写入）。
    pub fn set_permissions(&self, name: &str, permissions: ScriptPermissions) {
        self.permissions
            .lock()
            .expect("permissions poisoned")
            .insert(name.to_string(), permissions);
    }

    /// 取某个插件的权限（没有记录时返回默认权限）。
    #[must_use]
    pub fn permissions(&self, name: &str) -> ScriptPermissions {
        self.permissions
            .lock()
            .expect("permissions poisoned")
            .get(name)
            .copied()
            .unwrap_or_default()
    }

    /// 移除某个插件的权限记录。
    pub fn remove_permissions(&self, name: &str) {
        self.permissions
            .lock()
            .expect("permissions poisoned")
            .remove(name);
    }

    /// 替换会话权限策略，用于插件 [`ScriptPermissions`] 中未持久化的能力。
    pub fn set_permission_policy(&self, policy: PermissionPolicy) {
        *self
            .permission_policy
            .lock()
            .expect("permission policy poisoned") = policy;
    }

    /// 按插件已登记的权限检查能力。
    pub fn authorize(&self, plugin: &str, capability: Capability) -> Result<(), String> {
        let permissions = self.permissions(plugin);
        self.authorize_with(plugin, &permissions, capability)
    }

    /// 用显式权限集检查能力（脚本引擎在运行期传入自己的权限集）。
    pub fn authorize_with(
        &self,
        plugin: &str,
        permissions: &ScriptPermissions,
        capability: Capability,
    ) -> Result<(), String> {
        if permissions.allows(capability) {
            return Ok(());
        }
        let capability_id = CapabilityId::new("codemode", plugin.to_owned());
        let permission = Permission::new(capability.as_str());
        self.permission_policy
            .lock()
            .expect("permission policy poisoned")
            .check(&capability_id, &[permission])
            .map_err(|_| {
                let error = CapabilityError::Unauthorized { capability };
                format!(
                    "{} for plugin `{plugin}`; permission was not granted",
                    capability_error_text(&error)
                )
            })
    }

    /// 接入脚本 `on(...)` 注册所使用的会话 Hook 注册表。
    pub fn set_hook_registry(&self, registry: Arc<ScriptHookRegistry>) {
        *self.hook_registry.lock().expect("hook registry poisoned") = Some(registry);
    }

    /// 当前会话 Hook 注册表。
    #[must_use]
    pub fn hook_registry(&self) -> Option<Arc<ScriptHookRegistry>> {
        self.hook_registry
            .lock()
            .expect("hook registry poisoned")
            .clone()
    }

    /// 读插件 KV 状态。
    #[must_use]
    pub fn state_get(&self, key: &str) -> Value {
        self.kv
            .lock()
            .expect("host kv poisoned")
            .get(key)
            .cloned()
            .unwrap_or(Value::Null)
    }

    /// 写插件 KV 状态。
    pub fn state_set(&self, key: &str, value: Value) {
        self.kv
            .lock()
            .expect("host kv poisoned")
            .insert(key.to_string(), value);
    }

    /// 派发一次宿主调用（沙箱脚本、动态库或宿主自身都可以走这里）。
    pub async fn dispatch(&self, call: HostCall) -> Result<Value, String> {
        let plugin = call.plugin.clone();
        let function = call.function.clone();
        let span = tracing::info_span!(
            "plugin.exec",
            "plugin.id" = %plugin,
            "plugin.call" = %function,
        );
        let started = std::time::Instant::now();
        let result = async move { self.dispatch_inner(call).await }
            .instrument(span)
            .await;
        let status = if result.is_ok() { "ok" } else { "error" };
        tracing::event!(
                target: "tower_metrics",
                tracing::Level::INFO,
                {
                    monotonic_counter.agent_plugin_calls = 1_u64,
                    call = %function,
                    status = status,
                }
        );
        if result.is_err() {
            tracing::debug!(
                target: "tower_agent::plugin",
                plugin = %plugin,
                call = %function,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "plugin host call failed"
            );
        }
        result
    }

    async fn dispatch_inner(&self, call: HostCall) -> Result<Value, String> {
        match call.function.as_str() {
            "exec" | "__codemode_exec" => {
                self.authorize(&call.plugin, Capability::Exec)?;
                self.host_exec(&call).await
            }
            "tool_call" | "tool_list" => {
                self.authorize(&call.plugin, Capability::Tools)?;
                if call.function == "tool_list" {
                    Ok(self.tool_names())
                } else {
                    self.host_tool_call(&call).await
                }
            }
            // 安装期工具 / Hook 注册只对具体脚本运行时有意义（monty 在自己的
            // dispatch 里实现）。动态插件在安装期之外调用时保持历史行为：静默忽略。
            "tool_register" | "tool_unregister" | "on" | "register_hook" => {
                if call.setup {
                    return Err(format!(
                        "host function `{}` requires a script runtime",
                        call.function
                    ));
                }
                Ok(Value::Null)
            }
            "log" => {
                self.authorize(&call.plugin, Capability::State)?;
                let message = arg_str(&call, 0, "message").unwrap_or_default();
                tracing::info!(
                    target: "tower_agent::plugin",
                    plugin = %call.plugin,
                    message = %message,
                    "plugin log"
                );
                Ok(Value::Null)
            }
            "state_set" => {
                self.authorize(&call.plugin, Capability::State)?;
                let key = arg_str(&call, 0, "key").ok_or("state_set requires (key, value)")?;
                let value = call
                    .positional_or_kwarg(1, "value")
                    .cloned()
                    .unwrap_or(Value::Null);
                self.state_set(key, value);
                Ok(Value::Null)
            }
            "workspace_root" => {
                // 只读路径信息，不授予额外能力；未设置时返回 null。
                Ok(self
                    .workspace_root()
                    .map(|root| Value::String(root.to_string_lossy().into_owned()))
                    .unwrap_or(Value::Null))
            }
            "state_get" => {
                self.authorize(&call.plugin, Capability::State)?;
                let key = arg_str(&call, 0, "key").ok_or("state_get requires (key)")?;
                Ok(self.state_get(key))
            }
            "ui_state" => {
                self.authorize(&call.plugin, Capability::Ui)?;
                serde_json::to_value(self.ui.snapshot()).map_err(|error| error.to_string())
            }
            name if name.starts_with("ui_") => {
                self.authorize(&call.plugin, Capability::Ui)?;
                match name {
                    "ui_status" => self.host_ui_status(&call),
                    "ui_panel" => self.host_ui_panel(&call),
                    "ui_clear" => self.host_ui_clear(&call),
                    "ui_tool_render" => self.host_ui_tool_render(&call),
                    other => Err(format!("unknown host function `{other}`")),
                }
            }
            name if name.starts_with("vfs_") => {
                self.authorize(&call.plugin, Capability::Vfs)?;
                self.host_vfs(name, &call).await
            }
            other => Err(format!("unknown host function `{other}`")),
        }
    }

    /// 插件卸载时清理它持有的 vfs 句柄与 temp 目录。
    pub async fn cleanup_plugin_vfs(&self, plugin: &str) {
        self.clear_vfs_scope(plugin);
        let mut handles = self.vfs_handles.lock().await;
        let keys: Vec<(String, u64)> = handles
            .entries
            .keys()
            .filter(|(owner, _)| owner == plugin)
            .cloned()
            .collect();
        for key in keys {
            if let Some(handle) = handles.entries.remove(&key) {
                let _ = handle.close().await;
            }
        }
        drop(handles);
        let temps = self
            .vfs_temps
            .lock()
            .expect("vfs temp poisoned")
            .remove(plugin)
            .unwrap_or_default();
        for temp in temps {
            let _ = temp.cleanup().await;
        }
    }

    /// 卸载一个插件：先清理它的 vfs 句柄与 temp，再从注册表移除并重新解析。
    pub async fn unload_plugin(&self, name: &str) -> Result<(), PluginError> {
        tracing::info!(target: "tower_agent::plugin", plugin = %name, "plugin unload");
        self.cleanup_plugin_vfs(name).await;
        self.with_registry_mut(|registry| {
            registry.remove(name);
        });
        self.resolve_and_apply().map(|_| ())
    }

    /// 启动时清理 `layout.temp` 下超过 `max_age` 的陈旧目录。
    pub async fn gc_vfs_temps(&self, max_age: std::time::Duration) -> Result<usize, String> {
        let scope = self.vfs_scope().ok_or_else(|| "vfs is not configured".to_owned())?;
        scope.gc_temp(max_age).await.map_err(|error| error.to_string())
    }

    /// 启动时清理 `cache` 下超过 `max_age` 的陈旧目录。
    pub async fn gc_vfs_cache(&self, max_age: std::time::Duration) -> Result<usize, String> {
        let scope = self.vfs_scope().ok_or_else(|| "vfs is not configured".to_owned())?;
        scope.gc_cache(max_age).await.map_err(|error| error.to_string())
    }

    async fn host_vfs(&self, name: &str, call: &HostCall) -> Result<Value, String> {
        let scope = self
            .vfs_scope_for(&call.plugin)
            .ok_or_else(|| "vfs is not configured".to_owned())?;
        match name {
            "vfs_layout" => Ok(json!({
                "protocol_version": VFS_HOST_PROTOCOL_VERSION,
                "workspace": scope.root().as_str(),
                "temp": scope.temp_path().as_str(),
                "config": scope.config_path().as_str(),
                "cache": scope.cache_path().as_str(),
                "data": scope.data_path().as_str(),
                "read_only": scope.is_read_only(),
            })),
            "vfs_config_root" => {
                let path = scope.config_path();
                scope
                    .create_dir(path.as_str())
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(json!({ "path": path.as_str() }))
            }
            "vfs_cache_root" => {
                let path = scope.cache_path();
                scope
                    .create_dir(path.as_str())
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(json!({ "path": path.as_str() }))
            }
            "vfs_cache_get" => {
                let key = arg_str(call, 0, "key").ok_or("vfs_cache_get requires (key)")?;
                let data = scope
                    .cache_get(key)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(match data {
                    Some(data) => json!({ "data": encode_base64(&data) }),
                    None => Value::Null,
                })
            }
            "vfs_cache_put" => {
                let key = arg_str(call, 0, "key").ok_or("vfs_cache_put requires (key, data)")?;
                let data = arg_str(call, 1, "data").ok_or("vfs_cache_put requires (key, data)")?;
                scope
                    .cache_put(key, &decode_base64(data)?)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(Value::Null)
            }
            "vfs_cache_remove" => {
                let key = arg_str(call, 0, "key").ok_or("vfs_cache_remove requires (key)")?;
                scope
                    .cache_remove(key)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(Value::Null)
            }
            "vfs_cache_contains" => {
                let key = arg_str(call, 0, "key").ok_or("vfs_cache_contains requires (key)")?;
                let exists = scope
                    .cache_contains(key)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(json!({ "exists": exists }))
            }
            "vfs_data_root" => {
                let path = scope.data_path();
                scope
                    .create_dir(path.as_str())
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(json!({ "path": path.as_str() }))
            }
            "vfs_read" => {
                let path = arg_str(call, 0, "path").ok_or("vfs_read requires (path)")?;
                let data = scope.read(path).await.map_err(|e| e.to_string())?;
                Ok(json!({ "data": encode_base64(&data) }))
            }
            "vfs_stat" => {
                let path = arg_str(call, 0, "path").ok_or("vfs_stat requires (path)")?;
                let metadata = scope.stat(path).await.map_err(|e| e.to_string())?;
                Ok(metadata_json(&metadata))
            }
            "vfs_read_dir" => {
                let path = arg_str(call, 0, "path").ok_or("vfs_read_dir requires (path)")?;
                let entries = scope.read_dir(path).await.map_err(|e| e.to_string())?;
                Ok(Value::Array(
                    entries
                        .into_iter()
                        .map(|entry| json!({
                            "path": entry.path.as_str(),
                            "kind": match entry.kind {
                                tower_agent_plugin_sdk::vfs::VfsKind::Directory => "directory",
                                tower_agent_plugin_sdk::vfs::VfsKind::File => "file",
                            },
                            "len": entry.len,
                        }))
                        .collect(),
                ))
            }
            "vfs_open_read" => {
                let path = arg_str(call, 0, "path").ok_or("vfs_open_read requires (path)")?;
                let reader = scope.open_read(path).await.map_err(|e| e.to_string())?;
                let handle = {
                    let mut handles = self.vfs_handles.lock().await;
                    handles.next += 1;
                    let handle = handles.next;
                    handles
                        .entries
                        .insert((call.plugin.clone(), handle), VfsHandle::Read(reader));
                    handle
                };
                Ok(json!({ "handle": handle }))
            }
            "vfs_read_chunk" => {
                let handle = arg_u64(call, 0, "handle").ok_or("vfs_read_chunk requires (handle)")?;
                let max = arg_u64(call, 1, "max").unwrap_or(64 * 1024) as usize;
                let key = (call.plugin.clone(), handle);
                let mut reader = {
                    let mut handles = self.vfs_handles.lock().await;
                    match handles.entries.remove(&key) {
                        Some(VfsHandle::Read(reader)) => reader,
                        Some(other) => {
                            handles.entries.insert(key.clone(), other);
                            return Err(format!("vfs handle {handle} is not a reader"));
                        }
                        None => return Err(format!("unknown vfs handle {handle}")),
                    }
                };
                let result = reader.read_chunk(max).await.map_err(|e| e.to_string())?;
                match result {
                    Some(data) => {
                        self.vfs_handles
                            .lock()
                            .await
                            .entries
                            .insert(key, VfsHandle::Read(reader));
                        Ok(json!({ "data": encode_base64(&data), "eof": false }))
                    }
                    None => Ok(Value::Null),
                }
            }
            "vfs_open_write" => {
                let path = arg_str(call, 0, "path").ok_or("vfs_open_write requires (path)")?;
                let options = VfsOpenOptions {
                    create: arg_bool(call, 1, "create").unwrap_or(true),
                    truncate: arg_bool(call, 2, "truncate").unwrap_or(false),
                    append: arg_bool(call, 3, "append").unwrap_or(false),
                };
                self.audit_vfs(&call.plugin, "write", path, None);
                let writer = scope
                    .open_write(path, options)
                    .await
                    .map_err(|e| e.to_string())?;
                let handle = {
                    let mut handles = self.vfs_handles.lock().await;
                    handles.next += 1;
                    let handle = handles.next;
                    handles
                        .entries
                        .insert((call.plugin.clone(), handle), VfsHandle::Write(writer));
                    handle
                };
                Ok(json!({ "handle": handle }))
            }
            "vfs_write_chunk" => {
                let handle = arg_u64(call, 0, "handle").ok_or("vfs_write_chunk requires (handle)")?;
                let data = arg_str(call, 1, "data").ok_or("vfs_write_chunk requires (data)")?;
                let data = decode_base64(data)?;
                let key = (call.plugin.clone(), handle);
                let mut writer = {
                    let mut handles = self.vfs_handles.lock().await;
                    match handles.entries.remove(&key) {
                        Some(VfsHandle::Write(writer)) => writer,
                        Some(other) => {
                            handles.entries.insert(key.clone(), other);
                            return Err(format!("vfs handle {handle} is not a writer"));
                        }
                        None => return Err(format!("unknown vfs handle {handle}")),
                    }
                };
                writer.write_chunk(data).await.map_err(|e| e.to_string())?;
                self.vfs_handles
                    .lock()
                    .await
                    .entries
                    .insert(key, VfsHandle::Write(writer));
                Ok(Value::Null)
            }
            "vfs_close" => {
                let handle = arg_u64(call, 0, "handle").ok_or("vfs_close requires (handle)")?;
                let key = (call.plugin.clone(), handle);
                let mut entry = self.vfs_handles.lock().await.entries.remove(&key);
                match entry.take() {
                    Some(VfsHandle::Read(mut reader)) => {
                        reader.close().await.map_err(|e| e.to_string())?;
                    }
                    Some(VfsHandle::Write(mut writer)) => {
                        writer.close().await.map_err(|e| e.to_string())?;
                    }
                    None => return Err(format!("unknown vfs handle {handle}")),
                }
                Ok(Value::Null)
            }
            "vfs_create_dir" => {
                let path = arg_str(call, 0, "path").ok_or("vfs_create_dir requires (path)")?;
                self.audit_vfs(&call.plugin, "create_dir", path, None);
                scope.create_dir(path).await.map_err(|e| e.to_string())?;
                Ok(Value::Null)
            }
            "vfs_remove" => {
                let path = arg_str(call, 0, "path").ok_or("vfs_remove requires (path)")?;
                let recursive = arg_bool(call, 1, "recursive").unwrap_or(false);
                self.audit_vfs(&call.plugin, "remove", path, None);
                scope.remove(path, recursive).await.map_err(|e| e.to_string())?;
                Ok(Value::Null)
            }
            "vfs_rename" => {
                let from = arg_str(call, 0, "from").ok_or("vfs_rename requires (from, to)")?;
                let to = arg_str(call, 1, "to").ok_or("vfs_rename requires (from, to)")?;
                self.audit_vfs(&call.plugin, "rename", from, Some(to));
                scope.rename(from, to).await.map_err(|e| e.to_string())?;
                Ok(Value::Null)
            }
            "vfs_temp_root" => {
                let temp = scope
                    .temp_root(&call.plugin)
                    .await
                    .map_err(|e| e.to_string())?;
                let path = temp.path().to_string();
                self.vfs_temps
                    .lock()
                    .expect("vfs temp poisoned")
                    .entry(call.plugin.clone())
                    .or_default()
                    .push(temp);
                Ok(json!({ "path": path }))
            }
            other => Err(format!("unknown host function `{other}`")),
        }
    }

    /// 停止全部插件、清空工具目录，并关闭宿主。
    ///
    /// 调用方应先完成 agent 请求排空。幂等。
    pub fn shutdown(&self) -> Vec<PluginShutdownFailure> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Vec::new();
        }
        // temp 语义：宿主关闭时显式清理；Drop 还有 best-effort 兜底。
        let temps = std::mem::take(&mut *self.vfs_temps.lock().expect("vfs temp poisoned"));
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            for (_, temps) in temps {
                for temp in temps {
                    handle.spawn(async move {
                        let _ = temp.cleanup().await;
                    });
                }
            }
        }
        let hooks = std::mem::take(&mut *self.plugin_shutdown_hooks.lock().expect("plugin hooks poisoned"));
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            for hook in hooks {
                handle.spawn(async move {
                    let _ = hook.shutdown().await;
                });
            }
        }
        let failures = self.registry.lock().expect("registry poisoned").shutdown();
        #[cfg(feature = "dynamic")]
        self.plugin_dirs.lock().expect("plugin dirs poisoned").clear();
        self.host.replace_tools(Vec::<AgentTool>::new());
        self.catalog.lock().expect("catalog poisoned").clear();
        self.shadows.lock().expect("shadows poisoned").clear();
        self.shadowed_tools
            .lock()
            .expect("shadowed tools poisoned")
            .clear();
        failures
    }

    /// 异步停机：等待 VFS 句柄关闭与 temp 清理，再关闭插件注册表。
    ///
    /// 与同步 [`Host::shutdown`] 的区别：temp/handle 的清理是 await 完成的，
    /// 适合注册成 [`tower_agent_runtime::ShutdownHook`]（或由宿主异步调用）。
    pub async fn shutdown_async(&self) -> Vec<PluginShutdownFailure> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Vec::new();
        }
        let handles = {
            let mut handles = self.vfs_handles.lock().await;
            std::mem::take(&mut handles.entries)
        };
        for (_, handle) in handles {
            let _ = handle.close().await;
        }
        let temps = std::mem::take(&mut *self.vfs_temps.lock().expect("vfs temp poisoned"));
        for (_, temps) in temps {
            for temp in temps {
                let _ = temp.cleanup().await;
            }
        }
        let hooks = std::mem::take(&mut *self.plugin_shutdown_hooks.lock().expect("plugin hooks poisoned"));
        let mut failures = Vec::new();
        for hook in hooks {
            match tokio::time::timeout(std::time::Duration::from_secs(5), hook.shutdown()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failures.push(PluginShutdownFailure {
                    plugin: "shutdown-hook".to_owned(),
                    message: error,
                }),
                Err(_) => failures.push(PluginShutdownFailure {
                    plugin: "shutdown-hook".to_owned(),
                    message: "timed out after 5s".to_owned(),
                }),
            }
        }
        failures.extend(self.registry.lock().expect("registry poisoned").shutdown());
        #[cfg(feature = "dynamic")]
        self.plugin_dirs.lock().expect("plugin dirs poisoned").clear();
        self.host.replace_tools(Vec::<AgentTool>::new());
        self.catalog.lock().expect("catalog poisoned").clear();
        self.shadows.lock().expect("shadows poisoned").clear();
        self.shadowed_tools
            .lock()
            .expect("shadowed tools poisoned")
            .clear();
        failures
    }

    /// 是否已经关闭。
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn ensure_open(&self) -> Result<(), PluginError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(PluginError::Install {
                plugin: "<host>".to_owned(),
                message: "host is shutting down".to_owned(),
            });
        }
        Ok(())
    }

    fn tool_names(&self) -> Value {
        let mut names = self.host.capabilities();
        names.sort();
        json!(names)
    }

    async fn host_exec(&self, call: &HostCall) -> Result<Value, String> {
        let name = arg_str(call, 0, "name").ok_or("exec requires (name, args, opts)")?;
        let args = match call.positional_or_kwarg(1, "args") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(values)) => values
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| "exec args must be an array of strings".to_owned())
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(other) => return Err(format!("exec args must be an array, got {other}")),
        };
        let options = match call.positional_or_kwarg(2, "opts") {
            None | Some(Value::Null) => ExecOptions::default(),
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|error| format!("invalid exec options: {error}"))?,
        };
        let surface = self
            .capability_surface
            .lock()
            .expect("capability surface poisoned")
            .clone()
            .ok_or_else(|| "exec capability is not configured by the host".to_owned())?;
        surface
            .authorize(Capability::Exec)
            .map_err(|error| capability_error_text(&error))?;
        let result = surface
            .exec(name, args, options)
            .await
            .map_err(|error| capability_error_text(&error))?;
        serde_json::to_value(result).map_err(|error| error.to_string())
    }

    async fn host_tool_call(&self, call: &HostCall) -> Result<Value, String> {
        let name = arg_str(call, 0, "name").ok_or("tool_call requires (name, args)")?;
        let arguments = match call.positional_or_kwarg(1, "args") {
            Some(Value::Object(object)) => object.clone(),
            Some(Value::Null) | None => serde_json::Map::new(),
            Some(other) => return Err(format!("tool_call args must be an object, got {other}")),
        };
        let request = ToolCallRequest::new(ToolCall {
            id: format!("plugin:{}:{name}", call.plugin),
            name: name.to_string(),
            arguments: Arguments::from(arguments),
            thought_signature: None,
            namespace: None,
        });
        let stream = self
            .host
            .call_tool(name, request)
            .await
            .map_err(|error| error.to_string())?;
        let mut stream = stream;
        let mut last: Option<AgentToolResult> = None;
        while let Some(result) = stream.next().await {
            last = Some(result);
        }
        let result = last.ok_or_else(|| format!("tool `{name}` produced no result"))?;
        if result.is_error {
            return Err(result_text(&result));
        }
        Ok(Value::String(result_text(&result)))
    }

    fn host_ui_status(&self, call: &HostCall) -> Result<Value, String> {
        let id = arg_str(call, 0, "id").ok_or("ui_status requires (id, text)")?;
        let text = arg_str(call, 1, "text").ok_or("ui_status requires (id, text)")?;
        let color = arg_str(call, 2, "color").map(str::to_string);
        let priority = call
            .positional_or_kwarg(3, "priority")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        self.ui.set_status(StatusSegment {
            id: id.to_string(),
            text: text.to_string(),
            color,
            priority,
        });
        Ok(Value::Null)
    }

    fn host_ui_panel(&self, call: &HostCall) -> Result<Value, String> {
        let id = arg_str(call, 0, "id").ok_or("ui_panel requires (id, title, lines)")?;
        let title = arg_str(call, 1, "title").unwrap_or_default();
        let lines = call
            .positional_or_kwarg(2, "lines")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| match item {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .collect::<Vec<_>>()
            })
            .ok_or("ui_panel requires lines as an array of strings")?;
        let mut panel = Panel::new(id, title, lines);
        if let Some(anchor) = arg_str(call, 3, "anchor") {
            panel.anchor = PanelAnchor::parse(anchor);
        }
        panel.width = call
            .positional_or_kwarg(4, "width")
            .and_then(Value::as_u64)
            .map(|value| value as u16);
        panel.height = call
            .positional_or_kwarg(5, "height")
            .and_then(Value::as_u64)
            .map(|value| value as u16);
        self.ui.set_panel(panel);
        Ok(Value::Null)
    }

    fn host_ui_clear(&self, call: &HostCall) -> Result<Value, String> {
        match arg_str(call, 0, "id") {
            Some(id) => {
                self.ui.remove_panel(id);
                self.ui.remove_status(id);
            }
            None => self.ui.clear(),
        }
        Ok(Value::Null)
    }

    fn host_ui_tool_render(&self, call: &HostCall) -> Result<Value, String> {
        let tool = arg_str(call, 0, "tool").ok_or("ui_tool_render requires (tool, lines)")?;
        let lines = call
            .positional_or_kwarg(1, "lines")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| match item {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .collect::<Vec<_>>()
            })
            .ok_or("ui_tool_render requires lines as an array of strings")?;
        self.ui
            .set_tool_renderer(tool.to_string(), ToolRenderer::new(lines));
        Ok(Value::Null)
    }

    #[cfg(feature = "dynamic")]
    /// 从目录安装动态插件。扫描、`dlopen`、ABI 适配与注册都在
    /// `tower-agent-plugin` 的加载器里；这里只提供宿主回调桥与注册表归属。
    ///
    /// # Safety
    ///
    /// 目录里的库会被 `dlopen` 并执行，调用方必须保证它们可信。
    #[allow(unsafe_code)]
    pub unsafe fn install_from_dir(
        self: &Arc<Self>,
        dir: impl AsRef<Path>,
    ) -> Result<Vec<String>, PluginError> {
        self.ensure_open()?;
        let handle = tokio::runtime::Handle::try_current().ok();
        let loaded = {
            let mut registry = self.registry.lock().expect("registry poisoned");
            unsafe {
                tower_agent_plugin::load_dynamic_plugins_into(&mut registry, dir, |manifest| {
                    handle
                        .as_ref()
                        .map(|handle| host_bridge(self, &manifest.name, handle))
                })
            }
        }?;
        if !loaded.is_empty() {
            tracing::info!(target: "tower_agent::plugin", plugins = ?loaded, "dynamic plugins loaded");
            self.resolve_and_apply()?;
        }
        Ok(loaded)
    }

    /// 从工作区 VFS 的 `data/plugins` 安装动态插件。
    ///
    /// # Safety
    ///
    /// VFS 中的库会被复制并 `dlopen`，调用方必须保证这些库可信。
    ///
    /// `dlopen` 需要宿主路径，因此先把 VFS 中的库复制到临时目录；临时目录由
    /// Host 持有，直到 registry 关闭后才释放（Windows 上已加载 DLL 不能被删除）。
    #[cfg(feature = "dynamic")]
    #[allow(unsafe_code)]
    pub async unsafe fn install_from_vfs_plugins(
        self: &Arc<Self>,
    ) -> Result<Vec<String>, PluginError> {
        let Some(scope) = self.vfs_scope() else {
            return Ok(Vec::new());
        };
        let plugins = scope.plugin_dir().map_err(|error| PluginError::Load {
                plugin: "dynamic".to_owned(),
                message: error.to_string(),
            })?;
        let entries = match scope.read_dir(plugins.as_str()).await {
            Ok(entries) => entries,
            Err(tower_agent_plugin_sdk::vfs::VfsError::NotFound(_)) => return Ok(Vec::new()),
            Err(error) => {
                return Err(PluginError::Load {
                    plugin: "dynamic".to_owned(),
                    message: error.to_string(),
                });
            }
        };
        let dir = tempfile::tempdir().map_err(|error| PluginError::Load {
            plugin: "dynamic".to_owned(),
            message: format!("create plugin staging dir: {error}"),
        })?;
        let mut copied = 0;
        for entry in entries {
            if entry.kind != tower_agent_plugin_sdk::vfs::VfsKind::File {
                continue;
            }
            let Some(name) = entry.path.file_name() else {
                continue;
            };
            if !is_plugin_library(name) {
                continue;
            }
            let data = scope
                .read(entry.path.as_str())
                .await
                .map_err(|error| PluginError::Load {
                    plugin: "dynamic".to_owned(),
                    message: format!("read {}: {error}", entry.path),
                })?;
            std::fs::write(dir.path().join(name), data).map_err(|error| PluginError::Load {
                plugin: "dynamic".to_owned(),
                message: format!("stage {name}: {error}"),
            })?;
            copied += 1;
        }
        if copied == 0 {
            return Ok(Vec::new());
        }
        #[allow(unsafe_code)]
        let loaded = unsafe { self.install_from_dir(dir.path())? };
        if !loaded.is_empty() {
            self.plugin_dirs
                .lock()
                .expect("plugin dirs poisoned")
                .push(dir);
        }
        Ok(loaded)
    }

    /// 从 `dirs` 的 config 目录（`tower-agent/plugins`）安装动态插件。
    ///
    /// # Safety
    ///
    /// 同上：库会被加载并执行。
    #[allow(unsafe_code)]
    #[cfg(feature = "dynamic")]
    pub unsafe fn install_from_config_dir(self: &Arc<Self>) -> Result<Vec<String>, PluginError> {
        let Some(dir) = config_plugin_dir() else {
            return Ok(Vec::new());
        };
        unsafe { self.install_from_dir(dir) }
    }
}

/// 动态插件的默认配置目录。
#[must_use]
pub fn config_plugin_dir() -> Option<std::path::PathBuf> {
    dirs::config_dir().map(|dir| dir.join("tower-agent").join("plugins"))
}

/// 按工具名去重，得到最终目录与工具级遮蔽记录。
///
/// 胜出规则：**受保护 > 形态优先级（静态 < 动态 < JIT） > 后写者**。同名工具被覆盖时
/// 记一条 [`ShadowedTool`]；受保护的提供者永不被覆盖。
fn dedupe_tools(
    tools: &[AgentTool],
    sources: &[Option<(PluginId, PluginKind)>],
    protected_plugins: &BTreeSet<String>,
) -> (Vec<AgentTool>, Vec<ShadowedTool>) {
    let mut winners: Vec<AgentTool> = Vec::new();
    let mut winner_sources: Vec<(PluginId, PluginKind, bool)> = Vec::new();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    let mut shadowed: Vec<ShadowedTool> = Vec::new();

    for (tool, source) in tools.iter().zip(sources.iter()) {
        let name = tool.name().to_string();
        let (id, kind) = match source {
            Some((id, kind)) => (id.clone(), *kind),
            None => (
                PluginId::new("<unknown>", Version::new(0, 0, 0)),
                PluginKind::Static,
            ),
        };
        let is_protected = protected_plugins.contains(&id.name);
        match index.get(&name).copied() {
            None => {
                index.insert(name, winners.len());
                winners.push(tool.clone());
                winner_sources.push((id, kind, is_protected));
            }
            Some(existing) => {
                let (existing_id, existing_kind, existing_protected) =
                    winner_sources[existing].clone();
                let new_rank = (is_protected, kind.priority());
                let old_rank = (existing_protected, existing_kind.priority());
                if new_rank >= old_rank {
                    shadowed.push(ShadowedTool {
                        tool: name,
                        provider: existing_id,
                        shadowed_by: id.clone(),
                    });
                    winners[existing] = tool.clone();
                    winner_sources[existing] = (id, kind, is_protected);
                } else {
                    shadowed.push(ShadowedTool {
                        tool: name,
                        provider: id,
                        shadowed_by: existing_id,
                    });
                }
            }
        }
    }
    (winners, shadowed)
}

/// 位置参数或关键字参数里的字符串。
fn arg_str<'a>(call: &'a HostCall, index: usize, name: &str) -> Option<&'a str> {
    call.positional_or_kwarg(index, name)
        .and_then(Value::as_str)
}

/// 工具结果的文本内容（拼接所有文本块）。
fn result_text(result: &AgentToolResult) -> String {
    result
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.text.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn capability_error_text(error: &CapabilityError) -> String {
    serde_json::to_string(error).unwrap_or_else(|_| error.to_string())
}

impl tower_agent_plugin_sdk::jit::JitHostServices for Host {
    fn host_api(&self) -> HostApi {
        self.host.clone()
    }

    fn ui(&self) -> UiState {
        Host::ui(self)
    }

    fn hook_registry(&self) -> Option<Arc<ScriptHookRegistry>> {
        Host::hook_registry(self)
    }

    fn set_hook_registry(&self, registry: Arc<ScriptHookRegistry>) {
        Host::set_hook_registry(self, registry);
    }

    fn set_capability_surface(&self, surface: Arc<dyn CapabilitySurface>) {
        Host::set_capability_surface(self, surface);
    }

    fn clear_capability_surface(&self) {
        Host::clear_capability_surface(self);
    }

    fn state_get(&self, key: &str) -> Value {
        Host::state_get(self, key)
    }

    fn state_set(&self, key: &str, value: Value) {
        Host::state_set(self, key, value);
    }

    fn authorize_with(
        &self,
        plugin: &str,
        permissions: &ScriptPermissions,
        capability: Capability,
    ) -> Result<(), String> {
        Host::authorize_with(self, plugin, permissions, capability)
    }

    fn set_permissions(&self, name: &str, permissions: ScriptPermissions) {
        Host::set_permissions(self, name, permissions);
    }

    fn remove_permissions(&self, name: &str) {
        Host::remove_permissions(self, name);
    }

    fn register_plugin(&self, plugin: Arc<dyn StaticPlugin>) -> Result<(), PluginError> {
        self.registry
            .lock()
            .expect("registry poisoned")
            .register_plugin(plugin)
    }

    fn register_static_plugin(&self, plugin: Arc<dyn StaticPlugin>) -> Result<(), PluginError> {
        Host::register_static_plugin(self, plugin)
    }

    fn with_registry(&self, operation: &mut dyn FnMut(&mut PluginRegistry)) {
        let mut registry = self.registry.lock().expect("registry poisoned");
        operation(&mut registry);
    }

    fn remove_plugin(&self, name: &str) -> usize {
        self.registry
            .lock()
            .expect("registry poisoned")
            .remove(name)
    }

    fn resolve_and_apply(&self) -> Result<Vec<AgentTool>, PluginError> {
        Host::resolve_and_apply(self)
    }

    fn tools(&self) -> Vec<AgentTool> {
        Host::tools(self)
    }

    fn shadows(&self) -> Vec<ShadowedPlugin> {
        Host::shadows(self)
    }

    fn shadowed_tools(&self) -> Vec<tower_agent_plugin_sdk::jit::ShadowedTool> {
        Host::shadowed_tools(self)
    }

    fn permissions(&self, name: &str) -> ScriptPermissions {
        Host::permissions(self, name)
    }

    fn set_permission_policy(&self, policy: PermissionPolicy) {
        Host::set_permission_policy(self, policy);
    }

    fn protected_tool_names(&self) -> Vec<String> {
        let registry = self.registry.lock().expect("registry poisoned");
        registry
            .protected_capabilities()
            .into_iter()
            .filter(|capability| capability.namespace == "tool")
            .map(|capability| capability.name)
            .collect()
    }

    fn ensure_not_protected(&self, name: &str) -> Result<(), PluginError> {
        self.registry
            .lock()
            .expect("registry poisoned")
            .ensure_not_protected(name)
    }

    fn dispatch(
        &self,
        call: HostCall,
    ) -> futures_util::future::BoxFuture<'_, Result<Value, String>> {
        Box::pin(Host::dispatch(self, call))
    }
}

#[cfg(test)]
mod workspace_root_tests {
    use super::Host;
    use tower_agent_core::UiState;
    use tower_agent_plugin_sdk::jit::HostCall;
    use tower_agent_plugin_sdk::PluginRegistry;

    fn call(function: &str) -> HostCall {
        HostCall {
            function: function.to_owned(),
            args: Vec::new(),
            kwargs: std::collections::BTreeMap::new(),
            setup: false,
            plugin: "shell".to_owned(),
        }
    }

    #[tokio::test]
    async fn workspace_root_is_shared_with_plugins() {
        let host = Host::new(UiState::new(), PluginRegistry::new());
        assert_eq!(host.workspace_root(), None);
        assert_eq!(
            host.dispatch(call("workspace_root")).await.unwrap(),
            serde_json::Value::Null
        );

        host.set_workspace_root("/tmp/workspace-mount");
        assert_eq!(
            host.workspace_root().as_deref(),
            Some(std::path::Path::new("/tmp/workspace-mount"))
        );
        assert_eq!(
            host.dispatch(call("workspace_root")).await.unwrap(),
            serde_json::json!("/tmp/workspace-mount")
        );
    }
}


#[derive(Default)]
struct VfsHandles {
    next: u64,
    entries: BTreeMap<(String, u64), VfsHandle>,
}

enum VfsHandle {
    Read(WorkspaceReader),
    Write(WorkspaceWriter),
}

impl VfsHandle {
    async fn close(mut self) -> Result<(), String> {
        match &mut self {
            Self::Read(reader) => reader.close().await.map_err(|error| error.to_string()),
            Self::Write(writer) => writer.close().await.map_err(|error| error.to_string()),
        }
    }
}

fn encode_base64(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn decode_base64(data: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| format!("invalid base64 data: {error}"))
}

fn arg_u64(call: &HostCall, index: usize, name: &str) -> Option<u64> {
    call.positional_or_kwarg(index, name).and_then(Value::as_u64)
}

fn arg_bool(call: &HostCall, index: usize, name: &str) -> Option<bool> {
    call.positional_or_kwarg(index, name).and_then(Value::as_bool)
}

#[cfg(feature = "dynamic")]
fn is_plugin_library(name: &str) -> bool {
    name.ends_with(".so") || name.ends_with(".dylib") || name.ends_with(".dll")
}

fn metadata_json(metadata: &tower_agent_plugin_sdk::vfs::VfsMetadata) -> Value {
    json!({
        "path": metadata.path.as_str(),
        "kind": match metadata.kind {
            tower_agent_plugin_sdk::vfs::VfsKind::Directory => "directory",
            tower_agent_plugin_sdk::vfs::VfsKind::File => "file",
        },
        "len": metadata.len,
        "etag": metadata.etag,
        "mode": metadata.mode,
    })
}

// keep VFS types referenced for rustdoc / future per-plugin scopes
#[allow(dead_code)]
fn _keep_vfs_types(_: VfsLayout, _: TempRoot) {}

#[cfg(test)]
mod vfs_host_tests {
    use super::*;
    use tower_agent_core::UiState;
    use tower_agent_plugin_sdk::jit::HostCall;
    use tower_agent_plugin_sdk::PluginRegistry;
    use tower_agent_plugin_sdk::vfs::{VfsPath, Workspace};

    fn call(plugin: &str, function: &str, args: Vec<Value>) -> HostCall {
        HostCall {
            function: function.to_owned(),
            args,
            kwargs: Default::default(),
            setup: false,
            plugin: plugin.to_owned(),
        }
    }

    #[tokio::test]
    async fn dynamic_vfs_reads_workspace_with_streaming() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::local(dir.path()).unwrap();
        workspace
            .write(&VfsPath::parse("/a.txt").unwrap(), b"hello")
            .await
            .unwrap();

        let host = Host::new(UiState::new(), PluginRegistry::new());
        host.set_permissions(
            "demo",
            ScriptPermissions {
                vfs: true,
                ..ScriptPermissions::default()
            },
        );
        host.set_vfs_workspace(workspace, true);

        let layout = host
            .dispatch(call("demo", "vfs_layout", Vec::new()))
            .await
            .unwrap();
        assert_eq!(layout["workspace"], "/");
        assert!(layout["config"].as_str().unwrap().starts_with("/.tower-agent/config"));
        assert!(layout["cache"].as_str().unwrap().starts_with("/.tower-agent/cache"));
        assert!(layout["data"].as_str().unwrap().starts_with("/.tower-agent/data"));

        let config = host
            .dispatch(call("demo", "vfs_config_root", Vec::new()))
            .await
            .unwrap();
        let config_path = config["path"].as_str().unwrap().to_owned();
        host.dispatch(call(
            "demo",
            "vfs_stat",
            vec![Value::String(config_path)],
        ))
        .await
        .unwrap();

        let cache = host
            .dispatch(call("demo", "vfs_cache_root", Vec::new()))
            .await
            .unwrap();
        let cache_path = cache["path"].as_str().unwrap().to_owned();
        host.dispatch(call(
            "demo",
            "vfs_stat",
            vec![Value::String(cache_path)],
        ))
        .await
        .unwrap();

        let open = host
            .dispatch(call(
                "demo",
                "vfs_open_read",
                vec![Value::String("/a.txt".to_owned())],
            ))
            .await
            .unwrap();
        let handle = open["handle"].as_u64().unwrap();
        let chunk = host
            .dispatch(call(
                "demo",
                "vfs_read_chunk",
                vec![Value::from(handle), Value::from(1024)],
            ))
            .await
            .unwrap();
        assert_eq!(chunk["data"], "aGVsbG8=");

        // 只读 scope 拒绝写。
        let write = host
            .dispatch(call(
                "demo",
                "vfs_open_write",
                vec![Value::String("/b.txt".to_owned())],
            ))
            .await;
        assert!(write.is_err());
    }

    #[tokio::test]
    async fn dynamic_vfs_write_needs_per_plugin_grant_and_is_audited() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::local(dir.path()).unwrap();
        let host = Host::new(UiState::new(), PluginRegistry::new());
        host.set_permissions(
            "demo",
            ScriptPermissions {
                vfs: true,
                ..ScriptPermissions::default()
            },
        );
        host.set_vfs_workspace(workspace, true);
        let audited = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&audited);
        host.set_vfs_audit_sink(move |event| {
            sink.lock().unwrap().push((
                event.actor.clone(),
                event.operation,
                event.path.to_string(),
            ));
        });

        // 默认只读：写失败。
        let denied = host
            .dispatch(call(
                "demo",
                "vfs_create_dir",
                vec![Value::String("/d".to_owned())],
            ))
            .await;
        assert!(denied.is_err());

        host.set_vfs_writable("demo", true);
        host.dispatch(call(
            "demo",
            "vfs_create_dir",
            vec![Value::String("/d".to_owned())],
        ))
        .await
        .unwrap();
        assert!(dir.path().join("d").is_dir());

        let events = audited.lock().unwrap();
        assert!(events.iter().any(|(actor, operation, path)| {
            actor.as_deref() == Some("demo") && *operation == "create_dir" && path == "/d"
        }));
    }

    #[tokio::test]
    async fn per_plugin_subdirectory_scope_blocks_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::local(dir.path()).unwrap();
        workspace
            .create_dir(&VfsPath::parse("/a").unwrap())
            .await
            .unwrap();
        workspace
            .create_dir(&VfsPath::parse("/b").unwrap())
            .await
            .unwrap();
        workspace
            .write(&VfsPath::parse("/a/a.txt").unwrap(), b"a")
            .await
            .unwrap();
        workspace
            .write(&VfsPath::parse("/b/b.txt").unwrap(), b"b")
            .await
            .unwrap();

        let host = Host::new(UiState::new(), PluginRegistry::new());
        host.set_permissions(
            "plugin-a",
            ScriptPermissions {
                vfs: true,
                ..ScriptPermissions::default()
            },
        );
        host.set_vfs_workspace(workspace, true);
        host.set_vfs_scope("plugin-a", "/a").unwrap();

        let read_a = host
            .dispatch(call(
                "plugin-a",
                "vfs_read",
                vec![Value::String("/a/a.txt".to_owned())],
            ))
            .await
            .unwrap();
        assert_eq!(read_a["data"], "YQ==");

        let read_b = host
            .dispatch(call(
                "plugin-a",
                "vfs_read",
                vec![Value::String("/b/b.txt".to_owned())],
            ))
            .await;
        assert!(read_b.is_err(), "plugin must not see sibling scope");

        // temp 也跟随 scope：plugin-a 的 temp 在 /a 下。
        let temp = host
            .dispatch(call("plugin-a", "vfs_temp_root", Vec::new()))
            .await
            .unwrap();
        assert!(temp["path"].as_str().unwrap().starts_with("/a/"));
    }

    #[tokio::test]
    async fn plugin_cleanup_removes_its_temp_root() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(UiState::new(), PluginRegistry::new());
        host.set_permissions(
            "demo",
            ScriptPermissions {
                vfs: true,
                ..ScriptPermissions::default()
            },
        );
        host.set_vfs_workspace(Workspace::local(dir.path()).unwrap(), true);
        let temp = host
            .dispatch(call("demo", "vfs_temp_root", Vec::new()))
            .await
            .unwrap();
        let path = temp["path"].as_str().unwrap().to_owned();
        assert!(host.dispatch(call("demo", "vfs_stat", vec![Value::String(path.clone())])).await.is_ok());
        host.cleanup_plugin_vfs("demo").await;
        assert!(host
            .dispatch(call("demo", "vfs_stat", vec![Value::String(path)]))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn async_shutdown_awaits_temp_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(UiState::new(), PluginRegistry::new());
        host.set_permissions(
            "demo",
            ScriptPermissions {
                vfs: true,
                ..ScriptPermissions::default()
            },
        );
        host.set_vfs_workspace(Workspace::local(dir.path()).unwrap(), true);
        let temp = host
            .dispatch(call("demo", "vfs_temp_root", Vec::new()))
            .await
            .unwrap();
        let path = temp["path"].as_str().unwrap().to_owned();
        host.shutdown_async().await;
        assert!(host
            .dispatch(call("demo", "vfs_stat", vec![Value::String(path)]))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn gc_removes_stale_temp_directories() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(UiState::new(), PluginRegistry::new());
        host.set_permissions(
            "demo",
            ScriptPermissions {
                vfs: true,
                ..ScriptPermissions::default()
            },
        );
        host.set_vfs_workspace(Workspace::local(dir.path()).unwrap(), true);
        let temp = host
            .dispatch(call("demo", "vfs_temp_root", Vec::new()))
            .await
            .unwrap();
        let path = temp["path"].as_str().unwrap().to_owned();
        let removed = host.gc_vfs_temps(std::time::Duration::ZERO).await.unwrap();
        assert_eq!(removed, 1);
        assert!(host
            .dispatch(call("demo", "vfs_stat", vec![Value::String(path)]))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn async_shutdown_runs_plugin_contributed_hooks() {
        struct CallHook(Arc<std::sync::atomic::AtomicUsize>);
        impl tower_agent_runtime::ShutdownHook for CallHook {
            fn shutdown(
                &self,
            ) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
                let calls = Arc::clone(&self.0);
                Box::pin(async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
            }
        }

        struct HookPlugin {
            manifest: tower_agent_plugin::PluginManifest,
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl StaticPlugin for HookPlugin {
            fn manifest(&self) -> tower_agent_plugin::PluginManifest {
                self.manifest.clone()
            }
            fn install(&self, context: &mut PluginContext) -> Result<(), PluginError> {
                let hook: Arc<dyn tower_agent_runtime::ShutdownHook> =
                    Arc::new(CallHook(Arc::clone(&self.calls)));
                context.register_extension(hook);
                Ok(())
            }
        }

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let host = Host::new(UiState::new(), PluginRegistry::new());
        host.register_static_plugin(Arc::new(HookPlugin {
            manifest: tower_agent_plugin::PluginManifest::new(
                "hook-plugin",
                semver::Version::new(1, 0, 0),
                tower_agent_plugin::PluginKind::Static,
            ),
            calls: Arc::clone(&calls),
        }))
        .unwrap();
        host.resolve_and_apply().unwrap();
        host.shutdown_async().await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn dynamic_vfs_requires_vfs_permission() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(UiState::new(), PluginRegistry::new());
        host.set_permissions("demo", ScriptPermissions::deny_all());
        host.set_vfs_workspace(Workspace::local(dir.path()).unwrap(), true);
        let result = host
            .dispatch(call("demo", "vfs_layout", Vec::new()))
            .await;
        assert!(result.is_err());
    }
}
