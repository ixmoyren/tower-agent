//! Rust 扩展与宿主侧注册共用的工具编写 API。

use std::future::Future;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tower_agent_runtime::{
    AgentError, AgentTool, AgentToolResult, ToolCallRequest,
    ToolRegistration as CoreToolRegistration,
};

pub use tower_agent_runtime::{ToolAnnotations, ToolExposure, ToolNamespace, ToolRegistration};

/// 面向模型或可由 codemode 调用的工具的完整元数据。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolMetadata {
    /// 模型和宿主路由器使用的工具名。
    pub name: String,
    /// 面向用户的 UI 标签。
    pub label: Option<String>,
    /// 面向模型的描述。
    pub description: String,
    /// 显式参数 Schema；省略时由类型化注册自动生成。
    pub parameters: Option<Value>,
    /// 结构化工具输出的 Schema。
    pub output_schema: Option<Value>,
    /// 模型与其他工具访问该工具的方式。
    pub exposure: Option<ToolExposure>,
    /// 命名空间与分组元数据。
    pub namespace: Option<ToolNamespace>,
    /// MCP 风格的行为提示。
    pub annotations: Option<ToolAnnotations>,
}

impl ToolMetadata {
    /// 用必需的名称和描述构造元数据。
    #[must_use]
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            label: None,
            description: description.into(),
            parameters: None,
            output_schema: None,
            exposure: None,
            namespace: None,
            annotations: None,
        }
    }

    /// 设置 UI 标签。
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// 覆盖参数 Schema。
    #[must_use]
    pub fn parameters(mut self, parameters: Value) -> Self {
        self.parameters = Some(parameters);
        self
    }

    /// 设置结构化输出 Schema。
    #[must_use]
    pub fn output_schema(mut self, schema: Value) -> Self {
        self.output_schema = Some(schema);
        self
    }

    /// 设置工具暴露方式。
    #[must_use]
    pub fn exposure(mut self, exposure: ToolExposure) -> Self {
        self.exposure = Some(exposure);
        self
    }

    /// 设置命名空间与分组元数据。
    #[must_use]
    pub fn namespace(mut self, namespace: ToolNamespace) -> Self {
        self.namespace = Some(namespace);
        self
    }

    /// 设置 MCP 风格的行为提示。
    #[must_use]
    pub fn annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = Some(annotations);
        self
    }
}

/// 将 SDK 元数据应用到现有 [`AgentTool`]。
pub trait AgentToolMetadataExt {
    /// 替换名称，并附加 `metadata` 中声明的全部元数据。
    fn with_metadata(self, metadata: ToolMetadata) -> AgentTool;
}

impl AgentToolMetadataExt for AgentTool {
    fn with_metadata(self, metadata: ToolMetadata) -> AgentTool {
        let ToolMetadata {
            name,
            label,
            description,
            parameters,
            output_schema,
            exposure,
            namespace,
            annotations,
        } = metadata;
        let mut tool = self.with_name(name).description(description);
        if let Some(label) = label {
            tool = tool.label(label);
        }
        if let Some(parameters) = parameters {
            tool = tool.parameters(parameters);
        }
        if let Some(output_schema) = output_schema {
            tool = tool.output_schema(output_schema);
        }
        if let Some(exposure) = exposure {
            tool = tool.exposure(exposure);
        }
        if let Some(namespace) = namespace {
            tool = tool.namespace(namespace);
        }
        if let Some(annotations) = annotations {
            tool = tool.annotations(annotations);
        }
        tool
    }
}

/// 使用完整工具元数据注册类型化处理器。
///
/// 除非 [`ToolMetadata::parameters`] 覆盖，参数 Schema 由 `P` 生成。
pub fn typed<P, F, Fut>(metadata: ToolMetadata, handler: F) -> AgentTool
where
    P: DeserializeOwned + JsonSchema + Send + 'static,
    F: Fn(P, ToolCallRequest) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Result<AgentToolResult, AgentError>> + Send + 'static,
{
    let name = metadata.name.clone();
    let description = metadata.description.clone();
    CoreToolRegistration::new::<P, _, _>(name, description, handler).with_metadata(metadata)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use semver::Version;
    use serde::Deserialize;

    use super::*;
    use crate::{
        CapabilityId, PluginContext, PluginError, PluginKind, PluginManifest, StaticPlugin,
        declare_plugin,
    };

    #[derive(Deserialize, JsonSchema)]
    struct Echo {
        text: String,
    }

    #[test]
    fn rust_plugin_registers_a_tool_with_full_metadata() {
        let metadata = ToolMetadata::new("demo.echo", "Echo text")
            .label("Echo")
            .output_schema(serde_json::json!({
                "type": "object",
                "properties": { "text": { "type": "string" } }
            }))
            .exposure(ToolExposure::Codemode)
            .namespace(ToolNamespace {
                name: "demo".to_owned(),
                aliases: vec!["examples".to_owned()],
                description: Some("Demo tools".to_owned()),
                instructions: Some("Use for SDK tests".to_owned()),
            })
            .annotations(ToolAnnotations {
                read_only_hint: Some(true),
                destructive_hint: Some(false),
                idempotent_hint: Some(true),
                open_world_hint: Some(false),
            });
        let tool = typed::<Echo, _, _>(metadata, |params: Echo, _request| async move {
            Ok(AgentToolResult::text(params.text))
        });
        let tool = Mutex::new(Some(tool));

        let plugin = declare_plugin!(
            PluginManifest::new("metadata-plugin", Version::new(1, 0, 0), PluginKind::Static)
                .providing(
                    CapabilityId::new("tool", "demo.echo"),
                    Version::new(1, 0, 0)
                ),
            move |context: &mut PluginContext| -> Result<(), PluginError> {
                let tool = tool
                    .lock()
                    .expect("tool mutex poisoned")
                    .take()
                    .expect("tool installed once");
                context.register_tool(tool);
                Ok(())
            }
        );
        let mut context = PluginContext::new();
        plugin.install(&mut context).expect("install plugin");

        let registered = context.tools().first().expect("registered tool");
        assert_eq!(registered.name(), "demo.echo");
        assert_eq!(registered.display_label(), "Echo");
        assert_eq!(registered.tool_description(), "Echo text");
        assert_eq!(registered.declared_exposure(), ToolExposure::Codemode);
        assert_eq!(
            registered
                .tool_namespace()
                .map(|namespace| namespace.name.as_str()),
            Some("demo")
        );
        assert_eq!(
            registered
                .tool_annotations()
                .and_then(|annotations| annotations.read_only_hint),
            Some(true)
        );
        assert!(registered.declared_output_schema().is_some());
        assert_eq!(
            registered
                .tool_parameters()
                .get("properties")
                .and_then(Value::as_object)
                .and_then(|properties| properties.get("text"))
                .and_then(|schema| schema.get("type"))
                .and_then(Value::as_str),
            Some("string")
        );
    }
}
