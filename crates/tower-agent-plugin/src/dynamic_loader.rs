//! 动态插件加载：扫目录、`dlopen`、ABI 适配，并把插件包装成 [`StaticPlugin`] 载荷。
//!
//! 这是**插件宿主核心**的一部分：上层（CLI / 服务端 / 测试）只负责提供
//! [`HostDispatch`] 和最终把 [`DynamicPlugin`] 注册进自己的 [`PluginRegistry`]，
//! 不重复实现 `.so` 扫描、ABI 调用与工具适配。
//!
//! 与插件的交互走 rkyv 归档载荷；插件调用是同步 `extern "C"`，这里用宿主 runtime
//! 的 `spawn_blocking` 把它桥到 async 工具服务。

use std::{
    collections::BTreeSet,
    path::Path,
    sync::Arc,
    task::{Context, Poll},
};

use futures_util::future::BoxFuture;
use serde_json::Value;
use tower::Service;
use tower_agent_runtime::{
    AgentError, AgentTool, AgentToolResult, ToolCallRequest, ToolResultStream,
};

use crate::{
    AbiToolCall, AbiValue, ArchivedAbiToolResult, HostDispatch, LoadedPlugin, PluginContext,
    PluginError, PluginManifest, PluginRegistry, StaticPlugin,
};

/// 一个已加载的动态插件，已经适配成注册表可接受的 [`StaticPlugin`]。
pub struct DynamicPlugin {
    loaded: Arc<LoadedPlugin>,
    manifest: PluginManifest,
}

impl DynamicPlugin {
    /// 插件名。
    #[must_use]
    pub fn name(&self) -> &str {
        &self.manifest.name
    }

    /// 插件清单。
    #[must_use]
    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn new(loaded: LoadedPlugin) -> Self {
        let manifest = loaded.manifest().clone();
        Self {
            loaded: Arc::new(loaded),
            manifest,
        }
    }
}

impl StaticPlugin for DynamicPlugin {
    fn manifest(&self) -> PluginManifest {
        self.manifest.clone()
    }

    fn install(&self, context: &mut PluginContext) -> Result<(), PluginError> {
        for provided in &self.manifest.provides {
            if provided.id.namespace != "tool" {
                continue;
            }
            let name = provided.id.name.clone();
            let descriptor = self.loaded.tool_descriptor(&name);
            let description = descriptor.map_or_else(
                || {
                    format!(
                        "dynamic plugin `{}` capability `tool.{name}`",
                        self.manifest.name
                    )
                },
                |descriptor| descriptor.description.clone(),
            );
            let parameters = descriptor
                .and_then(|descriptor| serde_json::from_str(&descriptor.parameters_json).ok())
                .unwrap_or_else(|| serde_json::json!({ "type": "object" }));
            let tool = AgentTool::new(
                name.clone(),
                DynamicTool {
                    loaded: Arc::clone(&self.loaded),
                    plugin: self.manifest.name.clone(),
                },
            )
            .label(name.clone())
            .description(description)
            .parameters(parameters);
            let tool = match descriptor
                .and_then(|descriptor| descriptor.output_schema_json.as_deref())
                .and_then(|schema| serde_json::from_str(schema).ok())
            {
                Some(schema) => tool.output_schema(schema),
                None => tool,
            };
            context.register_tool(tool);
        }
        Ok(())
    }

    fn shutdown(&self) -> Result<(), PluginError> {
        self.loaded.stop()
    }
}

/// 动态插件工具：把结构化参数归档后调插件，读回归档结果。
#[derive(Clone)]
struct DynamicTool {
    loaded: Arc<LoadedPlugin>,
    plugin: String,
}

impl Service<ToolCallRequest> for DynamicTool {
    type Response = ToolResultStream;
    type Error = AgentError;
    type Future = BoxFuture<'static, Result<ToolResultStream, AgentError>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: ToolCallRequest) -> Self::Future {
        let loaded = Arc::clone(&self.loaded);
        let tool = self.plugin.clone();
        Box::pin(async move {
            let args = Value::Object(request.tool_call.arguments.as_object().clone());
            let call = AbiToolCall {
                id: request.tool_call.id.clone(),
                tool: request.tool_call.name.clone(),
                args: AbiValue::from_json(&args),
            };
            let request_bytes = match rkyv::to_bytes::<rkyv::rancor::Error>(&call) {
                Ok(bytes) => bytes,
                Err(error) => {
                    return Ok(ToolResultStream::once(AgentToolResult::error(format!(
                        "archive request failed: {error}"
                    ))));
                }
            };
            // 插件调用是同步的，放到阻塞线程；宿主回调在 runtime 上等待。
            let response =
                tokio::task::spawn_blocking(move || loaded.call_archived(&request_bytes))
                    .await
                    .map_err(|error| {
                        AgentError::Tool(format!("plugin `{tool}` join failed: {error}"))
                    })?;
            let response = match response {
                Ok(bytes) => bytes,
                Err(error) => {
                    return Ok(ToolResultStream::once(AgentToolResult::error(
                        error.to_string(),
                    )));
                }
            };
            let result = match rkyv::access::<ArchivedAbiToolResult, rkyv::rancor::Error>(&response)
            {
                Ok(result) => result,
                Err(error) => {
                    return Ok(ToolResultStream::once(AgentToolResult::error(format!(
                        "invalid plugin response: {error}"
                    ))));
                }
            };
            let content = result.content.as_str().to_string();
            let outcome = if result.ok {
                AgentToolResult::text(content)
            } else {
                AgentToolResult::error(content)
            };
            Ok(ToolResultStream::once(outcome))
        })
    }
}

/// 从目录加载全部动态库，返回适配好的插件；失败的插件事务性返回错误。
///
/// 目录不存在时返回空列表。同名插件只保留第一个。
///
/// # Safety
///
/// 目录里的库会被 `dlopen` 并执行，调用方必须保证它们可信。
#[allow(unsafe_code)]
pub unsafe fn load_dynamic_plugins(
    dir: impl AsRef<Path>,
    host: impl Fn(&PluginManifest) -> Option<Arc<dyn HostDispatch>>,
) -> Result<Vec<DynamicPlugin>, PluginError> {
    let dir = dir.as_ref();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(Vec::new());
    };
    let mut loaded = Vec::new();
    let mut seen = BTreeSet::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_library(&path) {
            continue;
        }
        let plugin = unsafe { LoadedPlugin::load(&path, &host) }?;
        let name = plugin.manifest().name.clone();
        if !seen.insert(name) {
            continue;
        }
        loaded.push(DynamicPlugin::new(plugin));
    }
    Ok(loaded)
}

/// 加载并直接注册进 [`PluginRegistry`]；返回成功注册的插件名。
///
/// 注册前会拒绝遮蔽受保护插件，保持与其他插件形态一致的规则。
///
/// # Safety
///
/// 同 [`load_dynamic_plugins`]。
#[allow(unsafe_code)]
pub unsafe fn load_dynamic_plugins_into(
    registry: &mut PluginRegistry,
    dir: impl AsRef<Path>,
    host: impl Fn(&PluginManifest) -> Option<Arc<dyn HostDispatch>>,
) -> Result<Vec<String>, PluginError> {
    let plugins = unsafe { load_dynamic_plugins(dir, host) }?;
    let mut names = Vec::with_capacity(plugins.len());
    for plugin in plugins {
        let name = plugin.name().to_owned();
        registry.ensure_not_protected(&name)?;
        registry.register_plugin(Arc::new(plugin))?;
        names.push(name);
    }
    Ok(names)
}

fn is_library(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("so" | "dll" | "dylib")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_directory_loads_no_plugins() {
        let dir = tempfile::tempdir().expect("temp dir");
        #[allow(unsafe_code)]
        let loaded = unsafe { load_dynamic_plugins(dir.path(), |_| None) }.expect("scan dir");
        assert!(loaded.is_empty());
        std::fs::write(dir.path().join("note.txt"), "x").expect("write");
        #[allow(unsafe_code)]
        let loaded = unsafe { load_dynamic_plugins(dir.path(), |_| None) }.expect("scan dir");
        assert!(loaded.is_empty());
    }

    #[test]
    fn non_library_extensions_are_not_loaded() {
        assert!(is_library(Path::new("plugin.so")));
        assert!(is_library(Path::new("plugin.dll")));
        assert!(is_library(Path::new("plugin.dylib")));
        assert!(!is_library(Path::new("plugin.txt")));
        assert!(!is_library(Path::new("plugin")));
    }
}
