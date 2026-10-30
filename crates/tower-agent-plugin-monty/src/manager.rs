//! JIT 运行时：把 monty 脚本作为 `PluginKind::Jit` 载荷交给共享的 [`Host`]，让静态 /
//! 动态 / JIT 三种形态共用同一套**解析规则**（覆盖 / 依赖 / 版本 / 遮蔽）。
//!
//! 关键点：注册表、工具目录、UI、exec、权限与 Hook 都由 [`Host`] 持有；本类型只负责
//! 沙箱池、脚本生命周期、持久化与 monty 专有的宿主函数（`on` / `tool_register`）。
//! 每次 mod 增删改都会通过 `Host` 重新解析并回写工具表与工具目录。

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering}, Arc, Mutex, OnceLock,
        Weak,
    },
};

use futures_util::future::BoxFuture;
use monty_fs::{MountCallOutcome, MountMode, MountTable};
use monty_types::OsFunctionCall;
use semver::{Version, VersionReq};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tower_agent_core::{AgentTool, UiState};
use tower_agent_plugin_host::{Host, HostCall, ShadowedTool};
use tower_agent_plugin_sdk::codemode::storage::{ScriptRecord, ScriptStore};
use tower_agent_plugin_sdk::codemode::{
    Capability, CapabilitySurface, CodemodeRequest, CodemodeResult, ScriptHookEvent,
    ScriptHookHandler, ScriptHookRegistry, ScriptLanguage, ScriptPermissions, ScriptRuntimeError,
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

/// JIT 运行时的保留名字（mods 作者工具）：作为整个 JIT 插件体系的地基，**不允许**
/// 被任何 JIT 插件遮蔽——出现这种插件直接阻断。
pub const RESERVED_NAMES: [&str; 6] = crate::author::AUTHORING_TOOL_NAMES;

/// JIT 运行时地基的插件名（注册表里带 `protected` 标记）。
pub const JIT_RUNTIME_PLUGIN: &str = "agent-monty";

/// 名字是否被 JIT 运行时保留。
#[must_use]
pub fn is_reserved_name(name: &str) -> bool {
    RESERVED_NAMES.contains(&name)
}

/// JIT 运行时地基的清单：protected，提供 `tool.mod_*` 与 `jit.run`。
#[must_use]
pub fn jit_runtime_manifest() -> PluginManifest {
    let mut manifest = PluginManifest::new(
        JIT_RUNTIME_PLUGIN,
        Version::new(1, 0, 0),
        PluginKind::Static,
    )
    .protected()
    .providing(CapabilityId::new("jit", "run"), Version::new(1, 0, 0));
    for name in crate::author::AUTHORING_TOOL_NAMES {
        manifest = manifest.providing(CapabilityId::new("tool", name), Version::new(1, 0, 0));
    }
    manifest
}

/// 一个 mod 的权限（共享能力层里的 `ScriptPermissions`）。
pub type ModPermissions = ScriptPermissions;

/// 写一个 mod 时的选项。
#[derive(Debug, Clone, Default)]
pub struct ModOptions {
    /// 权限（缺省用默认权限）。
    pub permissions: Option<ModPermissions>,
    /// 依赖的宿主能力，形如 `tool.read`（进注册表做依赖校验/拓扑排序）。
    pub requires: Vec<String>,
}

/// 将 JIT 插件写入持久存储的选项。
#[derive(Debug, Clone, Default)]
pub struct ScriptWriteOptions {
    /// 随脚本持久化的权限。
    pub permissions: Option<ScriptPermissions>,
    /// 脚本依赖的宿主能力。
    pub requires: Vec<String>,
    /// 脚本语言。当前 Python 管理器只接受 [`ScriptLanguage::Monty`]。
    pub language: Option<ScriptLanguage>,
    /// 启动时是否加载该脚本。
    pub enabled: Option<bool>,
    /// 显式存储作用域；默认使用管理器的项目作用域。
    pub scope: Option<ConfigScope>,
}

/// 一个已加载 JIT 脚本的摘要（用于 `jit_list` / UI 展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModSummary {
    /// mod 名。
    pub name: String,
    /// 该 mod 当前提供的工具名（按字典序）。
    pub tools: Vec<String>,
    /// 源码字节数。
    pub code_len: usize,
}

/// 一项生效的持久化脚本，包括其当前是否已加载。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptSummary {
    /// 脚本名称。
    pub name: String,
    /// 脚本声明的解释器。
    pub language: ScriptLanguage,
    /// 用户或项目存储作用域。
    pub scope: ConfigScope,
    /// 启动时是否加载该脚本。
    pub enabled: bool,
    /// 源码大小，单位为字节。
    pub code_len: usize,
    /// 当前进程是否已加载该脚本。
    pub loaded: bool,
    /// 已加载脚本当前提供的工具。
    pub tools: Vec<String>,
}

#[derive(Clone)]
struct ScriptStorage {
    store: Arc<dyn Storage>,
    project: ConfigScope,
}

/// monty 运行时：沙箱池、JIT 脚本生命周期与持久化，以及 monty 专有的宿主函数。
///
/// 宿主能力（工具表、UI、exec、权限、Hook、KV、动态插件）全部在 [`Host`] 里；本类型
/// 通过组合共享它，因此 CLI / axum 等宿主只需要一个 `Arc<Host>`。
pub struct ModManager {
    host: Arc<Host>,
    pool: Arc<SandboxPool>,
    mounts: Mutex<MountTable>,
    mods: Mutex<BTreeMap<String, Arc<MontyPlugin>>>,
    specs: Mutex<BTreeMap<String, Vec<ToolSpec>>>,
    requires: Mutex<BTreeMap<String, Vec<String>>>,
    /// 持久 JIT 插件存储及当前项目作用域。
    script_storage: Mutex<Option<ScriptStorage>>,
    closed: AtomicBool,
    self_weak: OnceLock<Weak<ModManager>>,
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
        self.host.remove_permissions(&name);
        result.map(|value| CodemodeResult {
            value,
            diagnostics: Vec::new(),
        })
    }

    /// 用共享 UI 状态与初始注册表构造：内部新建宿主中心，并叠加 monty 运行时地基。
    ///
    /// 需要与其它解释器共享宿主（推荐）时用 [`ModManager::with_host`]。
    pub fn new(ui: UiState, registry: PluginRegistry) -> Result<Arc<Self>, PluginError> {
        Self::with_host(Host::new(ui, registry))
    }

    /// 在已有宿主中心上叠加 monty 运行时地基。
    ///
    /// 宿主中心负责工具表、UI、exec、权限、Hook、KV 与注册表；本类型只再注册自己的
    /// `protected` 地基插件（作者工具）并解析一次。
    pub fn with_host(host: Arc<Host>) -> Result<Arc<Self>, PluginError> {
        let manager = Arc::new(Self {
            host: Arc::clone(&host),
            pool: crate::sandbox::new_pool(DEFAULT_POOL_SIZE),
            mounts: Mutex::new(MountTable::new()),
            mods: Mutex::new(BTreeMap::new()),
            specs: Mutex::new(BTreeMap::new()),
            requires: Mutex::new(BTreeMap::new()),
            script_storage: Mutex::new(None),
            closed: AtomicBool::new(false),
            self_weak: OnceLock::new(),
        });
        let _ = manager.self_weak.set(Arc::downgrade(&manager));
        // JIT 运行时以 protected 载荷注册，并在 install 时把作者工具装进工具目录。
        // 工具句柄用 Weak 指回本管理器，避免强引用环。
        let foundation = FoundationPlugin {
            manifest: jit_runtime_manifest(),
            tools: Mutex::new(crate::author::authoring_tools(Arc::downgrade(&manager))),
        };
        host.with_registry_mut(|registry| registry.register_plugin(Arc::new(foundation)))?;
        host.resolve_and_apply()?;
        Ok(manager)
    }

    /// 共享宿主中心。
    #[must_use]
    pub fn host(&self) -> &Arc<Host> {
        &self.host
    }

    /// 注册一个静态插件并立刻重新解析安装（宿主中心负责回滚与工具目录回写）。
    pub fn register_static_plugin(&self, plugin: Arc<dyn StaticPlugin>) -> Result<(), PluginError> {
        self.host.register_static_plugin(plugin)
    }

    /// 共享的 UI 状态（前端据此渲染插件贡献）。
    #[must_use]
    pub fn ui(&self) -> UiState {
        self.host.ui()
    }

    /// 宿主能力表（含内置工具与解析出来的插件工具）。
    #[must_use]
    pub fn host_api(&self) -> &HostApi {
        self.host.host_api()
    }

    /// 注入两个脚本引擎共用的宿主能力面。
    pub fn set_capability_surface(&self, surface: Arc<dyn CapabilitySurface>) {
        self.host.set_capability_surface(surface);
    }

    /// 移除当前注入的宿主能力面（后续能力调用会明确失败）。
    pub fn clear_capability_surface(&self) {
        self.host.clear_capability_surface();
    }

    /// 解析并安装当前注册表：回写工具表与工具目录，返回工具集。
    pub fn resolve_and_apply(&self) -> Result<Vec<AgentTool>, PluginError> {
        self.host.resolve_and_apply()
    }

    /// 当前工具目录（最近一次成功解析 + 安装的结果）。
    #[must_use]
    pub fn tools(&self) -> Vec<AgentTool> {
        self.host.tools()
    }

    /// 当前解析产生的遮蔽记录（诊断 `/plugins` 用）。
    #[must_use]
    pub fn shadows(&self) -> Vec<ShadowedPlugin> {
        self.host.shadows()
    }

    /// 当前解析产生的**工具级**遮蔽记录（同名工具被覆盖）。
    #[must_use]
    pub fn shadowed_tools(&self) -> Vec<ShadowedTool> {
        self.host.shadowed_tools()
    }

    /// 挂载一个宿主目录到沙箱虚拟路径。
    pub fn mount(
        &self,
        virtual_path: &str,
        host_path: impl AsRef<Path>,
        mode: MountMode,
    ) -> Result<(), PluginError> {
        self.mounts
            .lock()
            .expect("mount table poisoned")
            .mount(virtual_path, host_path, mode, None)
            .map_err(|error| PluginError::Load {
                plugin: "mount".to_string(),
                message: error.to_string(),
            })
    }

    /// 只读挂载宿主目录（写操作抛 `PermissionError`）。
    pub fn mount_readonly(
        &self,
        virtual_path: &str,
        host_path: impl AsRef<Path>,
    ) -> Result<(), PluginError> {
        self.mount(virtual_path, host_path, MountMode::ReadOnly)
    }

    /// 以内存 overlay 挂载宿主目录：读取穿透到宿主，写入留在内存（不会改宿主）。
    pub fn mount_overlay(
        &self,
        virtual_path: &str,
        host_path: impl AsRef<Path>,
    ) -> Result<(), PluginError> {
        self.mount(
            virtual_path,
            host_path,
            MountMode::OverlayMemory(monty_fs::OverlayState::new()),
        )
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
        *self.script_storage.lock().expect("script storage poisoned") =
            Some(ScriptStorage { store, project });
    }

    /// 断开持久脚本存储；此后脚本只存在于当前进程中。
    pub fn clear_script_store(&self) {
        *self.script_storage.lock().expect("script storage poisoned") = None;
    }

    fn script_storage(&self) -> Option<ScriptStorage> {
        self.script_storage
            .lock()
            .expect("script storage poisoned")
            .clone()
    }

    /// 接入存储后供作者工具使用的当前项目作用域。
    #[must_use]
    pub fn script_project_scope(&self) -> Option<ConfigScope> {
        self.script_storage().map(|storage| storage.project)
    }

    /// 列出生效的已存储脚本以及仅存在于当前进程的脚本。
    pub async fn list_scripts(&self) -> Result<Vec<ScriptSummary>, PluginError> {
        let loaded = self.list();
        let Some(storage) = self.script_storage() else {
            return Ok(loaded
                .into_iter()
                .map(|summary| ScriptSummary {
                    name: summary.name,
                    language: ScriptLanguage::Monty,
                    scope: ConfigScope::User,
                    enabled: true,
                    code_len: summary.code_len,
                    loaded: true,
                    tools: summary.tools,
                })
                .collect());
        };
        let records = effective_script_records(&storage).await?;
        let mut summaries = BTreeMap::new();
        for record in records {
            let Some(language) = ScriptLanguage::parse(&record.language) else {
                eprintln!(
                    "跳过 codemode 脚本 `{}`：未知语言 `{}`",
                    record.name, record.language
                );
                continue;
            };
            let summary = loaded.iter().find(|summary| summary.name == record.name);
            summaries.insert(
                record.name.clone(),
                ScriptSummary {
                    name: record.name,
                    language,
                    scope: record.scope,
                    enabled: record.enabled,
                    code_len: record.source.len(),
                    loaded: summary.is_some(),
                    tools: summary
                        .map(|summary| summary.tools.clone())
                        .unwrap_or_default(),
                },
            );
        }
        for summary in loaded {
            summaries
                .entry(summary.name.clone())
                .or_insert(ScriptSummary {
                    name: summary.name,
                    language: ScriptLanguage::Monty,
                    scope: storage.project.clone(),
                    enabled: true,
                    code_len: summary.code_len,
                    loaded: true,
                    tools: summary.tools,
                });
        }
        Ok(summaries.into_values().collect())
    }

    /// 将已加载脚本标记为在持久存储中启用。
    pub async fn persist_script(
        &self,
        name: &str,
        scope: Option<ConfigScope>,
    ) -> Result<(), PluginError> {
        let Some(storage) = self.script_storage() else {
            return Err(mod_error(name, "script storage is not configured"));
        };
        let plugin = self
            .mods
            .lock()
            .expect("mods poisoned")
            .get(name)
            .cloned()
            .ok_or_else(|| mod_error(name, "unknown mod"))?;
        let requires = self
            .requires
            .lock()
            .expect("mod requires poisoned")
            .get(name)
            .cloned()
            .unwrap_or_default();
        let scope = scope.unwrap_or(storage.project.clone());
        self.persist_script_record(
            &storage,
            scope,
            name,
            &plugin.code(),
            self.permissions(name),
            requires,
            ScriptLanguage::Monty,
            true,
        )
        .await
    }

    /// 从选定作用域删除脚本并卸载它。
    pub async fn remove_script(
        &self,
        name: &str,
        scope: Option<ConfigScope>,
    ) -> Result<bool, PluginError> {
        let removed = self.remove(name)?;
        let Some(storage) = self.script_storage() else {
            return Ok(removed);
        };
        let scope = scope.unwrap_or(storage.project);
        let existed = storage
            .store
            .get_script(&scope, name)
            .await
            .map_err(|error| mod_error(name, error.to_string()))?
            .is_some();
        if existed {
            storage
                .store
                .delete_script(&scope, name)
                .await
                .map_err(|error| mod_error(name, error.to_string()))?;
        }
        Ok(removed || existed)
    }

    /// 丢弃当前项目中的脚本并卸载它。
    pub async fn discard_script(&self, name: &str) -> Result<bool, PluginError> {
        self.remove_script(name, None).await
    }

    /// 从存储加载已启用脚本，项目记录覆盖用户记录。
    pub async fn load_persisted(self: &Arc<Self>) -> usize {
        if self.closed.load(Ordering::SeqCst) {
            return 0;
        }
        let Some(storage) = self.script_storage() else {
            return 0;
        };
        let records = match effective_script_records(&storage).await {
            Ok(records) => records,
            Err(error) => {
                eprintln!("加载 codemode 脚本失败：{error}");
                return 0;
            }
        };
        let mut loaded = 0;
        for record in records {
            if !record.enabled {
                continue;
            }
            let Some(language) = ScriptLanguage::parse(&record.language) else {
                eprintln!(
                    "跳过 codemode 脚本 `{}`：未知语言 `{}`",
                    record.name, record.language
                );
                continue;
            };
            if language != ScriptLanguage::Monty {
                eprintln!(
                    "跳过 codemode 脚本 `{}`：Python 宿主不支持 {}",
                    record.name, language
                );
                continue;
            }
            let permissions =
                match serde_json::from_value::<ScriptPermissions>(record.permissions.clone()) {
                    Ok(permissions) => permissions,
                    Err(error) => {
                        eprintln!(
                            "跳过 codemode 脚本 `{}`：权限元数据无效：{error}",
                            record.name
                        );
                        continue;
                    }
                };
            if self
                .mods
                .lock()
                .expect("mods poisoned")
                .contains_key(&record.name)
            {
                continue;
            }
            self.set_permissions(&record.name, permissions);
            let requires = requires_from_record(&record);
            let options = ModOptions {
                permissions: Some(permissions),
                requires,
            };
            match self
                .write_with_options(&record.name, &record.source, options)
                .await
            {
                Ok(_) => loaded += 1,
                Err(error) => eprintln!("加载 codemode 脚本 `{}` 失败：{error}", record.name),
            }
        }
        loaded
    }

    #[allow(clippy::too_many_arguments)]
    async fn persist_script_record(
        &self,
        storage: &ScriptStorage,
        scope: ConfigScope,
        name: &str,
        source: &str,
        permissions: ScriptPermissions,
        requires: Vec<String>,
        language: ScriptLanguage,
        enabled: bool,
    ) -> Result<(), PluginError> {
        let existing = storage
            .store
            .get_script(&scope, name)
            .await
            .map_err(|error| mod_error(name, error.to_string()))?;
        let now = tower_agent_runtime::agent_loop::now_ms();
        let mut metadata = existing
            .as_ref()
            .map(|record| record.metadata.clone())
            .unwrap_or_else(|| json!({}));
        if !metadata.is_object() {
            metadata = json!({});
        }
        metadata["requires"] = json!(requires);
        let permissions = serde_json::to_value(permissions)
            .map_err(|error| mod_error(name, error.to_string()))?;
        let record = ScriptRecord {
            id: existing
                .as_ref()
                .map(|record| record.id.clone())
                .unwrap_or_else(|| new_script_id(name, now)),
            name: name.to_owned(),
            language: language.as_str().to_owned(),
            scope,
            source: source.to_owned(),
            enabled,
            permissions,
            metadata,
            created_at: existing
                .as_ref()
                .map(|record| record.created_at)
                .unwrap_or(now),
            updated_at: now,
            source_hash: source_hash(source),
        };
        storage
            .store
            .upsert_script(record)
            .await
            .map_err(|error| mod_error(name, error.to_string()))
    }

    /// 在统一注册表上执行一次宿主操作（例如动态插件加载器直接注册插件）。
    ///
    /// 调用方完成注册后应自行调用 [`Self::resolve_and_apply`]。
    pub fn with_registry_mut<R>(&self, operation: impl FnOnce(&mut PluginRegistry) -> R) -> R {
        self.host.with_registry_mut(operation)
    }

    /// 设置某个 mod 的权限（默认在安装时写入）。
    pub fn set_permissions(&self, name: &str, permissions: ModPermissions) {
        self.host.set_permissions(name, permissions);
    }

    /// 替换会话权限策略，用于脚本 [`ScriptPermissions`] 中未持久化的能力。
    pub fn set_permission_policy(&self, policy: PermissionPolicy) {
        self.host.set_permission_policy(policy);
    }

    /// 接入脚本 `on(...)` 注册所使用的会话 Hook 注册表。
    pub fn set_hook_registry(&self, registry: Arc<ScriptHookRegistry>) {
        self.host.set_hook_registry(registry);
    }

    fn hook_registry(&self) -> Option<Arc<ScriptHookRegistry>> {
        self.host.hook_registry()
    }

    /// 取某个 mod 的权限（没有记录时返回默认权限）。
    #[must_use]
    pub fn permissions(&self, name: &str) -> ModPermissions {
        self.host.permissions(name)
    }

    fn authorize(&self, script: &str, capability: Capability) -> Result<(), String> {
        self.host.authorize(script, capability)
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
    pub async fn write(
        self: &Arc<Self>,
        name: &str,
        code: &str,
    ) -> Result<ModSummary, PluginError> {
        self.write_script(name, code, ScriptWriteOptions::default())
            .await
    }

    /// 通过持久存储写入脚本，并在启用时安装它。
    pub async fn write_script(
        self: &Arc<Self>,
        name: &str,
        code: &str,
        options: ScriptWriteOptions,
    ) -> Result<ModSummary, PluginError> {
        self.ensure_open()?;
        let ScriptWriteOptions {
            permissions,
            requires,
            language,
            enabled,
            scope,
        } = options;
        let language = language.unwrap_or(ScriptLanguage::Monty);
        if language != ScriptLanguage::Monty {
            return Err(mod_error(
                name,
                format!("the JIT host cannot load a {language} script"),
            ));
        }
        let enabled = enabled.unwrap_or(true);
        let storage = self.script_storage();
        let scope = scope
            .or_else(|| storage.as_ref().map(|storage| storage.project.clone()))
            .unwrap_or(ConfigScope::User);
        let existing = match &storage {
            Some(storage) => storage
                .store
                .get_script(&scope, name)
                .await
                .map_err(|error| mod_error(name, error.to_string()))?,
            None => None,
        };
        let permissions = permissions
            .or_else(|| {
                existing.as_ref().and_then(|record| {
                    serde_json::from_value::<ScriptPermissions>(record.permissions.clone()).ok()
                })
            })
            .unwrap_or_else(|| self.permissions(name));
        let summary = if enabled {
            self.write_with_options(
                name,
                code,
                ModOptions {
                    permissions: Some(permissions),
                    requires: requires.clone(),
                },
            )
            .await?
        } else {
            if self.mods.lock().expect("mods poisoned").contains_key(name) {
                self.remove(name)?;
            }
            ModSummary {
                name: name.to_owned(),
                tools: Vec::new(),
                code_len: code.len(),
            }
        };
        if let Some(storage) = storage {
            self.persist_script_record(
                &storage,
                scope,
                name,
                code,
                permissions,
                requires,
                language,
                enabled,
            )
            .await?;
        }
        Ok(summary)
    }

    /// 写一个 mod，并指定权限与依赖。
    pub async fn write_with_options(
        self: &Arc<Self>,
        name: &str,
        code: &str,
        options: ModOptions,
    ) -> Result<ModSummary, PluginError> {
        self.ensure_open()?;
        if let Some(permissions) = options.permissions {
            self.set_permissions(name, permissions);
        }
        if self.mods.lock().expect("mods poisoned").contains_key(name) {
            return self
                .reload_with_requires(name, code, options.requires)
                .await;
        }
        self.install(name, code, options.requires).await
    }

    /// 热重载一个已存在的 mod（失败保留旧版本）。
    pub async fn reload(
        self: &Arc<Self>,
        name: &str,
        code: &str,
    ) -> Result<ModSummary, PluginError> {
        self.write_script(name, code, ScriptWriteOptions::default())
            .await
    }

    async fn reload_with_requires(
        self: &Arc<Self>,
        name: &str,
        code: &str,
        requires: Vec<String>,
    ) -> Result<ModSummary, PluginError> {
        let plugin = self
            .mods
            .lock()
            .expect("mods poisoned")
            .get(name)
            .cloned()
            .ok_or_else(|| mod_error(name, "unknown mod"))?;

        // 先撤下旧候选并清空旧工具声明；失败时恢复。
        let old_specs = self.take_specs(name);
        let old_requires = self.take_requires(name);
        let old_candidate = self
            .host
            .with_registry_mut(|registry| registry.remove(name));
        if let Some(registry) = self.hook_registry() {
            registry.unregister_owner(&format!("monty:{name}"));
        }
        if let Err(error) = plugin.reload_checked(code).await {
            self.push_specs(name, old_specs);
            self.set_requires(name, old_requires);
            self.register_candidate(name, &plugin);
            return Err(error);
        }
        if let Err(error) = self.check_shadowing(name) {
            self.push_specs(name, old_specs);
            self.set_requires(name, old_requires);
            self.register_candidate(name, &plugin);
            return Err(error);
        }
        self.set_requires(name, requires);
        match self.register_and_apply(name, &plugin) {
            Ok(()) => Ok(self.summary(name)),
            Err(error) => {
                self.with_registry_mut(|registry| registry.remove(name));
                self.push_specs(name, old_specs);
                self.set_requires(name, old_requires);
                if old_candidate > 0 {
                    self.register_candidate(name, &plugin);
                }
                Err(error)
            }
        }
    }

    /// 移除一个 mod：注销候选与工具、卸载插件。返回是否真的移除了。
    pub fn remove(&self, name: &str) -> Result<bool, PluginError> {
        let plugin = self.mods.lock().expect("mods poisoned").remove(name);
        let Some(plugin) = plugin else {
            return Ok(false);
        };
        self.with_registry_mut(|registry| registry.remove(name));
        self.take_specs(name);
        self.take_requires(name);
        self.host.remove_permissions(name);
        if let Some(registry) = self.hook_registry() {
            registry.unregister_owner(&format!("monty:{name}"));
        }
        let _ = plugin.stop();
        let _ = plugin.unload();
        self.resolve_and_apply()?;
        Ok(true)
    }

    /// 停止 monty 运行时（JIT 脚本）并关闭共享宿主。
    ///
    /// 调用方应先完成 agent 请求排空。本方法幂等，返回全部插件关闭失败。
    pub fn shutdown(&self) -> Vec<PluginShutdownFailure> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Vec::new();
        }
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
        failures.extend(self.host.shutdown());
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
    async fn install(
        self: &Arc<Self>,
        name: &str,
        code: &str,
        requires: Vec<String>,
    ) -> Result<ModSummary, PluginError> {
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
        self.take_specs(name);
        if let Err(error) = plugin.activate().await {
            self.take_specs(name);
            if let Some(registry) = self.hook_registry() {
                registry.unregister_owner(&format!("monty:{name}"));
            }
            return Err(error);
        }
        if let Err(error) = self.check_shadowing(name) {
            self.take_specs(name);
            if let Some(registry) = self.hook_registry() {
                registry.unregister_owner(&format!("monty:{name}"));
            }
            return Err(error);
        }
        self.set_requires(name, requires);
        if let Err(error) = self.register_and_apply(name, &plugin) {
            self.with_registry_mut(|registry| registry.remove(name));
            self.take_specs(name);
            self.take_requires(name);
            if let Some(registry) = self.hook_registry() {
                registry.unregister_owner(&format!("monty:{name}"));
            }
            return Err(error);
        }
        self.mods
            .lock()
            .expect("mods poisoned")
            .insert(name.to_string(), plugin);
        Ok(self.summary(name))
    }

    /// 阻断会遮蔽「JIT 运行时地基」或其它 mod 工具的 JIT 插件。
    ///
    /// - 插件名 / 工具名命中保留名（`jit_write` 等）→ 阻断；
    /// - 工具名与**另一个 mod** 提供的工具重名 → 阻断（JIT 不能遮蔽 JIT 的基础设施）。
    fn check_shadowing(&self, name: &str) -> Result<(), PluginError> {
        let protected_tools: BTreeSet<String> = self.host.with_registry_mut(|registry| {
            // 受保护插件名（JIT 运行时地基 + codemode 等宿主能力）统一走注册表规则。
            registry.ensure_not_protected(name)?;
            Ok::<_, PluginError>(
                registry
                    .protected_capabilities()
                    .into_iter()
                    .filter(|capability| capability.namespace == "tool")
                    .map(|capability| capability.name)
                    .collect(),
            )
        })?;
        if is_reserved_name(name) {
            return Err(PluginError::Install {
                plugin: name.to_string(),
                message: format!(
                    "plugin name `{name}` is reserved by the JIT runtime and cannot be shadowed"
                ),
            });
        }
        let specs = self
            .specs
            .lock()
            .expect("mod specs poisoned")
            .get(name)
            .cloned()
            .unwrap_or_default();

        for spec in &specs {
            if protected_tools.contains(&spec.name) || is_reserved_name(&spec.name) {
                return Err(PluginError::Install {
                    plugin: name.to_string(),
                    message: format!(
                        "tool name `{}` is reserved by the JIT runtime and cannot be shadowed",
                        spec.name
                    ),
                });
            }
        }
        Ok(())
    }

    /// 把插件注册成 JIT 候选并重新解析安装。
    fn register_and_apply(&self, name: &str, plugin: &Arc<MontyPlugin>) -> Result<(), PluginError> {
        self.register_candidate(name, plugin);
        match self.resolve_and_apply() {
            Ok(_) => Ok(()),
            Err(error) => {
                self.with_registry_mut(|registry| registry.remove(name));
                Err(error)
            }
        }
    }

    fn register_candidate(&self, name: &str, plugin: &Arc<MontyPlugin>) {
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
        let payload = Arc::new(ModJitPlugin {
            manifest: jit_manifest(name, &requires, &specs),
            plugin: Arc::clone(plugin),
            specs,
        });
        self.host
            .with_registry_mut(|registry| registry.register_plugin(payload))
            .expect("JIT manifest 固定且自洽");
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

    fn push_specs(&self, name: &str, specs: Vec<ToolSpec>) {
        self.specs
            .lock()
            .expect("mod specs poisoned")
            .insert(name.to_string(), specs);
    }

    fn summary(&self, name: &str) -> ModSummary {
        self.list()
            .into_iter()
            .find(|summary| summary.name == name)
            .unwrap_or(ModSummary {
                name: name.to_string(),
                tools: Vec::new(),
                code_len: 0,
            })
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
            _ => self.host.dispatch(call).await,
        }
    }

    /// 服务一次 OS 调用（由 [`ModHostAdapter::handle_os_call`] 调用）。
    fn handle_os_call(&self, plugin: &str, call_json: &str) -> String {
        if let Err(error) = self.authorize(plugin, Capability::Fs) {
            return wire::permission_denied(error).to_string();
        }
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
        let outcome = self
            .mounts
            .lock()
            .expect("mount table poisoned")
            .handle_os_call(call);
        match outcome {
            MountCallOutcome::Handled(Ok(value)) => wire::return_result(&value).to_string(),
            MountCallOutcome::Handled(Err(error)) => {
                wire::error_result(error.into_exception()).to_string()
            }
            MountCallOutcome::NotHandled(_) => wire::NOT_HANDLED.to_string(),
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

/// JIT 运行时地基插件：`protected`，`install` 时装出 mods 作者工具。
///
/// `AgentTool` 非 `Sync`，用 `Mutex` 包一层让它能作为 `StaticPlugin`。
struct FoundationPlugin {
    manifest: PluginManifest,
    tools: Mutex<Vec<AgentTool>>,
}

impl StaticPlugin for FoundationPlugin {
    fn manifest(&self) -> PluginManifest {
        self.manifest.clone()
    }

    fn install(&self, context: &mut PluginContext) -> Result<(), PluginError> {
        let tools = self.tools.lock().map_err(|_| PluginError::Install {
            plugin: self.manifest.name.clone(),
            message: "foundation tools poisoned".to_string(),
        })?;
        for tool in tools.iter() {
            context.register_tool(tool.clone());
        }
        Ok(())
    }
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

    fn handle_os_call(&self, call_json: &str) -> String {
        match self.manager.upgrade() {
            Some(manager) => manager.handle_os_call(&self.plugin, call_json),
            None => wire::NOT_HANDLED.to_string(),
        }
    }
}

fn monty_runtime_error(error: PluginError) -> ScriptRuntimeError {
    ScriptRuntimeError::Execution {
        interpreter: "monty".to_owned(),
        message: error.to_string(),
    }
}

async fn effective_script_records(
    storage: &ScriptStorage,
) -> Result<Vec<ScriptRecord>, PluginError> {
    let mut records = BTreeMap::new();
    for record in storage
        .store
        .list_scripts(&ConfigScope::User)
        .await
        .map_err(|error| mod_error("<script-store>", error.to_string()))?
    {
        records.insert(record.name.clone(), record);
    }
    for record in storage
        .store
        .list_scripts(&storage.project)
        .await
        .map_err(|error| mod_error("<script-store>", error.to_string()))?
    {
        records.insert(record.name.clone(), record);
    }
    Ok(records.into_values().collect())
}

fn requires_from_record(record: &ScriptRecord) -> Vec<String> {
    record
        .metadata
        .get("requires")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn source_hash(source: &str) -> String {
    format!("{:016x}", fnv1a(source.as_bytes()))
}

fn new_script_id(name: &str, now: i64) -> String {
    format!("{now:x}-{:016x}", fnv1a(name.as_bytes()))
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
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
