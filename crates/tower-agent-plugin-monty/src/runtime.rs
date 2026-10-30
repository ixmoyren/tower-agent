//! 面向 SDK 的 monty codemode 与 JIT 模式实现。

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use futures_util::future::BoxFuture;
use tower_agent_plugin_sdk::codemode::{
    CodemodeExecutor, CodemodeRequest, CodemodeResult, InterpreterDescriptor, ScriptInterpreter,
    ScriptMode, ScriptRuntimeError,
};
use tower_agent_plugin_sdk::jit::{JitRequest, JitResult, JitRuntime};

use crate::ModManager;

const INTERPRETER_ID: &str = "monty";
const LANGUAGE: &str = "python";

/// 实现两种 SDK 运行时模式的 monty 解释器。
pub struct MontyRuntime {
    manager: Arc<ModManager>,
    generations: Mutex<BTreeMap<String, u64>>,
}

impl MontyRuntime {
    /// 不依赖已构造管理器的模型可见解释器元数据。
    #[must_use]
    pub fn interpreter_descriptor() -> InterpreterDescriptor {
        InterpreterDescriptor::new(INTERPRETER_ID, "monty", LANGUAGE)
            .supporting(ScriptMode::Codemode)
            .supporting(ScriptMode::Jit)
            .with_description("Python-subset engine for programs and persistent JIT plugins")
    }

    /// 包装已配置的 JIT 管理器。
    #[must_use]
    pub fn new(manager: Arc<ModManager>) -> Arc<Self> {
        Arc::new(Self {
            manager,
            generations: Mutex::new(BTreeMap::new()),
        })
    }

    /// 共享 JIT 管理器。
    #[must_use]
    pub fn manager(&self) -> &Arc<ModManager> {
        &self.manager
    }
}

impl ScriptInterpreter for MontyRuntime {
    fn interpreter(&self) -> InterpreterDescriptor {
        Self::interpreter_descriptor()
    }
}

impl CodemodeExecutor for MontyRuntime {
    fn execute_codemode(
        &self,
        request: CodemodeRequest,
    ) -> BoxFuture<'_, Result<CodemodeResult, ScriptRuntimeError>> {
        Box::pin(self.manager.execute_codemode(request))
    }
}

impl JitRuntime for MontyRuntime {
    fn load_jit(
        &self,
        request: JitRequest,
    ) -> BoxFuture<'_, Result<JitResult, ScriptRuntimeError>> {
        Box::pin(async move {
            if self
                .generations
                .lock()
                .expect("monty generation state poisoned")
                .contains_key(&request.name)
            {
                return Err(failure(format!(
                    "JIT plugin `{}` is already loaded",
                    request.name
                )));
            }
            let tools = self
                .manager
                .load_script(&request.name, &request.source, request.requires)
                .await
                .map_err(failure)?;
            self.generations
                .lock()
                .expect("monty generation state poisoned")
                .insert(request.name.clone(), 1);
            Ok(JitResult {
                name: request.name,
                generation: 1,
                tools,
            })
        })
    }

    fn reload_jit(
        &self,
        name: &str,
        request: JitRequest,
    ) -> BoxFuture<'_, Result<JitResult, ScriptRuntimeError>> {
        let name = name.to_owned();
        Box::pin(async move {
            let generation = self
                .generations
                .lock()
                .expect("monty generation state poisoned")
                .get(&name)
                .map(|generation| generation + 1)
                .ok_or_else(|| failure(format!("unknown JIT plugin `{name}`")))?;
            let tools = self
                .manager
                .reload_script(&name, &request.source)
                .await
                .map_err(failure)?;
            self.generations
                .lock()
                .expect("monty generation state poisoned")
                .insert(name.clone(), generation);
            Ok(JitResult {
                name,
                generation,
                tools,
            })
        })
    }

    fn unload_jit(&self, name: &str) -> BoxFuture<'_, Result<bool, ScriptRuntimeError>> {
        let name = name.to_owned();
        Box::pin(async move {
            let removed = self.manager.unload_script(&name).map_err(failure)?;
            self.generations
                .lock()
                .expect("monty generation state poisoned")
                .remove(&name);
            Ok(removed)
        })
    }

    fn plugin_payload(&self, name: &str) -> Option<Arc<dyn tower_agent_plugin_sdk::StaticPlugin>> {
        self.manager.plugin_payload(name)
    }

    fn tools(&self, name: &str) -> Vec<String> {
        self.manager.tools_for(name)
    }

    fn warmup(&self) {
        self.manager.spawn_warmup();
    }

    fn mount_readonly(
        &self,
        virtual_path: &str,
        host_path: &std::path::Path,
    ) -> Result<(), String> {
        self.manager
            .mount_readonly(virtual_path, host_path)
            .map_err(|error| error.to_string())
    }

    fn shutdown(&self) {
        let _ = self.manager.shutdown_runtime();
    }
}

fn failure(error: impl std::fmt::Display) -> ScriptRuntimeError {
    ScriptRuntimeError::Execution {
        interpreter: INTERPRETER_ID.to_owned(),
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertises_python_for_codemode_and_jit() {
        let descriptor = MontyRuntime::interpreter_descriptor();
        assert_eq!(descriptor.id, "monty");
        assert_eq!(descriptor.language, "python");
        assert!(descriptor.supports(ScriptMode::Codemode));
        assert!(descriptor.supports(ScriptMode::Jit));
    }
}
