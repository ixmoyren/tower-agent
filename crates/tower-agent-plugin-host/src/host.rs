//! 宿主能力中心：静态 / 动态 / JIT 三类插件共享的注册表、工具目录、UI、exec 路由、
//! 权限、Hook 与 KV 状态。
//!
//! 具体解释器（monty / rquickjs）只做**执行**，通过 [`Host`] 暴露的能力面回调宿主；
//! CLI、axum 以及任何 tower 宿主共享同一份实现，不再各自维护 `ModManager` 式的聚合器。

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_util::StreamExt as _;
use semver::Version;
use serde_json::{Value, json};
use tower_agent_core::{
    AgentTool, AgentToolResult, Panel, PanelAnchor, StatusSegment, ToolRenderer, UiState,
};
use tower_agent_plugin::{
    CapabilityId, HostApi, Permission, PermissionPolicy, PluginContext, PluginError, PluginId,
    PluginKind, PluginRegistry, PluginShutdownFailure, ShadowedPlugin, StaticPlugin,
};
use tower_agent_plugin_sdk::codemode::{
    Capability, CapabilityError, CapabilitySurface, ExecOptions, ScriptHookRegistry,
    ScriptPermissions,
};
use tower_agent_provider::{Arguments, ContentBlock, ToolCall};
use tower_agent_runtime::ToolCallRequest;

use crate::bridge::host_bridge;

pub use tower_agent_plugin_sdk::jit::{HostCall, ShadowedTool};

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
    /// 供动态插件查询的执行根（FUSE 挂载点 / 宿主目录）。
    workspace_root: Mutex<Option<std::path::PathBuf>>,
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
        Arc::new(Self {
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
            closed: AtomicBool::new(false),
        })
    }

    /// 共享的 UI 状态（前端据此渲染插件贡献）。
    #[must_use]
    pub fn ui(&self) -> UiState {
        self.ui.clone()
    }

    /// 设置插件可见的执行根（FUSE 挂载点或宿主工作区目录）。
    ///
    /// 动态插件（如 `shell`）通过宿主函数 `workspace_root` 查询它，从而在
    /// 挂载点里执行命令，而不是在进程 cwd 里。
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
        self.resolve_inspect(|_context| ()).map(|(tools, ())| tools)
    }

    /// 解析、安装，并在丢弃 [`PluginContext`] 前回调一次（组装层提取 provider/storage）。
    pub fn resolve_inspect<R>(
        &self,
        inspect: impl FnOnce(&PluginContext) -> R,
    ) -> Result<(Vec<AgentTool>, R), PluginError> {
        let (tools, sources, shadows, protected_plugins, inspected) = {
            let registry = self.registry.lock().expect("registry poisoned");
            let resolution = registry.resolve()?;
            let shadows = resolution.shadows().to_vec();
            let protected_plugins: BTreeSet<String> =
                registry.protected_names().into_iter().collect();
            let context = resolution.install()?;
            (
                context.tools().to_vec(),
                context.tool_sources().to_vec(),
                shadows,
                protected_plugins,
                inspect(&context),
            )
        };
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
                eprintln!("[plugin {}] {message}", call.plugin);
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
        let failures = self.registry.lock().expect("registry poisoned").shutdown();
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
            self.resolve_and_apply()?;
        }
        Ok(loaded)
    }

    /// 从 `dirs` 的 config 目录（`tower-agent/plugins`）安装动态插件。
    ///
    /// # Safety
    ///
    /// 同上：库会被加载并执行。
    #[allow(unsafe_code)]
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
