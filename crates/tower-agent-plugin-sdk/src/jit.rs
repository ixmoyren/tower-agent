//! 通用 JIT 插件运行时契约。
//!
//! JIT 解释器把生成的源码转换为持久插件，插件可以注册工具、Hook、UI 贡献和能力。
//! monty、rquickjs 等具体解释器实现 [`JitRuntime`]；生命周期、存储和 agent 行为
//! 由面向 SDK 的契约定义，而不绑定到特定实现 crate。

use std::{collections::BTreeMap, sync::Arc};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tower_agent_core::{AgentTool, UiState};
use tower_agent_plugin::{
    HostApi, PermissionPolicy, PluginError, PluginId, ShadowedPlugin, StaticPlugin,
};

use crate::{
    codemode::{
        Capability, CodemodeRegistry, InterpreterDescriptor, ScriptHookRegistry, ScriptInterpreter,
        ScriptMode, ScriptPermissions, ScriptRuntimeError,
    },
    storage::ConfigScope,
};

/// JIT 脚本持久化沿用 codemode 的 `codemode.scripts.*` 命名空间。
pub mod storage {
    pub use crate::codemode::storage::*;
}

pub mod author;

pub use crate::codemode::storage::{SCRIPT_NAMESPACE, ScriptRecord, ScriptStore, script_namespace};
pub use author::AUTHORING_TOOL_NAMES;

/// 一次来自插件（沙箱脚本或动态库）的宿主调用。
#[derive(Debug, Clone)]
pub struct HostCall {
    /// 被调用的函数名（插件里写的名字）。
    pub function: String,
    /// 位置参数。
    pub args: Vec<Value>,
    /// 关键字参数。
    pub kwargs: BTreeMap<String, Value>,
    /// 是否处于插件安装阶段（只有此时 `tool_register` 等生效）。
    pub setup: bool,
    /// 发起调用的插件名。
    pub plugin: String,
}

impl HostCall {
    /// 取第 `index` 个位置参数。
    #[must_use]
    pub fn arg(&self, index: usize) -> Option<&Value> {
        self.args.get(index)
    }

    /// 取名为 `name` 的关键字参数。
    #[must_use]
    pub fn kwarg(&self, name: &str) -> Option<&Value> {
        self.kwargs.get(name)
    }

    /// 位置参数或同名关键字参数。
    #[must_use]
    pub fn positional_or_kwarg(&self, index: usize, name: &str) -> Option<&Value> {
        self.arg(index).or_else(|| self.kwarg(name))
    }
}

/// 一条工具级遮蔽记录（不同插件提供同名工具时）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowedTool {
    /// 被覆盖的工具名。
    pub tool: String,
    /// 原提供者。
    pub provider: PluginId,
    /// 覆盖者。
    pub shadowed_by: PluginId,
}

/// 一个已加载 JIT 脚本的摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitSummary {
    /// 脚本名。
    pub name: String,
    /// 该脚本当前提供的工具名（按字典序）。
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
    pub language: crate::codemode::ScriptLanguage,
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

/// 写入 JIT 脚本的选项。
#[derive(Debug, Clone, Default)]
pub struct JitWriteOptions {
    /// 权限（缺省用默认权限）。
    pub permissions: Option<ScriptPermissions>,
    /// 依赖的宿主能力，形如 `tool.read`。
    pub requires: Vec<String>,
}

/// 将 JIT 脚本写入持久存储的选项。
#[derive(Debug, Clone, Default)]
pub struct JitScriptOptions {
    /// 随脚本持久化的权限。
    pub permissions: Option<ScriptPermissions>,
    /// 脚本依赖的宿主能力。
    pub requires: Vec<String>,
    /// 脚本语言；`None` 表示由运行时按请求选择。
    pub language: Option<crate::codemode::ScriptLanguage>,
    /// 启动时是否加载该脚本。
    pub enabled: Option<bool>,
    /// 显式存储作用域；默认使用宿主的项目作用域。
    pub scope: Option<ConfigScope>,
}

/// JIT 宿主提供给解释器的宿主能力端口。
pub trait JitHostServices: Send + Sync + 'static {
    /// 宿主能力表。
    fn host_api(&self) -> HostApi;
    /// 共享 UI 状态。
    fn ui(&self) -> UiState;
    /// 会话脚本 Hook 注册表。
    fn hook_registry(&self) -> Option<Arc<ScriptHookRegistry>>;
    /// 接入会话脚本 Hook 注册表。
    fn set_hook_registry(&self, registry: Arc<ScriptHookRegistry>);
    /// 注入两个脚本引擎共用的宿主能力面（exec 路由）。
    fn set_capability_surface(&self, surface: Arc<dyn crate::codemode::CapabilitySurface>);
    /// 移除宿主能力面。
    fn clear_capability_surface(&self);
    /// 读插件 KV 状态。
    fn state_get(&self, key: &str) -> Value;
    /// 写插件 KV 状态。
    fn state_set(&self, key: &str, value: Value);
    /// 用显式权限集检查能力。
    fn authorize_with(
        &self,
        plugin: &str,
        permissions: &ScriptPermissions,
        capability: Capability,
    ) -> Result<(), String>;
    /// 设置某个插件的权限。
    fn set_permissions(&self, name: &str, permissions: ScriptPermissions);
    /// 移除某个插件的权限记录。
    fn remove_permissions(&self, name: &str);
    /// 注册一个静态插件。
    fn register_plugin(&self, plugin: Arc<dyn StaticPlugin>) -> Result<(), PluginError>;
    /// 注册一个静态插件并立即解析安装（含回滚）。
    fn register_static_plugin(&self, plugin: Arc<dyn StaticPlugin>) -> Result<(), PluginError>;
    /// 在统一注册表上执行一次操作。
    fn with_registry(&self, operation: &mut dyn FnMut(&mut tower_agent_plugin::PluginRegistry));
    /// 从注册表移除插件。
    fn remove_plugin(&self, name: &str) -> usize;
    /// 解析并安装注册表，返回工具目录。
    fn resolve_and_apply(&self) -> Result<Vec<AgentTool>, PluginError>;
    /// 当前工具目录。
    fn tools(&self) -> Vec<AgentTool>;
    /// 插件级遮蔽记录。
    fn shadows(&self) -> Vec<ShadowedPlugin>;
    /// 工具级遮蔽记录。
    fn shadowed_tools(&self) -> Vec<ShadowedTool>;
    /// 某个插件的权限（未记录时为默认权限）。
    fn permissions(&self, name: &str) -> ScriptPermissions;
    /// 替换会话权限策略。
    fn set_permission_policy(&self, policy: PermissionPolicy);
    /// 受保护插件提供的工具名。
    fn protected_tool_names(&self) -> Vec<String>;
    /// 确保插件名未被受保护插件占用。
    fn ensure_not_protected(&self, name: &str) -> Result<(), PluginError>;
    /// 派发一次宿主调用。
    fn dispatch(&self, call: HostCall) -> BoxFuture<'_, Result<Value, String>>;
}

/// 将生成源码安装为 JIT 插件的请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JitRequest {
    /// 可选的显式解释器 id。
    pub interpreter: Option<String>,
    /// 生成脚本使用的语言。
    pub language: String,
    /// 稳定的插件与脚本名称。
    pub name: String,
    /// 生成的脚本源码。
    pub source: String,
    /// 授予插件的能力。
    pub permissions: ScriptPermissions,
    /// 插件依赖的宿主能力。
    #[serde(default)]
    pub requires: Vec<String>,
}

impl JitRequest {
    /// 使用默认权限且不声明依赖构造 JIT 请求。
    #[must_use]
    pub fn new(
        language: impl Into<String>,
        name: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            interpreter: None,
            language: language.into(),
            name: name.into(),
            source: source.into(),
            permissions: ScriptPermissions::default(),
            requires: Vec::new(),
        }
    }

    /// 指定必须使用的解释器实现。
    #[must_use]
    pub fn on_interpreter(mut self, interpreter: impl Into<String>) -> Self {
        self.interpreter = Some(interpreter.into());
        self
    }
}

/// JIT 插件安装完成后返回给模型的可见结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JitResult {
    /// 已安装插件的名称。
    pub name: String,
    /// 解释器实现内部单调递增的版本号。
    pub generation: u64,
    /// 该插件注册的工具。
    #[serde(default)]
    pub tools: Vec<String>,
}

/// 具体的 JIT 解释器。
pub trait JitRuntime: ScriptInterpreter {
    /// 将生成源码加载为插件并原子发布。
    fn load_jit(&self, request: JitRequest)
    -> BoxFuture<'_, Result<JitResult, ScriptRuntimeError>>;

    /// 重载现有插件；失败时旧版本保持生效。
    fn reload_jit(
        &self,
        name: &str,
        request: JitRequest,
    ) -> BoxFuture<'_, Result<JitResult, ScriptRuntimeError>>;

    /// 卸载并注销一个插件。
    fn unload_jit(&self, name: &str) -> BoxFuture<'_, Result<bool, ScriptRuntimeError>>;

    /// 安装后的注册表载荷：让 JIT 插件进入统一注册表。
    fn plugin_payload(&self, name: &str) -> Option<Arc<dyn StaticPlugin>> {
        let _ = name;
        None
    }

    /// 该插件当前提供的工具名。
    fn tools(&self, name: &str) -> Vec<String> {
        let _ = name;
        Vec::new()
    }

    /// 预热解释器（可选）。
    fn warmup(&self) {}

    /// 只读挂载一个宿主目录到脚本虚拟路径（可选）。
    fn mount_readonly(
        &self,
        virtual_path: &str,
        host_path: &std::path::Path,
    ) -> Result<(), String> {
        let _ = (virtual_path, host_path);
        Err("this JIT runtime does not support mounts".to_owned())
    }

    /// 停机：停止/卸载所有由该解释器加载的插件。
    fn shutdown(&self) {}
}

/// 具体 JIT 运行时的注册表。
#[derive(Default)]
pub struct JitRegistry {
    runtimes: BTreeMap<String, Arc<dyn JitRuntime>>,
}

impl JitRegistry {
    /// 构造空注册表。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一个 JIT 解释器。
    pub fn register(&mut self, runtime: Arc<dyn JitRuntime>) -> Result<(), ScriptRuntimeError> {
        let descriptor = runtime.interpreter();
        if !descriptor.supports(ScriptMode::Jit) {
            return Err(ScriptRuntimeError::Execution {
                interpreter: descriptor.id,
                message: "does not advertise the jit mode".to_owned(),
            });
        }
        if self.runtimes.contains_key(&descriptor.id) {
            return Err(ScriptRuntimeError::Execution {
                interpreter: descriptor.id,
                message: "JIT interpreter id is already registered".to_owned(),
            });
        }
        self.runtimes.insert(descriptor.id.clone(), runtime);
        Ok(())
    }

    /// 按稳定解释器 id 顺序返回模型可见描述。
    #[must_use]
    pub fn descriptors(&self) -> Vec<InterpreterDescriptor> {
        self.runtimes
            .values()
            .map(|runtime| runtime.interpreter())
            .collect()
    }

    /// 通过匹配的解释器加载插件。
    pub async fn load(&self, request: JitRequest) -> Result<JitResult, ScriptRuntimeError> {
        let runtime = self.resolve(&request)?;
        runtime.load_jit(request).await
    }

    /// 通过匹配的解释器重载插件。
    pub async fn reload(
        &self,
        name: &str,
        request: JitRequest,
    ) -> Result<JitResult, ScriptRuntimeError> {
        let runtime = self.resolve(&request)?;
        runtime.reload_jit(name, request).await
    }

    /// 从指定解释器卸载插件。
    pub async fn unload(&self, interpreter: &str, name: &str) -> Result<bool, ScriptRuntimeError> {
        let runtime = self
            .runtimes
            .get(interpreter)
            .ok_or_else(|| ScriptRuntimeError::UnknownInterpreter(interpreter.to_owned()))?;
        runtime.unload_jit(name).await
    }

    /// 生成模型可读的解释器选项。
    #[must_use]
    pub fn describe_for_llm(&self) -> String {
        crate::codemode::describe_interpreters(&self.descriptors())
    }

    fn resolve(&self, request: &JitRequest) -> Result<Arc<dyn JitRuntime>, ScriptRuntimeError> {
        if let Some(requested) = request.interpreter.as_deref() {
            let runtime = self
                .runtimes
                .get(requested)
                .cloned()
                .ok_or_else(|| ScriptRuntimeError::UnknownInterpreter(requested.to_owned()))?;
            let descriptor = runtime.interpreter();
            if !descriptor.supports(ScriptMode::Jit)
                || !descriptor.language.eq_ignore_ascii_case(&request.language)
            {
                return Err(ScriptRuntimeError::Unsupported {
                    mode: ScriptMode::Jit,
                    language: request.language.clone(),
                });
            }
            return Ok(runtime);
        }

        let matches = self
            .runtimes
            .values()
            .filter(|runtime| {
                let descriptor = runtime.interpreter();
                descriptor.supports(ScriptMode::Jit)
                    && descriptor.language.eq_ignore_ascii_case(&request.language)
            })
            .cloned()
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [only] => Ok(Arc::clone(only)),
            [] => Err(ScriptRuntimeError::Unsupported {
                mode: ScriptMode::Jit,
                language: request.language.clone(),
            }),
            _ => Err(ScriptRuntimeError::Ambiguous {
                mode: ScriptMode::Jit,
                language: request.language.clone(),
                candidates: matches
                    .iter()
                    .map(|runtime| runtime.interpreter().id)
                    .collect::<Vec<_>>()
                    .join(" / "),
            }),
        }
    }
}

/// codemode 与 JIT 解释器合并后的模型可见目录。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptRuntimeCatalog {
    /// 可用解释器；相同 id 的可用模式会合并。
    pub interpreters: Vec<InterpreterDescriptor>,
}

/// 同时暴露 codemode 与 JIT 模式时使用的统一分发器。
#[derive(Default)]
pub struct ScriptRuntimeRouter {
    codemode: CodemodeRegistry,
    jit: JitRegistry,
}

impl ScriptRuntimeRouter {
    /// 构造空路由器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册 codemode 执行器。
    pub fn register_codemode(
        &mut self,
        executor: Arc<dyn crate::codemode::CodemodeExecutor>,
    ) -> Result<(), ScriptRuntimeError> {
        self.codemode.register(executor)
    }

    /// 注册 JIT 运行时。
    pub fn register_jit(&mut self, runtime: Arc<dyn JitRuntime>) -> Result<(), ScriptRuntimeError> {
        self.jit.register(runtime)
    }

    /// 合并后的模型可见目录。
    #[must_use]
    pub fn catalog(&self) -> ScriptRuntimeCatalog {
        ScriptRuntimeCatalog::from_registries(&self.codemode, &self.jit)
    }

    /// 执行一段 codemode 程序。
    pub async fn execute_codemode(
        &self,
        request: crate::codemode::CodemodeRequest,
    ) -> Result<crate::codemode::CodemodeResult, ScriptRuntimeError> {
        self.codemode.execute(request).await
    }

    /// 加载一个 JIT 插件。
    pub async fn load_jit(&self, request: JitRequest) -> Result<JitResult, ScriptRuntimeError> {
        self.jit.load(request).await
    }

    /// 重载一个 JIT 插件。
    pub async fn reload_jit(
        &self,
        name: &str,
        request: JitRequest,
    ) -> Result<JitResult, ScriptRuntimeError> {
        self.jit.reload(name, request).await
    }

    /// 卸载一个 JIT 插件。
    pub async fn unload_jit(
        &self,
        interpreter: &str,
        name: &str,
    ) -> Result<bool, ScriptRuntimeError> {
        self.jit.unload(interpreter, name).await
    }
}

impl ScriptRuntimeCatalog {
    /// 根据预先计算的描述构造目录。
    #[must_use]
    pub fn from_interpreters(
        interpreters: impl IntoIterator<Item = InterpreterDescriptor>,
    ) -> Self {
        let mut by_id = std::collections::BTreeMap::<String, InterpreterDescriptor>::new();
        for descriptor in interpreters {
            match by_id.entry(descriptor.id.clone()) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(descriptor);
                }
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().modes.extend(descriptor.modes);
                }
            }
        }
        Self {
            interpreters: by_id.into_values().collect(),
        }
    }

    /// 把 codemode 与 JIT 注册表声明的解释器合并为一个模型可见目录。
    #[must_use]
    pub fn from_registries(codemode: &CodemodeRegistry, jit: &JitRegistry) -> Self {
        Self::from_interpreters(codemode.descriptors().into_iter().chain(jit.descriptors()))
    }

    /// 为 LLM 提示词生成解释器、语言和支持模式说明。
    #[must_use]
    pub fn describe_for_llm(&self) -> String {
        crate::codemode::describe_interpreters(&self.interpreters)
    }

    /// 生成「解释器清单 + 每种语言的脚本能力说明书」。
    ///
    /// 能力说明书由 [`PromptBuilder`](crate::codemode::PromptBuilder) 生成：已授权能力、
    /// `exec` 的完整命令清单、文件系统挂载与语法示例。挂载 / 权限 / 命令都来自宿主传入的
    /// [`PromptOptions`](crate::codemode::PromptOptions)，因此提示词与运行时能力同源。
    #[must_use]
    pub fn describe_prompts(&self, options: &crate::codemode::PromptOptions) -> String {
        let mut output = self.describe_for_llm();
        let mut languages = Vec::new();
        for descriptor in &self.interpreters {
            let Some(language) = crate::codemode::ScriptLanguage::parse(&descriptor.language)
            else {
                continue;
            };
            if !languages.contains(&language) {
                languages.push(language);
            }
        }
        for language in languages {
            let document = crate::codemode::PromptBuilder::new(
                language,
                options.capabilities(),
                options.mounts.clone(),
                options.limits.clone(),
            )
            .with_commands(options.commands.clone())
            .build();
            output.push('\n');
            output.push_str(&document.render());
            output.push('\n');
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Runtime(InterpreterDescriptor);

    impl ScriptInterpreter for Runtime {
        fn interpreter(&self) -> InterpreterDescriptor {
            self.0.clone()
        }
    }

    impl JitRuntime for Runtime {
        fn load_jit(
            &self,
            request: JitRequest,
        ) -> BoxFuture<'_, Result<JitResult, ScriptRuntimeError>> {
            Box::pin(async move {
                Ok(JitResult {
                    name: request.name,
                    generation: 1,
                    tools: Vec::new(),
                })
            })
        }

        fn reload_jit(
            &self,
            name: &str,
            _request: JitRequest,
        ) -> BoxFuture<'_, Result<JitResult, ScriptRuntimeError>> {
            let name = name.to_owned();
            Box::pin(async move {
                Ok(JitResult {
                    name,
                    generation: 2,
                    tools: Vec::new(),
                })
            })
        }

        fn unload_jit(&self, _name: &str) -> BoxFuture<'_, Result<bool, ScriptRuntimeError>> {
            Box::pin(async { Ok(true) })
        }
    }

    #[tokio::test]
    async fn routes_jit_requests_by_language() {
        let mut registry = JitRegistry::new();
        registry
            .register(Arc::new(Runtime(
                InterpreterDescriptor::new("demo", "Demo", "demo-lang").supporting(ScriptMode::Jit),
            )))
            .expect("register");
        let result = registry
            .load(JitRequest::new("demo-lang", "demo-plugin", "source"))
            .await
            .expect("load");
        assert_eq!(result.name, "demo-plugin");
    }

    #[test]
    fn combined_catalog_tells_the_model_both_modes_and_language() {
        let catalog = ScriptRuntimeCatalog::from_interpreters([
            InterpreterDescriptor::new("demo", "Demo", "demo-lang")
                .supporting(ScriptMode::Codemode),
            InterpreterDescriptor::new("demo", "Demo", "demo-lang").supporting(ScriptMode::Jit),
        ]);
        assert_eq!(catalog.interpreters.len(), 1);
        assert!(catalog.interpreters[0].supports(ScriptMode::Codemode));
        assert!(catalog.interpreters[0].supports(ScriptMode::Jit));
        let prompt = catalog.describe_for_llm();
        for expected in ["demo", "demo-lang", "codemode", "jit"] {
            assert!(prompt.contains(expected), "missing {expected}: {prompt}");
        }
    }
}
