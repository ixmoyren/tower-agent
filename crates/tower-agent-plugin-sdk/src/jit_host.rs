//! 语言无关的 JIT 宿主：持久化、作者工具、生命周期与插件注册。
//!
//! monty / rquickjs 只实现 [`JitRuntime`]（加载、重载、卸载与插件载荷）；本模块负责
//! 与语言无关的部分：`ScriptStore`、`jit_*` 作者工具、依赖/遮蔽检查、预热与停机。
//! CLI / axum 等宿主持有 [`JitHost`] 即可，不再直接依赖任何解释器 crate。

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use serde_json::{Value, json};
use tower_agent_core::AgentTool;
use tower_agent_plugin::{PluginError, PluginManifest, PluginShutdownFailure, StaticPlugin};

use crate::codemode::{
    ScriptLanguage, ScriptPermissions, ScriptRuntimeError, storage::ScriptRecord,
    storage::ScriptStore,
};
use crate::jit::author;
use crate::jit::{
    JitHostServices, JitRequest, JitRuntime, JitScriptOptions, JitSummary, JitWriteOptions,
    ScriptSummary, ShadowedTool,
};
use crate::storage::{ConfigScope, Storage};

#[derive(Clone)]
struct ScriptStorage {
    store: Arc<dyn Storage>,
    project: ConfigScope,
}

struct LoadedJit {
    interpreter: String,
    language: ScriptLanguage,
    tools: Vec<String>,
    requires: Vec<String>,
    permissions: ScriptPermissions,
    source: String,
}

/// 语言无关的 JIT 宿主。
pub struct JitHost {
    services: Arc<dyn JitHostServices>,
    runtimes: Mutex<BTreeMap<String, Arc<dyn JitRuntime>>>,
    storage: Mutex<Option<ScriptStorage>>,
    loaded: Mutex<BTreeMap<String, LoadedJit>>,
    closed: AtomicBool,
    self_weak: OnceLock<Weak<JitHost>>,
}

impl std::fmt::Debug for JitHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JitHost")
            .field(
                "loaded",
                &self.loaded.lock().expect("jit loaded poisoned").len(),
            )
            .field("closed", &self.closed.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl JitHost {
    /// 构造 JIT 宿主；作者工具由调用方通过 [`JitHost::register_authoring_plugin`] 注册。
    #[must_use]
    pub fn new(services: Arc<dyn JitHostServices>) -> Arc<Self> {
        let host = Arc::new(Self {
            services,
            runtimes: Mutex::new(BTreeMap::new()),
            storage: Mutex::new(None),
            loaded: Mutex::new(BTreeMap::new()),
            closed: AtomicBool::new(false),
            self_weak: OnceLock::new(),
        });
        let _ = host.self_weak.set(Arc::downgrade(&host));
        host
    }

    /// 注册 `jit_*` 作者工具（protected 地基插件）。
    pub fn register_authoring_plugin(self: &Arc<Self>) -> Result<(), PluginError> {
        let plugin = Arc::new(AuthoringPlugin {
            manifest: authoring_manifest(),
            tools: Mutex::new(author::authoring_tools(Arc::downgrade(self))),
        });
        self.services.register_plugin(plugin)
    }

    /// 已注册的解释器 id（按字典序）。
    #[must_use]
    pub fn runtime_ids(&self) -> Vec<String> {
        self.runtimes
            .lock()
            .expect("jit runtimes poisoned")
            .keys()
            .cloned()
            .collect()
    }

    /// 注册一个解释器实现。
    pub fn register_runtime(
        self: &Arc<Self>,
        runtime: Arc<dyn JitRuntime>,
    ) -> Result<(), ScriptRuntimeError> {
        let descriptor = runtime.interpreter();
        if !descriptor.supports(crate::codemode::ScriptMode::Jit) {
            return Err(ScriptRuntimeError::Execution {
                interpreter: descriptor.id,
                message: "does not advertise the jit mode".to_owned(),
            });
        }
        let mut runtimes = self.runtimes.lock().expect("jit runtimes poisoned");
        if runtimes.contains_key(&descriptor.id) {
            return Err(ScriptRuntimeError::Execution {
                interpreter: descriptor.id,
                message: "JIT interpreter id is already registered".to_owned(),
            });
        }
        runtimes.insert(descriptor.id, runtime);
        Ok(())
    }

    /// 接入 JIT 脚本持久化。
    pub fn set_store(&self, store: Arc<dyn Storage>, project: ConfigScope) {
        *self.storage.lock().expect("jit storage poisoned") =
            Some(ScriptStorage { store, project });
    }

    /// 断开持久化（后续持久化调用会明确失败）。
    pub fn clear_store(&self) {
        *self.storage.lock().expect("jit storage poisoned") = None;
    }

    /// 当前脚本存储的项目作用域。
    #[must_use]
    pub fn script_project_scope(&self) -> Option<ConfigScope> {
        self.storage
            .lock()
            .expect("jit storage poisoned")
            .as_ref()
            .map(|storage| storage.project.clone())
    }

    /// 当前已加载的 JIT 脚本摘要（按名字排序）。
    #[must_use]
    pub fn list(&self) -> Vec<JitSummary> {
        self.loaded
            .lock()
            .expect("jit loaded poisoned")
            .iter()
            .map(|(name, loaded)| JitSummary {
                name: name.clone(),
                tools: loaded.tools.clone(),
                code_len: loaded.source.len(),
            })
            .collect()
    }

    /// 当前工具目录（宿主中心）。
    #[must_use]
    pub fn tools(&self) -> Vec<AgentTool> {
        self.services.tools()
    }

    /// 当前插件级遮蔽记录。
    #[must_use]
    pub fn shadows(&self) -> Vec<tower_agent_plugin::ShadowedPlugin> {
        self.services.shadows()
    }

    /// 当前工具级遮蔽记录。
    #[must_use]
    pub fn shadowed_tools(&self) -> Vec<ShadowedTool> {
        self.services.shadowed_tools()
    }

    /// 只用默认选项写入一个脚本（不持久化）。
    pub async fn write_code(
        self: &Arc<Self>,
        name: &str,
        source: &str,
    ) -> Result<JitSummary, PluginError> {
        self.write(name, source, JitWriteOptions::default()).await
    }

    /// 创建或热重载一个 JIT 脚本（不写持久存储）。
    pub async fn write(
        self: &Arc<Self>,
        name: &str,
        source: &str,
        options: JitWriteOptions,
    ) -> Result<JitSummary, PluginError> {
        self.ensure_open()?;
        if self
            .loaded
            .lock()
            .expect("jit loaded poisoned")
            .contains_key(name)
        {
            return self.reload(name, source, options).await;
        }
        let runtime = self.runtime_for(None)?;
        let language = runtime_language(runtime.as_ref())?;
        let permissions = options
            .permissions
            .unwrap_or_else(|| self.services.permissions(name));
        self.install(
            name,
            source,
            language,
            permissions,
            options.requires,
            runtime,
            false,
        )
        .await
    }

    /// 写入并持久化一个 JIT 脚本。
    pub async fn write_script(
        self: &Arc<Self>,
        name: &str,
        source: &str,
        options: JitScriptOptions,
    ) -> Result<JitSummary, PluginError> {
        self.ensure_open()?;
        let runtime = self.runtime_for(options.language)?;
        let language = runtime_language(runtime.as_ref())?;
        let permissions = options
            .permissions
            .unwrap_or_else(|| self.services.permissions(name));
        let summary = self
            .install(
                name,
                source,
                language,
                permissions,
                options.requires.clone(),
                runtime,
                false,
            )
            .await?;
        let scope = options.scope.unwrap_or_else(|| self.default_scope());
        if self.storage().is_some() {
            self.persist_record(
                scope,
                name,
                source,
                permissions,
                options.requires,
                language,
                options.enabled.unwrap_or(true),
            )
            .await?;
        }
        Ok(summary)
    }

    /// 热重载一个已存在的 JIT 脚本（不写持久存储）。
    pub async fn reload(
        self: &Arc<Self>,
        name: &str,
        source: &str,
        options: JitWriteOptions,
    ) -> Result<JitSummary, PluginError> {
        self.ensure_open()?;
        let (interpreter, language) = {
            let loaded = self.loaded.lock().expect("jit loaded poisoned");
            let loaded = loaded
                .get(name)
                .ok_or_else(|| mod_error(name, "unknown JIT plugin"))?;
            (loaded.interpreter.clone(), loaded.language)
        };
        let runtime = self.runtime(&interpreter)?;
        let permissions = options
            .permissions
            .unwrap_or_else(|| self.services.permissions(name));
        self.install(
            name,
            source,
            language,
            permissions,
            options.requires,
            runtime,
            true,
        )
        .await
    }

    /// 从宿主侧移除一个已卸载插件的注册、权限与加载记录（不调用运行时）。
    ///
    /// 运行时的 `unload_jit` 由调用方负责；供同时管理运行时状态的宿主实现使用。
    pub fn forget(&self, name: &str) -> bool {
        let removed = self
            .loaded
            .lock()
            .expect("jit loaded poisoned")
            .remove(name)
            .is_some();
        self.services.remove_plugin(name);
        self.services.remove_permissions(name);
        let _ = self.services.resolve_and_apply();
        removed
    }

    /// 卸载一个 JIT 脚本（不动持久存储）。
    pub async fn remove(&self, name: &str) -> Result<bool, PluginError> {
        let Some(loaded) = self
            .loaded
            .lock()
            .expect("jit loaded poisoned")
            .remove(name)
        else {
            return Ok(false);
        };
        let runtime = self.runtime(&loaded.interpreter)?;
        if let Err(error) = runtime.unload_jit(name).await {
            self.loaded
                .lock()
                .expect("jit loaded poisoned")
                .insert(name.to_owned(), loaded);
            return Err(mod_error(name, error.to_string()));
        }
        self.services.remove_plugin(name);
        self.services.remove_permissions(name);
        self.services.resolve_and_apply()?;
        Ok(true)
    }

    /// 从选定作用域删除脚本、卸载它并删除记录。
    pub async fn remove_script(
        self: &Arc<Self>,
        name: &str,
        scope: Option<ConfigScope>,
    ) -> Result<bool, PluginError> {
        let removed = self.remove(name).await?;
        let Some(storage) = self.storage() else {
            return Ok(removed);
        };
        let scope = scope.unwrap_or(storage.project.clone());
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
    pub async fn discard_script(self: &Arc<Self>, name: &str) -> Result<bool, PluginError> {
        self.remove_script(name, None).await
    }

    /// 确保一个已加载脚本以启用状态写入当前项目存储。
    pub async fn persist_script(
        self: &Arc<Self>,
        name: &str,
        scope: Option<ConfigScope>,
    ) -> Result<(), PluginError> {
        let data = {
            let loaded = self.loaded.lock().expect("jit loaded poisoned");
            let loaded = loaded
                .get(name)
                .ok_or_else(|| mod_error(name, "unknown JIT plugin"))?;
            (
                loaded.source.clone(),
                loaded.permissions,
                loaded.requires.clone(),
                loaded.language,
            )
        };
        if self.storage().is_none() {
            return Err(mod_error(name, "script storage is not configured"));
        }
        let scope = scope.unwrap_or_else(|| self.default_scope());
        self.persist_record(scope, name, &data.0, data.1, data.2, data.3, true)
            .await
    }

    /// 从存储加载已启用脚本，项目记录覆盖用户记录。
    pub async fn load_persisted(self: &Arc<Self>) -> usize {
        if self.closed.load(Ordering::SeqCst) {
            return 0;
        }
        let Some(storage) = self.storage() else {
            return 0;
        };
        let records = match effective_script_records(&storage).await {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(target: "tower_agent::plugin", %error, "加载 JIT 脚本失败");
                return 0;
            }
        };
        let mut loaded = 0;
        for record in records {
            if !record.enabled {
                continue;
            }
            let Some(language) = ScriptLanguage::parse(&record.language) else {
                tracing::warn!(
                    target: "tower_agent::plugin",
                    plugin = %record.name,
                    language = %record.language,
                    "跳过 JIT 脚本：未知语言"
                );
                continue;
            };
            let permissions =
                match serde_json::from_value::<ScriptPermissions>(record.permissions.clone()) {
                    Ok(permissions) => permissions,
                    Err(error) => {
                        tracing::warn!(target: "tower_agent::plugin", plugin = %record.name, %error, "跳过 JIT 脚本：权限元数据无效");
                        continue;
                    }
                };
            if self
                .loaded
                .lock()
                .expect("jit loaded poisoned")
                .contains_key(&record.name)
            {
                continue;
            }
            self.services.set_permissions(&record.name, permissions);
            let requires = requires_from_record(&record);
            let options = JitScriptOptions {
                permissions: Some(permissions),
                requires: requires.clone(),
                language: Some(language),
                enabled: Some(true),
                scope: Some(record.scope.clone()),
            };
            match self
                .write_record_script(&record.name, &record.source, options)
                .await
            {
                Ok(_) => loaded += 1,
                Err(error) => tracing::warn!(target: "tower_agent::plugin", plugin = %record.name, %error, "加载 JIT 脚本失败"),
            }
        }
        loaded
    }

    /// 列出当前项目有效的 JIT 脚本（含未加载项）。
    pub async fn list_scripts(&self) -> Result<Vec<ScriptSummary>, PluginError> {
        let Some(storage) = self.storage() else {
            let loaded = self.loaded.lock().expect("jit loaded poisoned");
            return Ok(loaded
                .iter()
                .map(|(name, loaded)| ScriptSummary {
                    name: name.clone(),
                    language: loaded.language,
                    scope: ConfigScope::User,
                    enabled: true,
                    code_len: loaded.source.len(),
                    loaded: true,
                    tools: loaded.tools.clone(),
                })
                .collect());
        };
        let records = effective_script_records(&storage).await?;
        Ok(records
            .into_iter()
            .map(|record| {
                let loaded = self
                    .loaded
                    .lock()
                    .expect("jit loaded poisoned")
                    .get(&record.name)
                    .map(|loaded| loaded.tools.clone());
                ScriptSummary {
                    name: record.name.clone(),
                    language: ScriptLanguage::parse(&record.language)
                        .unwrap_or(ScriptLanguage::JavaScript),
                    scope: record.scope,
                    enabled: record.enabled,
                    code_len: record.source.len(),
                    loaded: loaded.is_some(),
                    tools: loaded.unwrap_or_default(),
                }
            })
            .collect())
    }

    /// 预热所有解释器。
    pub fn warmup(&self) {
        for runtime in self
            .runtimes
            .lock()
            .expect("jit runtimes poisoned")
            .values()
        {
            runtime.warmup();
        }
    }

    /// 只读挂载一个宿主目录到所有支持的脚本虚拟路径。
    pub fn mount_readonly(
        &self,
        virtual_path: &str,
        host_path: &std::path::Path,
    ) -> Result<(), PluginError> {
        for runtime in self
            .runtimes
            .lock()
            .expect("jit runtimes poisoned")
            .values()
        {
            runtime
                .mount_readonly(virtual_path, host_path)
                .map_err(|message| mod_error("<jit>", message))?;
        }
        Ok(())
    }

    /// 停止所有 JIT 运行时并清空加载表。
    pub fn shutdown(&self) -> Vec<PluginShutdownFailure> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Vec::new();
        }
        for runtime in self
            .runtimes
            .lock()
            .expect("jit runtimes poisoned")
            .values()
        {
            runtime.shutdown();
        }
        self.loaded.lock().expect("jit loaded poisoned").clear();
        Vec::new()
    }

    fn ensure_open(&self) -> Result<(), PluginError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(PluginError::Install {
                plugin: "<jit>".to_owned(),
                message: "JIT host is shutting down".to_owned(),
            });
        }
        Ok(())
    }

    fn storage(&self) -> Option<ScriptStorage> {
        self.storage.lock().expect("jit storage poisoned").clone()
    }

    fn default_scope(&self) -> ConfigScope {
        self.script_project_scope().unwrap_or(ConfigScope::User)
    }

    fn runtime_for(
        &self,
        language: Option<ScriptLanguage>,
    ) -> Result<Arc<dyn JitRuntime>, PluginError> {
        let runtimes = self.runtimes.lock().expect("jit runtimes poisoned");
        let mut candidates = runtimes.values().filter(|runtime| {
            language.is_none_or(|language| {
                ScriptLanguage::parse(&runtime.interpreter().language) == Some(language)
            })
        });
        let Some(runtime) = candidates.next() else {
            return Err(PluginError::Load {
                plugin: "<jit>".to_owned(),
                message: match language {
                    Some(language) => format!("no JIT runtime for language `{language}`"),
                    None => "no JIT runtime is registered".to_owned(),
                },
            });
        };
        if candidates.next().is_some() {
            return Err(PluginError::Load {
                plugin: "<jit>".to_owned(),
                message: "multiple JIT runtimes match; specify an interpreter/language".to_owned(),
            });
        }
        Ok(Arc::clone(runtime))
    }

    fn runtime(&self, interpreter: &str) -> Result<Arc<dyn JitRuntime>, PluginError> {
        self.runtimes
            .lock()
            .expect("jit runtimes poisoned")
            .get(interpreter)
            .cloned()
            .ok_or_else(|| PluginError::Load {
                plugin: interpreter.to_owned(),
                message: format!("unknown JIT interpreter `{interpreter}`"),
            })
    }

    #[allow(clippy::too_many_arguments)]
    async fn install(
        self: &Arc<Self>,
        name: &str,
        source: &str,
        language: ScriptLanguage,
        permissions: ScriptPermissions,
        requires: Vec<String>,
        runtime: Arc<dyn JitRuntime>,
        reload: bool,
    ) -> Result<JitSummary, PluginError> {
        let interpreter = runtime.interpreter().id;
        if crate::jit::AUTHORING_TOOL_NAMES.contains(&name) || name == "agent-jit" {
            return Err(mod_error(
                name,
                "plugin name is reserved by the JIT runtime",
            ));
        }
        self.services.ensure_not_protected(name)?;
        let existing_interpreter = self
            .loaded
            .lock()
            .expect("jit loaded poisoned")
            .get(name)
            .map(|loaded| loaded.interpreter.clone());
        if let Some(existing) = existing_interpreter
            && existing != interpreter
        {
            return Err(mod_error(
                name,
                format!(
                    "JIT plugin `{name}` is loaded by `{existing}` and cannot be executed by `{interpreter}`"
                ),
            ));
        }
        self.services.set_permissions(name, permissions);
        let reload = reload
            || self
                .loaded
                .lock()
                .expect("jit loaded poisoned")
                .contains_key(name);
        let request = JitRequest {
            interpreter: Some(interpreter.clone()),
            language: language.as_str().to_owned(),
            name: name.to_owned(),
            source: source.to_owned(),
            permissions,
            requires: requires.clone(),
        };
        let result = if reload {
            runtime.reload_jit(name, request).await
        } else {
            runtime.load_jit(request).await
        }
        .map_err(|error| mod_error(name, error.to_string()))?;
        let protected_tools = self.services.protected_tool_names();
        for tool in &result.tools {
            if protected_tools.iter().any(|protected| protected == tool)
                || author::AUTHORING_TOOL_NAMES.contains(&tool.as_str())
            {
                let _ = runtime.unload_jit(name).await;
                return Err(mod_error(
                    name,
                    format!("tool name `{tool}` is reserved by the JIT runtime"),
                ));
            }
        }
        let tools = result.tools;
        if reload {
            self.services.remove_plugin(name);
        }
        if let Some(payload) = runtime.plugin_payload(name) {
            self.services.register_plugin(payload)?;
        }
        self.services.resolve_and_apply()?;
        self.loaded.lock().expect("jit loaded poisoned").insert(
            name.to_owned(),
            LoadedJit {
                interpreter,
                language,
                tools: tools.clone(),
                requires,
                permissions,
                source: source.to_owned(),
            },
        );
        Ok(JitSummary {
            name: name.to_owned(),
            tools,
            code_len: source.len(),
        })
    }

    async fn write_record_script(
        self: &Arc<Self>,
        name: &str,
        source: &str,
        options: JitScriptOptions,
    ) -> Result<JitSummary, PluginError> {
        let runtime = self.runtime_for(options.language)?;
        let language = runtime_language(runtime.as_ref())?;
        let permissions = options
            .permissions
            .unwrap_or_else(|| self.services.permissions(name));
        self.install(
            name,
            source,
            language,
            permissions,
            options.requires,
            runtime,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn persist_record(
        &self,
        scope: ConfigScope,
        name: &str,
        source: &str,
        permissions: ScriptPermissions,
        requires: Vec<String>,
        language: ScriptLanguage,
        enabled: bool,
    ) -> Result<(), PluginError> {
        let Some(storage) = self.storage() else {
            return Err(mod_error(name, "script storage is not configured"));
        };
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
}

/// 注册 `jit_*` 作者工具所需的 protected 插件清单。
#[must_use]
pub fn authoring_manifest() -> PluginManifest {
    let mut manifest = PluginManifest::new(
        "agent-jit",
        semver::Version::new(1, 0, 0),
        tower_agent_plugin::PluginKind::Static,
    )
    .protected()
    .providing(
        tower_agent_plugin::CapabilityId::new("jit", "run"),
        semver::Version::new(1, 0, 0),
    );
    for name in crate::jit::AUTHORING_TOOL_NAMES {
        manifest = manifest.providing(
            tower_agent_plugin::CapabilityId::new("tool", name),
            semver::Version::new(1, 0, 0),
        );
    }
    manifest
}

struct AuthoringPlugin {
    manifest: PluginManifest,
    tools: Mutex<Vec<AgentTool>>,
}

impl StaticPlugin for AuthoringPlugin {
    fn manifest(&self) -> PluginManifest {
        self.manifest.clone()
    }

    fn install(&self, context: &mut tower_agent_plugin::PluginContext) -> Result<(), PluginError> {
        let tools = self.tools.lock().map_err(|_| PluginError::Install {
            plugin: self.manifest.name.clone(),
            message: "JIT authoring tools poisoned".to_owned(),
        })?;
        for tool in tools.iter() {
            context.register_tool(tool.clone());
        }
        Ok(())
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

fn mod_error(name: &str, message: impl Into<String>) -> PluginError {
    PluginError::Load {
        plugin: name.to_string(),
        message: message.into(),
    }
}

fn runtime_language(runtime: &dyn JitRuntime) -> Result<ScriptLanguage, PluginError> {
    let descriptor = runtime.interpreter();
    ScriptLanguage::parse(&descriptor.language).ok_or_else(|| PluginError::Load {
        plugin: descriptor.id,
        message: format!("unsupported JIT language `{}`", descriptor.language),
    })
}

// 作者工具与 `ScriptLanguage` 的常量在 author 模块中定义。
pub use crate::jit::AUTHORING_TOOL_NAMES;
