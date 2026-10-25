//! 解释器发现与 codemode 执行路由。
//!
//! 解释器声明稳定 id、语言和支持的脚本模式。目录对模型可见；执行时根据模式、
//! 语言和可选解释器 id，把生成脚本路由回具体解释器。

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ScriptPermissions;

/// 生成脚本影响 agent 的方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptMode {
    /// 运行一段生成程序来完成一次操作。
    Codemode,
    /// 将生成源码加载为持久改变 agent 行为的插件。
    Jit,
}

impl ScriptMode {
    /// 稳定的协议名称与模型可见名称。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Codemode => "codemode",
            Self::Jit => "jit",
        }
    }
}

impl fmt::Display for ScriptMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 向模型和运行时路由器声明的一项解释器能力。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterpreterDescriptor {
    /// 稳定的实现 id，例如 `rquickjs` 或 `monty`。
    pub id: String,
    /// 可读的实现名称。
    pub name: String,
    /// 脚本语言，例如 `javascript` 或 `python`。
    pub language: String,
    /// 该解释器可执行的模式。
    pub modes: BTreeSet<ScriptMode>,
    /// 面向模型的简短说明。
    pub description: String,
}

impl InterpreterDescriptor {
    /// 构造未声明任何模式的解释器描述。
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        language: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            language: language.into(),
            modes: BTreeSet::new(),
            description: String::new(),
        }
    }

    /// 添加一个支持的模式。
    #[must_use]
    pub fn supporting(mut self, mode: ScriptMode) -> Self {
        self.modes.insert(mode);
        self
    }

    /// 附加面向模型的说明。
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// 该解释器是否支持 `mode`。
    #[must_use]
    pub fn supports(&self, mode: ScriptMode) -> bool {
        self.modes.contains(&mode)
    }
}

/// 通用解释器元数据契约。
pub trait ScriptInterpreter: Send + Sync + 'static {
    /// 返回该解释器的模型可见元数据。
    fn interpreter(&self) -> InterpreterDescriptor;
}

/// 路由到某个解释器的生成 codemode 程序。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodemodeRequest {
    /// 可选的显式解释器 id。多个解释器支持相同语言和模式时必须指定。
    pub interpreter: Option<String>,
    /// 生成脚本使用的语言。
    pub language: String,
    /// 生成的脚本源码。
    pub source: String,
    /// 授予该程序的能力。
    pub permissions: ScriptPermissions,
    /// 可选的总执行超时时间。
    pub timeout_ms: Option<u64>,
}

impl CodemodeRequest {
    /// 使用默认权限构造请求。
    #[must_use]
    pub fn new(language: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            interpreter: None,
            language: language.into(),
            source: source.into(),
            permissions: ScriptPermissions::default(),
            timeout_ms: None,
        }
    }

    /// 指定必须使用的解释器实现。
    #[must_use]
    pub fn on_interpreter(mut self, interpreter: impl Into<String>) -> Self {
        self.interpreter = Some(interpreter.into());
        self
    }
}

/// 一次 codemode 执行的结果。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CodemodeResult {
    /// 返回给 agent 的结构化结果。
    pub value: Value,
    /// 可选的可读诊断信息。
    #[serde(default)]
    pub diagnostics: Vec<String>,
}

/// 具体的 codemode 解释器。
pub trait CodemodeExecutor: ScriptInterpreter {
    /// 执行一段生成程序。
    fn execute_codemode(
        &self,
        request: CodemodeRequest,
    ) -> BoxFuture<'_, Result<CodemodeResult, ScriptRuntimeError>>;
}

/// 路由或执行失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScriptRuntimeError {
    /// 没有解释器支持请求的模式和语言。
    #[error("no `{mode}` interpreter supports language `{language}`")]
    Unsupported {
        /// 请求的模式。
        mode: ScriptMode,
        /// 请求的语言。
        language: String,
    },
    /// 多个解释器匹配，但调用方未指定解释器 id。
    #[error(
        "multiple `{mode}` interpreters support language `{language}`: {candidates}; select one explicitly"
    )]
    Ambiguous {
        /// 请求的模式。
        mode: ScriptMode,
        /// 请求的语言。
        language: String,
        /// 匹配的解释器 id。
        candidates: String,
    },
    /// 请求的解释器 id 未知。
    #[error("unknown interpreter `{0}`")]
    UnknownInterpreter(String),
    /// 选定解释器执行脚本失败。
    #[error("interpreter `{interpreter}` failed: {message}")]
    Execution {
        /// 解释器实现。
        interpreter: String,
        /// 失败信息。
        message: String,
    },
}

/// 具体 codemode 解释器注册表。
#[derive(Default)]
pub struct CodemodeRegistry {
    interpreters: BTreeMap<String, Arc<dyn CodemodeExecutor>>,
}

impl CodemodeRegistry {
    /// 构造空注册表。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一个解释器。
    pub fn register(
        &mut self,
        interpreter: Arc<dyn CodemodeExecutor>,
    ) -> Result<(), ScriptRuntimeError> {
        let descriptor = interpreter.interpreter();
        if !descriptor.supports(ScriptMode::Codemode) {
            return Err(ScriptRuntimeError::Execution {
                interpreter: descriptor.id,
                message: "does not advertise the codemode mode".to_owned(),
            });
        }
        if self.interpreters.contains_key(&descriptor.id) {
            return Err(ScriptRuntimeError::Execution {
                interpreter: descriptor.id,
                message: "interpreter id is already registered".to_owned(),
            });
        }
        self.interpreters.insert(descriptor.id.clone(), interpreter);
        Ok(())
    }

    /// 按稳定解释器 id 顺序返回模型可见描述。
    #[must_use]
    pub fn descriptors(&self) -> Vec<InterpreterDescriptor> {
        self.interpreters
            .values()
            .map(|engine| engine.interpreter())
            .collect()
    }

    /// 通过匹配的解释器执行请求。
    pub async fn execute(
        &self,
        request: CodemodeRequest,
    ) -> Result<CodemodeResult, ScriptRuntimeError> {
        let engine = if let Some(requested) = request.interpreter.as_deref() {
            let engine = self
                .interpreters
                .get(requested)
                .cloned()
                .ok_or_else(|| ScriptRuntimeError::UnknownInterpreter(requested.to_owned()))?;
            let descriptor = engine.interpreter();
            if !descriptor.supports(ScriptMode::Codemode)
                || !descriptor.language.eq_ignore_ascii_case(&request.language)
            {
                return Err(ScriptRuntimeError::Unsupported {
                    mode: ScriptMode::Codemode,
                    language: request.language,
                });
            }
            engine
        } else {
            let matches = self
                .interpreters
                .values()
                .filter(|engine| {
                    let descriptor = engine.interpreter();
                    descriptor.supports(ScriptMode::Codemode)
                        && descriptor.language.eq_ignore_ascii_case(&request.language)
                })
                .cloned()
                .collect::<Vec<_>>();
            match matches.as_slice() {
                [only] => Arc::clone(only),
                [] => {
                    return Err(ScriptRuntimeError::Unsupported {
                        mode: ScriptMode::Codemode,
                        language: request.language,
                    });
                }
                _ => {
                    return Err(ScriptRuntimeError::Ambiguous {
                        mode: ScriptMode::Codemode,
                        language: request.language,
                        candidates: matches
                            .iter()
                            .map(|engine| engine.interpreter().id)
                            .collect::<Vec<_>>()
                            .join(" / "),
                    });
                }
            }
        };
        engine.execute_codemode(request).await
    }

    /// 生成模型可读的解释器选项。
    #[must_use]
    pub fn describe_for_llm(&self) -> String {
        describe_interpreters(&self.descriptors())
    }
}

/// 为 LLM 提示词生成解释器选项说明。
#[must_use]
pub fn describe_interpreters(interpreters: &[InterpreterDescriptor]) -> String {
    let mut output = String::from(
        "可用脚本解释器如下。先选择脚本模式（codemode 或 jit），再选择支持该模式的语言与解释器：\n",
    );
    for interpreter in interpreters {
        let modes = interpreter
            .modes
            .iter()
            .map(|mode| mode.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        output.push_str(&format!(
            "- `{}`: {}；语言 `{}`；模式 {}；{}\n",
            interpreter.id, interpreter.name, interpreter.language, modes, interpreter.description
        ));
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Engine(InterpreterDescriptor);

    impl ScriptInterpreter for Engine {
        fn interpreter(&self) -> InterpreterDescriptor {
            self.0.clone()
        }
    }

    impl CodemodeExecutor for Engine {
        fn execute_codemode(
            &self,
            request: CodemodeRequest,
        ) -> BoxFuture<'_, Result<CodemodeResult, ScriptRuntimeError>> {
            Box::pin(async move {
                Ok(CodemodeResult {
                    value: serde_json::json!({
                        "interpreter": self.0.id,
                        "source": request.source,
                    }),
                    diagnostics: Vec::new(),
                })
            })
        }
    }

    #[test]
    fn descriptor_and_prompt_include_interpreter_language_and_modes() {
        let mut registry = CodemodeRegistry::new();
        registry
            .register(Arc::new(Engine(
                InterpreterDescriptor::new("demo", "Demo", "demo-lang")
                    .supporting(ScriptMode::Codemode)
                    .with_description("demo interpreter"),
            )))
            .expect("register");
        let prompt = registry.describe_for_llm();
        for expected in ["demo", "demo-lang", "codemode", "demo interpreter"] {
            assert!(prompt.contains(expected), "missing {expected}: {prompt}");
        }
    }

    #[tokio::test]
    async fn execution_routes_to_the_matching_interpreter() {
        let mut registry = CodemodeRegistry::new();
        registry
            .register(Arc::new(Engine(
                InterpreterDescriptor::new("demo", "Demo", "demo-lang")
                    .supporting(ScriptMode::Codemode),
            )))
            .expect("register");
        let result = registry
            .execute(CodemodeRequest::new("demo-lang", "return 1"))
            .await
            .expect("execute");
        assert_eq!(result.value["interpreter"], "demo");
    }
}
