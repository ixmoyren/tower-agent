//! JIT 运行时：把 monty 脚本作为 `PluginKind::Jit` 载荷交给共享的 [`Host`]，让静态 /
//! 动态 / JIT 三种形态共用同一套**解析规则**（覆盖 / 依赖 / 版本 / 遮蔽）。
//!
//! 关键点：注册表、工具目录、UI、exec、权限与 Hook 都由 [`Host`] 持有；本类型只负责
//! 沙箱池、脚本生命周期、持久化与 monty 专有的宿主函数（`on` / `tool_register`）。
//! 每次 mod 增删改都会通过 `Host` 重新解析并回写工具表与工具目录。

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_util::future::BoxFuture;
use monty_types::OsFunctionCall;
use semver::{Version, VersionReq};
use serde_json::{Value, json};

use tower_agent_core::{AgentTool, UiState};
use tower_agent_plugin_sdk::jit::{
    HostCall, JitHostServices, JitScriptOptions, JitSummary, JitWriteOptions, ShadowedTool,
};
use tower_agent_plugin_sdk::jit_host::JitHost;
use tower_agent_plugin_sdk::vfs::{ExecutionRoot, Workspace};

/// monty `/work` 执行根的来源。
#[derive(Debug, Clone)]
pub enum WorkspaceMount {
    /// 直接使用宿主目录。
    Direct(PathBuf),
    /// 物化出的临时目录（改动需要 `flush_materialized_workspace` 写回）。
    Materialized(PathBuf),
}

impl WorkspaceMount {
    /// 宿主路径。
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Direct(path) | Self::Materialized(path) => path,
        }
    }

    /// 是否是物化副本。
    #[must_use]
    pub fn is_materialized(&self) -> bool {
        matches!(self, Self::Materialized(_))
    }
}

use tower_agent_plugin_sdk::codemode::{
    Capability, CodemodeRequest, CodemodeResult, ScriptHookEvent, ScriptHookHandler,
    ScriptHookRegistry, ScriptPermissions, ScriptRuntimeError,
};
use tower_agent_plugin_sdk::storage::{ConfigScope, Storage};
use tower_agent_plugin_sdk::{
    CapabilityId, HostApi, PermissionPolicy, PluginContext, PluginError, PluginKind,
    PluginManifest, PluginRegistry, PluginShutdownFailure, ShadowedPlugin, StaticPlugin,
};

use crate::{
    host::MontyHost,
    plugin::MontyPlugin,
    sandbox::SandboxPool,
    tool::{ModTool, ToolSpec},
    wire,
};

/// 池里默认保留的空闲沙箱数。
const DEFAULT_POOL_SIZE: usize = 4;
static CODEMODE_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// JIT 运行时的保留名字（`jit_*` 作者工具，来自 SDK 的 JIT 宿主）。
pub const RESERVED_NAMES: [&str; 6] = tower_agent_plugin_sdk::jit::AUTHORING_TOOL_NAMES;

/// JIT 宿主地基的插件名（注册表里带 `protected` 标记）。
pub const JIT_RUNTIME_PLUGIN: &str = "agent-jit";

/// 名字是否被 JIT 运行时保留。
#[must_use]
pub fn is_reserved_name(name: &str) -> bool {
    RESERVED_NAMES.contains(&name)
}

/// JIT 宿主地基的清单：protected，提供 `tool.jit_*` 与 `jit.run`。
#[must_use]
pub fn jit_runtime_manifest() -> PluginManifest {
    tower_agent_plugin_sdk::jit_host::authoring_manifest()
}

/// 一个 mod 的权限（共享能力层里的 `ScriptPermissions`）。
pub type ModPermissions = ScriptPermissions;

/// 写一个 mod 时的选项（语言无关）。
pub type ModOptions = JitWriteOptions;

/// 将 JIT 插件写入持久存储的选项。
pub type ScriptWriteOptions = JitScriptOptions;

/// 一个已加载 JIT 脚本的摘要。
pub type ModSummary = JitSummary;

/// 一项生效的持久化脚本。
pub type ScriptSummary = tower_agent_plugin_sdk::jit::ScriptSummary;
/// monty 运行时：沙箱池、JIT 脚本生命周期与持久化，以及 monty 专有的宿主函数。
///
/// 宿主能力（工具表、UI、exec、权限、Hook、KV、动态插件）全部在 [`Host`] 里；本类型
/// 通过组合共享它，因此 CLI / axum 等宿主只需要一个 `Arc<Host>`。
pub struct ModManager {
    services: Arc<dyn JitHostServices>,
    /// 文件系统权威：monty 只通过宿主访问工作区，不再维护独立的权限模型。
    workspace: Workspace,
    jit: OnceLock<Arc<JitHost>>,
    pool: Arc<SandboxPool>,
    mods: Mutex<BTreeMap<String, Arc<MontyPlugin>>>,
    specs: Mutex<BTreeMap<String, Vec<ToolSpec>>>,
    requires: Mutex<BTreeMap<String, Vec<String>>>,
    closed: AtomicBool,
    self_weak: OnceLock<Weak<ModManager>>,
    /// 执行根；`Materialized` 时由它持有临时目录，必须最后 drop。
    execution_root: Mutex<Option<ExecutionRoot>>,
    /// 文件系统覆盖：`set_root` 用本地 Workspace；`None` 表示用主工作区。
    fs_workspace: Mutex<Option<Workspace>>,
    active_scripts: Mutex<usize>,
    active_scripts_cv: std::sync::Condvar,
}

impl std::fmt::Debug for ModManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModManager")
            .field("mods", &self.list())
            .field("idle_sandboxes", &self.pool.idle_count())
            .finish_non_exhaustive()
    }
}

impl ModManager {
    /// 执行一段生成的 monty/Python 程序，但不将其安装为持久 JIT 插件。
    pub async fn execute_codemode(
        self: &Arc<Self>,
        request: CodemodeRequest,
    ) -> Result<CodemodeResult, ScriptRuntimeError> {
        if !matches!(request.language.as_str(), "python" | "monty") {
            return Err(ScriptRuntimeError::Unsupported {
                mode: tower_agent_plugin_sdk::codemode::ScriptMode::Codemode,
                language: request.language,
            });
        }
        let sequence = CODEMODE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("__codemode_{sequence}");
        self.set_permissions(&name, request.permissions);
        let adapter = Arc::new(ModHostAdapter {
            manager: Arc::downgrade(self),
            plugin: name.clone(),
        });
        let manifest = PluginManifest::new(name.clone(), Version::new(0, 0, 0), PluginKind::Jit);
        let plugin = MontyPlugin::load(manifest, request.source, adapter, Arc::clone(&self.pool))
            .map_err(monty_runtime_error)?;
        let result = match request.timeout_ms {
            Some(timeout_ms) => {
                match tokio::time::timeout(
                    std::time::Duration::from_millis(timeout_ms),
                    plugin.run_codemode(plugin.code().as_str()),
                )
                .await
                {
                    Ok(result) => result.map_err(monty_runtime_error),
                    Err(_) => Err(ScriptRuntimeError::Execution {
                        interpreter: "monty".to_owned(),
                        message: format!("codemode timed out after {timeout_ms} ms"),
                    }),
                }
            }
            None => plugin
                .run_codemode(plugin.code().as_str())
                .await
                .map_err(monty_runtime_error),
        };
        let _ = plugin.stop();
        let _ = plugin.unload();
        self.services.remove_permissions(&name);
        result.map(|value| CodemodeResult {
            value,
            diagnostics: Vec::new(),
        })
    }

    /// 在宿主能力端口上构造 monty 运行时。
    ///
    /// JIT 宿主（持久化 / 作者工具 / 注册表）由 [`JitHost`] 提供；调用方随后用
    /// [`ModManager::attach_jit`] 接上，并把本运行时注册进 JIT 宿主。
    #[must_use]
    pub fn runtime(services: Arc<dyn JitHostServices>, workspace: Workspace) -> Arc<Self> {
        let manager = Arc::new(Self {
            services,
            workspace,
            jit: OnceLock::new(),
            pool: crate::sandbox::new_pool(DEFAULT_POOL_SIZE),
            mods: Mutex::new(BTreeMap::new()),
            specs: Mutex::new(BTreeMap::new()),
            requires: Mutex::new(BTreeMap::new()),
            closed: AtomicBool::new(false),
            self_weak: OnceLock::new(),
            execution_root: Mutex::new(None),
            fs_workspace: Mutex::new(None),
            active_scripts: Mutex::new(0),
            active_scripts_cv: std::sync::Condvar::new(),
        });
        let _ = manager.self_weak.set(Arc::downgrade(&manager));
        manager
    }

    /// 接上共享 JIT 宿主。
    pub fn attach_jit(&self, jit: Arc<JitHost>) {
        let _ = self.jit.set(jit);
    }

    fn jit(&self) -> Arc<JitHost> {
        self.jit
            .get()
            .cloned()
            .expect("monty runtime is not attached to a JIT host")
    }

    /// 注册一个静态插件并立刻重新解析安装（宿主中心负责回滚与工具目录回写）。
    pub fn register_static_plugin(&self, plugin: Arc<dyn StaticPlugin>) -> Result<(), PluginError> {
        self.services.register_static_plugin(plugin)
    }

    /// 共享的 UI 状态（前端据此渲染插件贡献）。
    #[must_use]
    pub fn ui(&self) -> UiState {
        self.services.ui()
    }

    /// 宿主能力表（含内置工具与解析出来的插件工具）。
    #[must_use]
    pub fn host_api(&self) -> HostApi {
        self.services.host_api()
    }

    /// 注入两个脚本引擎共用的宿主能力面。
    pub fn set_capability_surface(
        &self,
        surface: Arc<dyn tower_agent_plugin_sdk::codemode::CapabilitySurface>,
    ) {
        self.services.set_capability_surface(surface);
    }

    /// 移除当前注入的宿主能力面。
    pub fn clear_capability_surface(&self) {
        self.services.clear_capability_surface();
    }

    /// 解析并安装当前注册表：回写工具表与工具目录，返回工具集。
    pub fn resolve_and_apply(&self) -> Result<Vec<AgentTool>, PluginError> {
        self.services.resolve_and_apply()
    }

    /// 当前工具目录（最近一次成功解析 + 安装的结果）。
    #[must_use]
    pub fn tools(&self) -> Vec<AgentTool> {
        self.services.tools()
    }

    /// 当前解析产生的遮蔽记录（诊断 `/plugins` 用）。
    #[must_use]
    pub fn shadows(&self) -> Vec<ShadowedPlugin> {
        self.services.shadows()
    }

    /// 当前解析产生的**工具级**遮蔽记录（同名工具被覆盖）。
    #[must_use]
    pub fn shadowed_tools(&self) -> Vec<ShadowedTool> {
        self.services.shadowed_tools()
    }

    /// 当前工作区。
    #[must_use]
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// 把工作区的执行根设置为 monty 的 `/work`。
    ///
    /// 这里只做路径映射，不做权限判断；读写权限由 `Workspace`/挂载层决定。
    pub fn mount_workspace(&self) -> Result<(), PluginError> {
        let root = self
            .workspace
            .execution_root()
            .map_err(|error| PluginError::Load {
                plugin: "workspace".to_owned(),
                message: error.to_string(),
            })?;
        *self.execution_root.lock().expect("execution root poisoned") = Some(root);
        *self.fs_workspace.lock().expect("fs workspace poisoned") = None;
        Ok(())
    }

    /// 把工作区挂到 monty 的 `/work`；非本地工作区会物化成临时目录。
    ///
    /// [`mount_workspace`] 只能处理本地单根工作区；这里在失败时回退到
    /// [`Workspace::materialize_execution_root`]，让 Memory / 多挂载工作区也能
    /// 执行脚本。物化副本的改动需要调用方在合适时机 `flush_back`，返回的
    /// [`WorkspaceMount`] 说明执行根来源与路径。
    pub async fn mount_workspace_or_materialize(&self) -> Result<WorkspaceMount, PluginError> {
        let root = match self.workspace.execution_root() {
            Ok(root) => root,
            Err(_) => self
                .workspace
                .materialize_execution_root(tower_agent_plugin_sdk::vfs::MaterializeOptions::writable())
                .await
                .map_err(|error| PluginError::Load {
                    plugin: "workspace".to_owned(),
                    message: error.to_string(),
                })?,
        };
        let mount = match &root {
            ExecutionRoot::Direct(path) => WorkspaceMount::Direct(path.clone()),
            ExecutionRoot::Materialized(materialized) => {
                WorkspaceMount::Materialized(materialized.path().to_path_buf())
            }
        };
        *self.execution_root.lock().expect("execution root poisoned") = Some(root);
        *self.fs_workspace.lock().expect("fs workspace poisoned") = None;
        Ok(mount)
    }

    /// 把物化副本的改动写回工作区。
    ///
    /// 执行根不是物化副本（`Direct`/`Materialized`）时返回 `Ok(None)`。
    pub async fn flush_materialized_workspace(
        &self,
    ) -> Result<Option<tower_agent_plugin_sdk::vfs::MaterializeReport>, PluginError> {
        // 先取出克隆再释放锁：`MaterializedWorkspace` 是 cheap clone，
        // 避免把 `MutexGuard` 带过 await 点。
        let materialized = {
            let roots = self.execution_root.lock().expect("execution root poisoned");
            match roots.as_ref() {
                Some(ExecutionRoot::Materialized(materialized)) => Some(materialized.clone()),
                _ => None,
            }
        };
        let Some(materialized) = materialized else {
            return Ok(None);
        };
        materialized
            .flush_back()
            .await
            .map(Some)
            .map_err(|error| PluginError::Load {
                plugin: "workspace".to_owned(),
                message: error.to_string(),
            })
    }

    /// 设置执行根；供测试和 JIT 自定义工作区使用。
    pub fn set_root(&self, host_path: impl AsRef<Path>) -> Result<(), PluginError> {
        let root = std::fs::canonicalize(host_path.as_ref()).map_err(|error| PluginError::Load {
            plugin: "workspace".to_owned(),
            message: error.to_string(),
        })?;
        let workspace = Workspace::local(&root).map_err(|error| PluginError::Load {
            plugin: "workspace".to_owned(),
            message: error.to_string(),
        })?;
        *self.fs_workspace.lock().expect("fs workspace poisoned") = Some(workspace);
        *self.execution_root.lock().expect("execution root poisoned") =
            Some(ExecutionRoot::Direct(root));
        Ok(())
    }

    /// 预热沙箱池：编译组件并预先创建 `instances` 个实例。
    pub fn warmup(&self, instances: usize) -> Result<(), PluginError> {
        self.pool
            .warmup(instances)
            .map_err(crate::sandbox::to_plugin_error)
    }

    /// 在当前运行时后台预热（没有运行时则跳过，首次使用再惰性编译）。
    pub fn spawn_warmup(self: &Arc<Self>) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let this = Arc::clone(self);
            handle.spawn_blocking(move || {
                let _ = this.warmup(2);
            });
        }
    }

    /// 当前空闲沙箱数（测试/诊断用）。
    #[must_use]
    pub fn idle_sandboxes(&self) -> usize {
        self.pool.idle_count()
    }

    /// 接入持久脚本存储及当前项目作用域。
    pub fn set_script_store(&self, store: Arc<dyn Storage>, project: ConfigScope) {
        self.jit().set_store(store, project);
    }

    /// 断开持久脚本存储；此后脚本只存在于当前进程中。
    pub fn clear_script_store(&self) {
        self.jit().clear_store();
    }

    /// 接入存储后供作者工具使用的当前项目作用域。
    #[must_use]
    pub fn script_project_scope(&self) -> Option<ConfigScope> {
        self.jit().script_project_scope()
    }

    /// 列出生效的已存储脚本以及仅存在于当前进程的脚本。
    pub async fn list_scripts(&self) -> Result<Vec<ScriptSummary>, PluginError> {
        self.jit().list_scripts().await
    }

    /// 将已加载脚本标记为在持久存储中启用。
    pub async fn persist_script(
        &self,
        name: &str,
        scope: Option<ConfigScope>,
    ) -> Result<(), PluginError> {
        self.jit().persist_script(name, scope).await
    }

    /// 从选定作用域删除脚本并卸载它。
    pub async fn remove_script(
        &self,
        name: &str,
        scope: Option<ConfigScope>,
    ) -> Result<bool, PluginError> {
        self.jit().remove_script(name, scope).await
    }

    /// 丢弃当前项目中的脚本并卸载它。
    pub async fn discard_script(&self, name: &str) -> Result<bool, PluginError> {
        self.jit().discard_script(name).await
    }

    /// 从存储加载已启用脚本，项目记录覆盖用户记录。
    pub async fn load_persisted(self: &Arc<Self>) -> usize {
        self.jit().load_persisted().await
    }

    /// 在统一注册表上执行一次宿主操作（例如动态插件加载器直接注册插件）。
    ///
    /// 调用方完成注册后应自行调用 [`Self::resolve_and_apply`]。
    pub fn with_registry_mut<R>(&self, operation: impl FnOnce(&mut PluginRegistry) -> R) -> R {
        let mut operation = Some(operation);
        let mut result = None;
        self.services.with_registry(&mut |registry| {
            if let Some(operation) = operation.take() {
                result = Some(operation(registry));
            }
        });
        result.expect("registry operation ran")
    }

    /// 设置某个 mod 的权限（默认在安装时写入）。
    pub fn set_permissions(&self, name: &str, permissions: ModPermissions) {
        self.services.set_permissions(name, permissions);
    }

    /// 替换会话权限策略，用于脚本 [`ScriptPermissions`] 中未持久化的能力。
    pub fn set_permission_policy(&self, policy: PermissionPolicy) {
        self.services.set_permission_policy(policy);
    }

    /// 接入脚本 `on(...)` 注册所使用的会话 Hook 注册表。
    pub fn set_hook_registry(&self, registry: Arc<ScriptHookRegistry>) {
        self.services.set_hook_registry(registry);
    }

    fn hook_registry(&self) -> Option<Arc<ScriptHookRegistry>> {
        self.services.hook_registry()
    }

    /// 取某个 mod 的权限（没有记录时返回默认权限）。
    #[must_use]
    pub fn permissions(&self, name: &str) -> ModPermissions {
        self.services.permissions(name)
    }

    fn authorize(&self, script: &str, capability: Capability) -> Result<(), String> {
        let permissions = self.services.permissions(script);
        self.services
            .authorize_with(script, &permissions, capability)
    }

    /// 当前所有 mod 的摘要（按名字排序）。
    #[must_use]
    pub fn list(&self) -> Vec<ModSummary> {
        let mods = self.mods.lock().expect("mods poisoned");
        let specs = self.specs.lock().expect("mod specs poisoned");
        mods.iter()
            .map(|(name, plugin)| {
                let mut tool_names: Vec<String> = specs
                    .get(name)
                    .map(|specs| specs.iter().map(|spec| spec.name.clone()).collect())
                    .unwrap_or_default();
                tool_names.sort();
                ModSummary {
                    name: name.clone(),
                    tools: tool_names,
                    code_len: plugin.code().len(),
                }
            })
            .collect()
    }

    /// 写一个 mod：不存在则创建，已存在则热重载。
    /// 写一个 mod：不存在则创建，已存在则热重载。
    pub async fn write(
        self: &Arc<Self>,
        name: &str,
        code: &str,
    ) -> Result<ModSummary, PluginError> {
        self.jit()
            .write_script(name, code, JitScriptOptions::default())
            .await
    }

    /// 通过持久存储写入脚本，并在启用时安装它。
    pub async fn write_script(
        self: &Arc<Self>,
        name: &str,
        code: &str,
        options: ScriptWriteOptions,
    ) -> Result<ModSummary, PluginError> {
        self.jit().write_script(name, code, options).await
    }

    /// 写一个 mod，并指定权限与依赖（不写入持久存储）。
    pub async fn write_with_options(
        self: &Arc<Self>,
        name: &str,
        code: &str,
        options: ModOptions,
    ) -> Result<ModSummary, PluginError> {
        self.jit().write(name, code, options).await
    }

    /// 热重载一个已存在的 mod（失败保留旧版本）。
    pub async fn reload(
        self: &Arc<Self>,
        name: &str,
        code: &str,
    ) -> Result<ModSummary, PluginError> {
        self.jit()
            .write(name, code, JitWriteOptions::default())
            .await
    }

    /// 移除一个 mod：卸载插件并让 JIT 宿主移除注册与权限。返回是否真的移除了。
    pub fn remove(&self, name: &str) -> Result<bool, PluginError> {
        let plugin = self.mods.lock().expect("mods poisoned").remove(name);
        let Some(plugin) = plugin else {
            return Ok(false);
        };
        self.take_specs(name);
        self.take_requires(name);
        self.services.remove_permissions(name);
        if let Some(registry) = self.hook_registry() {
            registry.unregister_owner(&format!("monty:{name}"));
        }
        let _ = plugin.stop();
        let _ = plugin.unload();
        self.jit().forget(name);
        Ok(true)
    }

    /// 停止 monty 运行时（JIT 脚本）并关闭共享 JIT 宿主。
    ///
    /// 调用方应先完成 agent 请求排空。本方法幂等，返回全部插件关闭失败。
    pub fn shutdown(&self) -> Vec<PluginShutdownFailure> {
        let mut failures = self.shutdown_runtime();
        failures.extend(self.jit().shutdown());
        failures
    }

    /// 只停止 monty 运行时（由 `JitRuntime::shutdown` 调用，不递归回 JIT 宿主）。
    pub fn shutdown_runtime(&self) -> Vec<PluginShutdownFailure> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Vec::new();
        }
        // 等待在途脚本结束；shutdown 是同步接口，给一个有限等待，避免 Hook 永久卡住。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut active = self.active_scripts.lock().expect("active scripts poisoned");
        while *active > 0 {
            let now = std::time::Instant::now();
            if now >= deadline {
                tracing::warn!(active = *active, "monty shutdown: scripts still running");
                break;
            }
            let (guard, _) = self
                .active_scripts_cv
                .wait_timeout(active, deadline - now)
                .expect("active scripts poisoned");
            active = guard;
        }
        drop(active);
        let names = self
            .mods
            .lock()
            .expect("mods poisoned")
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let mut failures = Vec::new();
        for name in names {
            if let Err(error) = self.remove(&name) {
                failures.push(PluginShutdownFailure {
                    plugin: name,
                    message: error.to_string(),
                });
            }
        }
        failures
    }

    fn ensure_open(&self) -> Result<(), PluginError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(PluginError::Install {
                plugin: "agent-monty".to_owned(),
                message: "JIT runtime is shutting down".to_owned(),
            });
        }
        Ok(())
    }

    /// 创建并安装一个新 mod（构造 → `activate` → 进注册表 → 解析安装）。
    /// 加载一个新脚本（只更新运行时状态；注册与持久化由 `JitHost` 负责）。
    pub async fn load_script(
        self: &Arc<Self>,
        name: &str,
        code: &str,
        requires: Vec<String>,
    ) -> Result<Vec<String>, PluginError> {
        self.ensure_open()?;
        if self.mods.lock().expect("mods poisoned").contains_key(name) {
            return Err(PluginError::Install {
                plugin: name.to_string(),
                message: "script is already loaded".to_owned(),
            });
        }
        self.take_specs(name);
        let plugin = self.build_plugin(name, code).await?;
        self.set_requires(name, requires);
        let tools = self.tools_for(name);
        self.mods
            .lock()
            .expect("mods poisoned")
            .insert(name.to_string(), plugin);
        Ok(tools)
    }

    /// 热重载一个已加载脚本（校验失败时保留旧版本）。
    pub async fn reload_script(
        self: &Arc<Self>,
        name: &str,
        code: &str,
    ) -> Result<Vec<String>, PluginError> {
        self.ensure_open()?;
        let plugin = self
            .mods
            .lock()
            .expect("mods poisoned")
            .get(name)
            .cloned()
            .ok_or_else(|| mod_error(name, "unknown JIT plugin"))?;
        if let Some(registry) = self.hook_registry() {
            registry.unregister_owner(&format!("monty:{name}"));
        }
        self.take_specs(name);
        plugin.reload_checked(code).await?;
        Ok(self.tools_for(name))
    }

    /// 卸载一个脚本；返回是否真的存在。
    pub fn unload_script(&self, name: &str) -> Result<bool, PluginError> {
        let Some(plugin) = self.mods.lock().expect("mods poisoned").remove(name) else {
            return Ok(false);
        };
        self.take_specs(name);
        self.take_requires(name);
        if let Some(registry) = self.hook_registry() {
            registry.unregister_owner(&format!("monty:{name}"));
        }
        let _ = plugin.stop();
        let _ = plugin.unload();
        Ok(true)
    }

    /// 构造注册表载荷（JIT 插件进入统一解析）。
    #[must_use]
    pub fn plugin_payload(&self, name: &str) -> Option<Arc<dyn StaticPlugin>> {
        let plugin = self
            .mods
            .lock()
            .expect("mods poisoned")
            .get(name)
            .cloned()?;
        let specs = self
            .specs
            .lock()
            .expect("mod specs poisoned")
            .get(name)
            .cloned()
            .unwrap_or_default();
        let requires = self
            .requires
            .lock()
            .expect("mod requires poisoned")
            .get(name)
            .cloned()
            .unwrap_or_default();
        Some(Arc::new(ModJitPlugin {
            manifest: jit_manifest(name, &requires, &specs),
            plugin,
            specs,
        }))
    }

    /// 某个脚本当前提供的工具名。
    #[must_use]
    pub fn tools_for(&self, name: &str) -> Vec<String> {
        self.specs
            .lock()
            .expect("mod specs poisoned")
            .get(name)
            .map(|specs| specs.iter().map(|spec| spec.name.clone()).collect())
            .unwrap_or_default()
    }

    async fn build_plugin(
        self: &Arc<Self>,
        name: &str,
        code: &str,
    ) -> Result<Arc<MontyPlugin>, PluginError> {
        let manifest = PluginManifest::new(name, Version::new(1, 0, 0), PluginKind::Jit);
        let adapter = Arc::new(ModHostAdapter {
            manager: Arc::downgrade(self),
            plugin: name.to_string(),
        });
        let plugin = Arc::new(MontyPlugin::load(
            manifest,
            code,
            adapter,
            Arc::clone(&self.pool),
        )?);
        if let Err(error) = plugin.activate().await {
            self.take_specs(name);
            if let Some(registry) = self.hook_registry() {
                registry.unregister_owner(&format!("monty:{name}"));
            }
            return Err(error);
        }
        Ok(plugin)
    }

    fn set_requires(&self, name: &str, requires: Vec<String>) {
        self.requires
            .lock()
            .expect("mod requires poisoned")
            .insert(name.to_string(), requires);
    }

    fn take_requires(&self, name: &str) -> Vec<String> {
        self.requires
            .lock()
            .expect("mod requires poisoned")
            .remove(name)
            .unwrap_or_default()
    }

    fn take_specs(&self, name: &str) -> Vec<ToolSpec> {
        self.specs
            .lock()
            .expect("mod specs poisoned")
            .remove(name)
            .unwrap_or_default()
    }

    /// 派发一次宿主调用（由 [`ModHostAdapter`] 调用）。
    pub async fn dispatch(&self, call: HostCall) -> Result<Value, String> {
        match call.function.as_str() {
            // monty 专有：把脚本函数登记成工具，或登记脚本 Hook。
            "tool_register" | "tool_unregister" => {
                self.authorize(&call.plugin, Capability::RegisterTools)?;
                if call.function == "tool_register" {
                    self.host_tool_register(&call)
                } else {
                    self.host_tool_unregister(&call)
                }
            }
            "on" | "register_hook" => {
                self.authorize(&call.plugin, Capability::Hooks)?;
                if !call.setup {
                    return Ok(Value::Null);
                }
                let event = arg_str(&call, 0, "event")
                    .and_then(ScriptHookEvent::parse)
                    .ok_or("on requires event `tool_call` or `tool_result`")?;
                let function =
                    arg_str(&call, 1, "handler").ok_or("on requires (event, handler)")?;
                if !is_python_identifier(function) {
                    return Err(format!(
                        "hook handler `{function}` must be a Python identifier"
                    ));
                }
                let registry = self
                    .hook_registry()
                    .ok_or("script hook registry is not configured by the host")?;
                registry.register(
                    format!("monty:{}", call.plugin),
                    event,
                    Arc::new(MontyScriptHook {
                        manager: self.self_weak.get().cloned().unwrap_or_default(),
                        plugin: call.plugin.clone(),
                        function: function.to_owned(),
                    }),
                );
                Ok(Value::Null)
            }
            // 其余（exec / tool_* / state / ui / log …）都是宿主能力，交给 Host。
            _ => self.services.dispatch(call).await,
        }
    }

    /// 服务一次 OS 调用（由 [`ModHostAdapter::handle_os_call`] 调用）。
    async fn handle_os_call(&self, plugin: &str, call_json: &str) -> String {
        let _ = plugin;
        let call: OsFunctionCall = match serde_json::from_str(call_json) {
            Ok(call) => call,
            Err(error) => {
                return wire::error_result(monty_types::MontyException::new(
                    monty_types::ExcType::RuntimeError,
                    Some(format!("invalid os-call payload: {error}")),
                ))
                .to_string();
            }
        };
        let workspace = self
            .fs_workspace
            .lock()
            .expect("fs workspace poisoned")
            .clone()
            .unwrap_or_else(|| self.workspace.clone());
        match crate::fs::handle(&workspace, &call).await {
            Some(Ok(value)) => wire::return_result(&value).to_string(),
            Some(Err(error)) => wire::error_result(error).to_string(),
            None => wire::NOT_HANDLED.to_string(),
        }
    }

    fn host_tool_register(&self, call: &HostCall) -> Result<Value, String> {
        if !call.setup {
            // 非安装期调用（每次工具调用都会重跑脚本）直接忽略，避免重复注册。
            return Ok(Value::Null);
        }
        let name = arg_str(call, 0, "name").ok_or("tool_register requires (name, function)")?;
        let function =
            arg_str(call, 1, "function").ok_or("tool_register requires (name, function)")?;
        let description = arg_str(call, 2, "description").unwrap_or_default();
        let parameters = call
            .positional_or_kwarg(3, "parameters")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object" }));
        let spec = ToolSpec {
            name: name.to_string(),
            function: function.to_string(),
            description: description.to_string(),
            parameters,
        };
        let mut specs = self.specs.lock().expect("mod specs poisoned");
        let entry = specs.entry(call.plugin.clone()).or_default();
        entry.retain(|existing| existing.name != spec.name);
        entry.push(spec);
        Ok(Value::Null)
    }

    fn host_tool_unregister(&self, call: &HostCall) -> Result<Value, String> {
        if !call.setup {
            return Ok(Value::Null);
        }
        let name = arg_str(call, 0, "name").ok_or("tool_unregister requires (name)")?;
        let mut specs = self.specs.lock().expect("mod specs poisoned");
        if let Some(entry) = specs.get_mut(&call.plugin) {
            entry.retain(|spec| spec.name != name);
        }
        Ok(Value::Null)
    }
}

/// 一个 JIT（monty）插件的注册表载荷：声明 `tool.<name>` 并把工具装进上下文。
struct ModJitPlugin {
    manifest: PluginManifest,
    plugin: Arc<MontyPlugin>,
    specs: Vec<ToolSpec>,
}

impl StaticPlugin for ModJitPlugin {
    fn manifest(&self) -> PluginManifest {
        self.manifest.clone()
    }

    fn install(&self, context: &mut PluginContext) -> Result<(), PluginError> {
        for spec in &self.specs {
            let tool = ModTool::new(Arc::clone(&self.plugin), spec.clone()).into_agent_tool();
            context.register_tool(tool);
        }
        Ok(())
    }

    fn shutdown(&self) -> Result<(), PluginError> {
        self.plugin.stop()
    }
}

/// 构造 JIT 插件清单：kind = Jit，provides = 它注册的工具，requires = 声明的宿主能力。
fn jit_manifest(name: &str, requires: &[String], specs: &[ToolSpec]) -> PluginManifest {
    let mut manifest = PluginManifest::new(name, Version::new(1, 0, 0), PluginKind::Jit);
    for spec in specs {
        manifest = manifest.providing(
            CapabilityId::new("tool", spec.name.clone()),
            Version::new(1, 0, 0),
        );
    }
    for required in requires {
        if let Some(capability) = CapabilityId::parse(required) {
            manifest = manifest.requiring(capability, VersionReq::STAR);
        }
    }
    manifest
}

/// 每个 mod 的宿主适配器：把调用转交给 [`ModManager`]。
struct ModHostAdapter {
    manager: Weak<ModManager>,
    plugin: String,
}

struct MontyScriptHook {
    manager: Weak<ModManager>,
    plugin: String,
    function: String,
}

impl ScriptHookHandler for MontyScriptHook {
    fn invoke(
        &self,
        _event: ScriptHookEvent,
        payload: Value,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let manager = self.manager.upgrade();
        let plugin = self.plugin.clone();
        let function = self.function.clone();
        Box::pin(async move {
            let manager = manager.ok_or_else(|| "JIT host is gone".to_owned())?;
            let plugin = manager
                .mods
                .lock()
                .expect("mods poisoned")
                .get(&plugin)
                .cloned()
                .ok_or_else(|| format!("JIT plugin `{plugin}` is unloaded"))?;
            plugin
                .call_function(&function, &payload)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

impl MontyHost for ModHostAdapter {
    fn begin_script(&self) {
        if let Some(manager) = self.manager.upgrade() {
            *manager
                .active_scripts
                .lock()
                .expect("active scripts poisoned") += 1;
        }
    }

    fn end_script(&self) {
        if let Some(manager) = self.manager.upgrade() {
            let mut active = manager
                .active_scripts
                .lock()
                .expect("active scripts poisoned");
            *active = active.saturating_sub(1);
            manager.active_scripts_cv.notify_all();
        }
    }

    fn dispatch(&self, call: HostCall) -> BoxFuture<'static, Result<Value, String>> {
        let manager = self.manager.upgrade();
        let plugin = self.plugin.clone();
        Box::pin(async move {
            let Some(manager) = manager else {
                return Err(format!("mod `{plugin}` host is gone"));
            };
            manager.dispatch(call).await
        })
    }

    fn handle_os_call(&self, call_json: String) -> BoxFuture<'static, String> {
        let manager = self.manager.upgrade();
        let plugin = self.plugin.clone();
        Box::pin(async move {
            match manager {
                Some(manager) => manager.handle_os_call(&plugin, &call_json).await,
                None => wire::NOT_HANDLED.to_string(),
            }
        })
    }
}

fn monty_runtime_error(error: PluginError) -> ScriptRuntimeError {
    ScriptRuntimeError::Execution {
        interpreter: "monty".to_owned(),
        message: error.to_string(),
    }
}

/// 位置参数或关键字参数里的字符串。
fn arg_str<'a>(call: &'a HostCall, index: usize, name: &str) -> Option<&'a str> {
    call.positional_or_kwarg(index, name)
        .and_then(Value::as_str)
}

fn mod_error(name: &str, message: impl Into<String>) -> PluginError {
    PluginError::Load {
        plugin: name.to_string(),
        message: message.into(),
    }
}

fn is_python_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

#[cfg(test)]
mod workspace_mount_tests {
    use std::sync::Arc;

    use tower_agent_plugin_sdk::PluginRegistry;
    use tower_agent_plugin_sdk::jit::JitHostServices;
    use tower_agent_plugin_sdk::vfs::{VfsPath, Workspace};

    use super::{ModManager, WorkspaceMount};

    fn manager_with(workspace: Workspace) -> Arc<ModManager> {
        let host = tower_agent_plugin_host::Host::new(
            tower_agent_core::UiState::new(),
            PluginRegistry::new(),
        );
        let services: Arc<dyn JitHostServices> = host;
        ModManager::runtime(services, workspace)
    }

    #[tokio::test]
    async fn local_workspace_stays_direct() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager_with(Workspace::local(dir.path()).unwrap());
        let mount = manager.mount_workspace_or_materialize().await.unwrap();
        assert!(matches!(mount, WorkspaceMount::Direct(_)));
        assert!(!mount.is_materialized());
    }

    #[tokio::test]
    async fn non_local_workspace_is_materialized_and_can_be_flushed_back() {
        let workspace = Workspace::memory().unwrap();
        workspace
            .write(&workspace.resolve("a.txt").unwrap(), b"seed")
            .await
            .unwrap();
        let manager = manager_with(workspace);

        let mount = manager.mount_workspace_or_materialize().await.unwrap();
        assert!(mount.is_materialized());
        assert_eq!(std::fs::read(mount.path().join("a.txt")).unwrap(), b"seed");

        // 脚本写出新文件后写回工作区。
        std::fs::write(mount.path().join("b.txt"), b"from-script").unwrap();
        let report = manager
            .flush_materialized_workspace()
            .await
            .unwrap()
            .expect("materialized root");
        assert_eq!(report.written, 1);
        let restored = manager
            .workspace()
            .read(&VfsPath::parse("/b.txt").unwrap())
            .await
            .unwrap();
        assert_eq!(restored, b"from-script");
    }

    #[tokio::test]
    async fn flush_is_a_noop_for_direct_roots() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager_with(Workspace::local(dir.path()).unwrap());
        manager.mount_workspace_or_materialize().await.unwrap();
        assert!(manager.flush_materialized_workspace().await.unwrap().is_none());
    }
}
