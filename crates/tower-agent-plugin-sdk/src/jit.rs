//! 通用 JIT 插件运行时契约。
//!
//! JIT 解释器把生成的源码转换为持久插件，插件可以注册工具、Hook、UI 贡献和能力。
//! monty、rquickjs 等具体解释器实现 [`JitRuntime`]；生命周期、存储和 agent 行为
//! 由面向 SDK 的契约定义，而不绑定到特定实现 crate。

use std::{collections::BTreeMap, sync::Arc};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};

use crate::codemode::{
    CodemodeRegistry, InterpreterDescriptor, ScriptInterpreter, ScriptMode, ScriptPermissions,
    ScriptRuntimeError,
};

/// JIT 脚本持久化沿用 codemode 的 `codemode.scripts.*` 命名空间。
pub mod storage {
    pub use crate::codemode::storage::*;
}

pub use crate::codemode::storage::{SCRIPT_NAMESPACE, ScriptRecord, ScriptStore, script_namespace};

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
