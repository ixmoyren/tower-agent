//! MCP client 集成：连接 MCP 服务器，并把远端工具适配为本地 [`AgentTool`]。
//!
//! 本插件只实现 client。tower-agent 作为 MCP server 的入口属于宿主/门面层，
//! 不进入 agent runtime 或通用插件 SDK。

mod config;

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use futures_util::future::BoxFuture;
use semver::Version;
use serde_json::{Value, json};
use thiserror::Error;
use tracing::Instrument as _;
use tokio::sync::RwLock;
use tower::Service;
use tower_agent_provider::{ContentBlock, ImageContent, TextContent};
use tower_agent_runtime::{
    AgentError, AgentTool, AgentToolResult, ShutdownHook, ToolCallRequest, ToolResultStream,
};
use tower_mcp::{
    CallToolResult, Content, ResourceContent, ToolDefinition,
    client::{HttpClientTransport, McpClient, StdioClientTransport},
};

use tower_agent_plugin_sdk::{
    CapabilityId, PluginContext, PluginError, PluginKind, PluginManifest, StaticPlugin,
    ToolAnnotations, ToolDescriptor as PluginToolDescriptor, ToolNamespace,
};

pub use config::{
    CONFIG_KEY, DEFAULT_CALL_TIMEOUT, McpConfig, McpHttpConfig, McpServerConfig, McpStdioConfig,
};

/// Wrap an MCP transport with trace-context injection when observability is on.
#[cfg(feature = "observability")]
fn trace_transport<T: tower_mcp::client::ClientTransport>(
    transport: T,
) -> tower_agent_observability::McpTraceTransport<T> {
    tower_agent_observability::McpTraceTransport::new(transport)
}

#[cfg(not(feature = "observability"))]
fn trace_transport<T>(transport: T) -> T {
    transport
}

/// MCP client 初始化、连接或调用错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum McpError {
    /// 配置文件格式或字段无效。
    #[error("MCP 配置错误：{0}")]
    Configuration(String),

    /// 某个 MCP 服务器连接失败。
    #[error("MCP 服务器 `{server}` 连接失败：{message}")]
    Connect {
        /// 服务器名。
        server: String,
        /// 失败详情。
        message: String,
    },

    /// MCP 初始化握手失败。
    #[error("MCP 服务器 `{server}` 初始化失败：{message}")]
    Initialize {
        /// 服务器名。
        server: String,
        /// 失败详情。
        message: String,
    },

    /// 获取 MCP 工具清单失败。
    #[error("MCP 服务器 `{server}` 工具发现失败：{message}")]
    ListTools {
        /// 服务器名。
        server: String,
        /// 失败详情。
        message: String,
    },

    /// MCP 工具调用失败。
    #[error("MCP 工具 `{server}/{tool}` 调用失败：{message}")]
    CallTool {
        /// 服务器名。
        server: String,
        /// 远端工具名。
        tool: String,
        /// 失败详情。
        message: String,
    },

    /// MCP 工具调用超过超时。
    #[error("MCP 工具 `{server}/{tool}` 在 {timeout_ms} ms 后超时")]
    Timeout {
        /// 服务器名。
        server: String,
        /// 远端工具名。
        tool: String,
        /// 超时毫秒数。
        timeout_ms: u64,
    },

    /// 连接已经关闭。
    #[error("MCP 服务器 `{0}` 的连接已关闭")]
    Closed(String),
}

/// 一个 MCP 服务器连接。
pub struct McpConnection {
    server: String,
    client: RwLock<Option<McpClient>>,
    call_timeout: Duration,
}

impl McpConnection {
    /// 服务器名。
    #[must_use]
    pub fn server(&self) -> &str {
        &self.server
    }

    /// 调用远端 MCP 工具。
    pub async fn call_tool(
        &self,
        tool: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpError> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| McpError::Closed(self.server.clone()))?;
        tokio::time::timeout(self.call_timeout, client.call_tool(tool, arguments))
            .await
            .map_err(|_| McpError::Timeout {
                server: self.server.clone(),
                tool: tool.to_owned(),
                timeout_ms: self.call_timeout.as_millis() as u64,
            })?
            .map_err(|error| McpError::CallTool {
                server: self.server.clone(),
                tool: tool.to_owned(),
                message: error.to_string(),
            })
    }

    /// 关闭 MCP 客户端的后台连接。
    pub async fn shutdown(&self) -> Result<(), McpError> {
        let client = self.client.write().await.take();
        if let Some(client) = client {
            client.shutdown().await.map_err(|error| McpError::Connect {
                server: self.server.clone(),
                message: error.to_string(),
            })?;
        }
        Ok(())
    }
}

/// 单个 MCP 服务器的运行状态；最终统一挂到 [`McpPlugin`] 下。
struct McpServerAdapter {
    server: String,
    connection: Arc<McpConnection>,
    tools: StdMutex<Vec<AgentTool>>,
    tool_names: Vec<String>,
    descriptors: Vec<PluginToolDescriptor>,
}

impl std::fmt::Debug for McpServerAdapter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpServerAdapter")
            .field("server", &self.server)
            .field("tools", &self.tool_names)
            .finish_non_exhaustive()
    }
}

impl McpServerAdapter {
    /// 初始化 MCP 客户端并发现全部工具。
    pub async fn connect(
        server: impl Into<String>,
        client: McpClient,
        call_timeout: Duration,
    ) -> Result<Self, McpError> {
        let server = server.into();
        tokio::time::timeout(
            call_timeout,
            client.initialize("tower-agent", env!("CARGO_PKG_VERSION")),
        )
        .await
        .map_err(|_| McpError::Initialize {
            server: server.clone(),
            message: format!("握手超过 {} ms", call_timeout.as_millis()),
        })?
        .map_err(|error| McpError::Initialize {
            server: server.clone(),
            message: error.to_string(),
        })?;
        let definitions = tokio::time::timeout(call_timeout, client.list_all_tools())
            .await
            .map_err(|_| McpError::ListTools {
                server: server.clone(),
                message: format!("工具发现超过 {} ms", call_timeout.as_millis()),
            })?
            .map_err(|error| McpError::ListTools {
                server: server.clone(),
                message: error.to_string(),
            })?;
        let connection = Arc::new(McpConnection {
            server: server.clone(),
            client: RwLock::new(Some(client)),
            call_timeout,
        });
        Self::from_definitions(server, connection, definitions)
    }

    /// MCP 服务器名。
    #[must_use]
    pub fn server(&self) -> &str {
        &self.server
    }

    fn from_definitions(
        server: String,
        connection: Arc<McpConnection>,
        definitions: Vec<ToolDefinition>,
    ) -> Result<Self, McpError> {
        let mut exposed = BTreeSet::new();
        let mut tools = Vec::with_capacity(definitions.len());
        let mut descriptors = Vec::with_capacity(definitions.len());

        for definition in definitions {
            let base = exposed_tool_name(&server, &definition.name);
            let name = unique_tool_name(base, &mut exposed);
            let description = definition.description.clone().unwrap_or_else(|| {
                format!("MCP 工具 `{}`，来自服务器 `{server}`。", definition.name)
            });
            let label = definition
                .title
                .clone()
                .unwrap_or_else(|| definition.name.clone());
            let service = McpToolService {
                connection: Arc::clone(&connection),
                remote_name: definition.name.clone(),
            };
            let mut tool = AgentTool::new(name.clone(), service)
                .label(label)
                .description(description)
                .parameters(definition.input_schema.clone())
                .namespace(ToolNamespace::new(server.clone()));
            if let Some(schema) = definition.output_schema.clone() {
                tool = tool.output_schema(schema);
            }
            if let Some(annotations) = &definition.annotations {
                tool = tool.annotations(ToolAnnotations {
                    read_only_hint: Some(annotations.read_only_hint),
                    destructive_hint: Some(annotations.destructive_hint),
                    idempotent_hint: Some(annotations.idempotent_hint),
                    open_world_hint: Some(annotations.open_world_hint),
                });
            }
            descriptors.push(PluginToolDescriptor {
                name: name.clone(),
                description: tool.tool_description().to_owned(),
                parameters_json: definition.input_schema.to_string(),
                output_schema_json: definition.output_schema.as_ref().map(Value::to_string),
            });
            tools.push(tool);
        }

        let tool_names = tools.iter().map(|tool| tool.name().to_owned()).collect();
        Ok(Self {
            server,
            connection,
            tools: StdMutex::new(tools),
            tool_names,
            descriptors,
        })
    }
}

/// tower-agent 的静态内置 MCP client 插件。
///
/// 一个插件可以同时连接多个 MCP server，但只声明一个名为 `mcp` 的插件清单。
pub struct McpPlugin {
    version: Version,
    servers: Arc<Vec<Arc<McpServerAdapter>>>,
    tools: StdMutex<Vec<AgentTool>>,
    tool_names: Vec<String>,
    descriptors: Vec<PluginToolDescriptor>,
    failures: Vec<McpServerFailure>,
}

impl std::fmt::Debug for McpPlugin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpPlugin")
            .field("servers", &self.server_names())
            .field("tools", &self.tool_names)
            .field("failures", &self.failures)
            .finish()
    }
}

impl McpPlugin {
    /// 从 SDK storage 读取配置并严格连接全部服务器。
    pub async fn connect_from_store(
        store: &dyn tower_agent_plugin_sdk::storage::ConfigStore,
        project: &str,
    ) -> Result<Option<Self>, McpError> {
        let Some(config) = McpConfig::load_from_store(store, project).await? else {
            return Ok(None);
        };
        Self::connect(&config).await.map(Some)
    }

    /// 从 SDK storage 读取配置，并尽力连接可用的服务器。
    pub async fn connect_from_store_best_effort(
        store: &dyn tower_agent_plugin_sdk::storage::ConfigStore,
        project: &str,
    ) -> Result<Option<Self>, McpError> {
        let Some(config) = McpConfig::load_from_store(store, project).await? else {
            return Ok(None);
        };
        Ok(Some(Self::connect_best_effort(&config).await))
    }

    /// 按配置连接全部已启用服务器；任一服务器失败时返回错误。
    pub async fn connect(config: &McpConfig) -> Result<Self, McpError> {
        config.validate()?;
        let mut servers = Vec::new();
        for (server, server_config) in config.enabled_servers() {
            servers.push(Arc::new(connect_server(server, server_config).await?));
        }
        Ok(Self::from_servers(servers, Vec::new()))
    }

    /// 尽力连接全部服务器；失败项保存在插件中，不影响其他服务器。
    pub async fn connect_best_effort(config: &McpConfig) -> Self {
        let mut servers = Vec::new();
        let mut failures = Vec::new();
        if let Err(error) = config.validate() {
            failures.push(McpServerFailure {
                server: "<config>".to_owned(),
                message: error.to_string(),
            });
            return Self::empty(failures);
        }
        for (server, server_config) in config.enabled_servers() {
            match connect_server(server, server_config).await {
                Ok(server) => servers.push(Arc::new(server)),
                Err(error) => failures.push(McpServerFailure {
                    server: server.to_owned(),
                    message: error.to_string(),
                }),
            }
        }
        Self::from_servers(servers, failures)
    }

    /// 使用一个已经连接并初始化的 MCP 客户端构造插件。
    pub async fn from_client(
        server: impl Into<String>,
        client: McpClient,
        call_timeout: Duration,
    ) -> Result<Self, McpError> {
        let server = McpServerAdapter::connect(server, client, call_timeout).await?;
        Ok(Self::from_servers(vec![Arc::new(server)], Vec::new()))
    }

    /// 已成功连接的 MCP 服务器名。
    #[must_use]
    pub fn server_names(&self) -> Vec<String> {
        self.servers
            .iter()
            .map(|server| server.server().to_owned())
            .collect()
    }

    /// 插件暴露给 agent 的工具名。
    #[must_use]
    pub fn tool_names(&self) -> &[String] {
        &self.tool_names
    }

    /// 启动阶段未能连接的服务器。
    #[must_use]
    pub fn failures(&self) -> &[McpServerFailure] {
        &self.failures
    }

    /// 关闭全部 MCP 客户端连接。
    pub async fn shutdown(&self) -> Vec<McpServerFailure> {
        shutdown_servers(&self.servers).await
    }

    fn from_servers(servers: Vec<Arc<McpServerAdapter>>, failures: Vec<McpServerFailure>) -> Self {
        let mut used_names = BTreeSet::new();
        let mut tools = Vec::new();
        let mut descriptors = Vec::new();
        for server in &servers {
            let server_tools = server.tools.lock().expect("MCP server tools poisoned");
            for (index, tool) in server_tools.iter().enumerate() {
                let name = unique_tool_name(tool.name().to_owned(), &mut used_names);
                let mut tool = tool.clone();
                if tool.name() != name {
                    tool = tool.with_name(name.clone());
                }
                let mut descriptor = server.descriptors.get(index).cloned().unwrap_or_else(|| {
                    PluginToolDescriptor {
                        name: name.clone(),
                        description: tool.tool_description().to_owned(),
                        parameters_json: tool.tool_parameters().to_string(),
                        output_schema_json: tool.declared_output_schema().map(Value::to_string),
                    }
                });
                descriptor.name = name;
                tools.push(tool);
                descriptors.push(descriptor);
            }
        }
        let tool_names = tools.iter().map(|tool| tool.name().to_owned()).collect();
        Self {
            version: Version::parse(env!("CARGO_PKG_VERSION"))
                .expect("workspace package version must be semver"),
            servers: Arc::new(servers),
            tools: StdMutex::new(tools),
            tool_names,
            descriptors,
            failures,
        }
    }

    fn empty(failures: Vec<McpServerFailure>) -> Self {
        Self {
            version: Version::parse(env!("CARGO_PKG_VERSION"))
                .expect("workspace package version must be semver"),
            servers: Arc::new(Vec::new()),
            tools: StdMutex::new(Vec::new()),
            tool_names: Vec::new(),
            descriptors: Vec::new(),
            failures,
        }
    }
}

impl StaticPlugin for McpPlugin {
    fn manifest(&self) -> PluginManifest {
        let tools = self.tools.lock().expect("MCP plugin tools poisoned");
        let mut manifest = PluginManifest::new("mcp", self.version.clone(), PluginKind::Static);
        for tool in tools.iter() {
            manifest =
                manifest.providing(CapabilityId::new("tool", tool.name()), self.version.clone());
        }
        manifest.tool_descriptors = self.descriptors.clone();
        manifest
    }

    fn install(&self, context: &mut PluginContext) -> Result<(), PluginError> {
        let tools = self.tools.lock().expect("MCP plugin tools poisoned");
        for tool in tools.iter() {
            context.register_tool(tool.clone());
        }
        // 让 Host::shutdown_async 统一 await MCP server 关闭，而不是依赖每个宿主
        // 单独把本插件注册到 ShutdownCoordinator。
        let hook: Arc<dyn ShutdownHook> = Arc::new(McpServerShutdownHook {
            servers: Arc::clone(&self.servers),
        });
        context.register_extension(hook);
        Ok(())
    }

    fn shutdown(&self) -> Result<(), PluginError> {
        // 同步注册表停机接口无法 await；有 Tokio 时先启动异步关闭，异步宿主应同时把
        // 本插件注册为 ShutdownHook，以获得关闭完成点。
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let servers = Arc::clone(&self.servers);
            handle.spawn(async move {
                let _ = shutdown_servers(&servers).await;
            });
        }
        Ok(())
    }
}

/// 供插件扩展点注册的 MCP server 关闭 Hook。
struct McpServerShutdownHook {
    servers: Arc<Vec<Arc<McpServerAdapter>>>,
}

impl ShutdownHook for McpServerShutdownHook {
    fn shutdown(&self) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
        let servers = Arc::clone(&self.servers);
        Box::pin(async move {
            let failures = shutdown_servers(&servers).await;
            if failures.is_empty() {
                Ok(())
            } else {
                Err(failures
                    .into_iter()
                    .map(|failure| format!("{}: {}", failure.server, failure.message))
                    .collect::<Vec<_>>()
                    .join("; "))
            }
        })
    }
}

impl ShutdownHook for McpPlugin {
    fn shutdown(&self) -> BoxFuture<'static, Result<(), String>> {
        let plugin = self.servers.clone();
        Box::pin(async move {
            let failures = shutdown_servers(&plugin).await;
            if failures.is_empty() {
                Ok(())
            } else {
                Err(failures
                    .into_iter()
                    .map(|failure| format!("{}: {}", failure.server, failure.message))
                    .collect::<Vec<_>>()
                    .join("; "))
            }
        })
    }
}

/// 单个 MCP 服务器连接失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerFailure {
    /// 服务器名。
    pub server: String,
    /// 失败详情。
    pub message: String,
}

async fn shutdown_servers(servers: &[Arc<McpServerAdapter>]) -> Vec<McpServerFailure> {
    let mut failures = Vec::new();
    for server in servers {
        if let Err(error) = server.connection.shutdown().await {
            failures.push(McpServerFailure {
                server: server.server().to_owned(),
                message: error.to_string(),
            });
        }
    }
    failures
}

async fn connect_server(
    server: &str,
    config: &McpServerConfig,
) -> Result<McpServerAdapter, McpError> {
    let call_timeout = config.call_timeout();
    let client = match config {
        McpServerConfig::Stdio(config) => {
            let mut command = tokio::process::Command::new(&config.command);
            command.args(&config.args).envs(&config.env);
            if let Some(cwd) = &config.cwd {
                command.current_dir(cwd);
            }
            let transport = StdioClientTransport::spawn_command(&mut command)
                .await
                .map_err(|error| McpError::Connect {
                    server: server.to_owned(),
                    message: error.to_string(),
                })?;
            McpClient::connect(trace_transport(transport))
                .await
                .map_err(|error| McpError::Connect {
                    server: server.to_owned(),
                    message: error.to_string(),
                })?
        }
        McpServerConfig::Http(config) => {
            let mut transport = HttpClientTransport::new(&config.url);
            for (name, value) in &config.headers {
                transport = transport.header(name, value);
            }
            if let Some(env) = &config.bearer_token_env {
                let token = std::env::var(env).map_err(|error| {
                    McpError::Configuration(format!("读取 MCP 认证环境变量 `{env}` 失败：{error}"))
                })?;
                transport = transport.bearer_token(token);
            }
            McpClient::connect(trace_transport(transport))
                .await
                .map_err(|error| McpError::Connect {
                    server: server.to_owned(),
                    message: error.to_string(),
                })?
        }
    };
    McpServerAdapter::connect(server, client, call_timeout).await
}

fn exposed_tool_name(server: &str, tool: &str) -> String {
    let raw = format!("mcp__{server}__{tool}");
    raw.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn unique_tool_name(candidate: String, used: &mut BTreeSet<String>) -> String {
    if used.insert(candidate.clone()) {
        return candidate;
    }
    for suffix in 2usize.. {
        let next = format!("{candidate}_{suffix}");
        if used.insert(next.clone()) {
            return next;
        }
    }
    unreachable!("usize 后缀空间不可能耗尽")
}

#[derive(Clone)]
struct McpToolService {
    connection: Arc<McpConnection>,
    remote_name: String,
}

impl Service<ToolCallRequest> for McpToolService {
    type Response = ToolResultStream;
    type Error = AgentError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: ToolCallRequest) -> Self::Future {
        let connection = Arc::clone(&self.connection);
        let remote_name = self.remote_name.clone();
        let arguments = Value::Object(request.tool_call.arguments.as_object().clone());
        let signal = request.signal;
        let span = tracing::info_span!(
            "mcp.tool.call",
            "mcp.server" = %connection.server(),
            "mcp.tool" = %remote_name,
            "gen_ai.tool.name" = %remote_name,
            "gen_ai.tool.call.id" = %request.tool_call.id,
            "otel.status_code" = tracing::field::Empty,
        );
        Box::pin(async move {
            let call = connection.call_tool(&remote_name, arguments);
            let result = match signal {
                Some(signal) => tokio::select! {
                    _ = signal.cancelled() => Err(McpError::CallTool {
                        server: connection.server().to_owned(),
                        tool: remote_name.clone(),
                        message: "调用已取消".to_owned(),
                    }),
                    result = call => result,
                },
                None => call.await,
            };
            let result = match result {
                Ok(result) => map_result(result, connection.server(), &remote_name),
                Err(error) => {
                    tracing::Span::current().record("otel.status_code", "ERROR");
                    AgentToolResult::error(error.to_string())
                }
            };
            Ok(ToolResultStream::once(result))
        }
        .instrument(span))
    }
}

fn map_result(result: CallToolResult, server: &str, tool: &str) -> AgentToolResult {
    let raw_content = serde_json::to_value(&result.content).ok();
    let content = result
        .content
        .into_iter()
        .map(map_content)
        .collect::<Vec<_>>();
    AgentToolResult {
        content,
        details: Some(json!({
            "server": server,
            "tool": tool,
            "content": raw_content,
            "meta": result.meta,
        })),
        structured_content: result.structured_content,
        is_error: result.is_error,
        ..AgentToolResult::default()
    }
}

fn map_content(content: Content) -> ContentBlock {
    match content {
        Content::Text { text, .. } => ContentBlock::Text(TextContent {
            text,
            text_signature: None,
        }),
        Content::Image {
            data, mime_type, ..
        } => ContentBlock::Image(ImageContent { data, mime_type }),
        Content::Audio {
            data, mime_type, ..
        } => text_block(format!(
            "[MCP 音频内容：{mime_type}，base64 长度 {}]",
            data.len()
        )),
        Content::Resource { resource, .. } => {
            let ResourceContent {
                uri,
                mime_type,
                text,
                blob,
                ..
            } = resource;
            if let Some(text) = text {
                text_block(text)
            } else if mime_type
                .as_deref()
                .is_some_and(|mime| mime.starts_with("image/"))
            {
                blob.map_or_else(
                    || text_block(format!("[MCP 资源：{uri}]")),
                    |data| {
                        ContentBlock::Image(ImageContent {
                            data,
                            mime_type: mime_type
                                .unwrap_or_else(|| "application/octet-stream".to_owned()),
                        })
                    },
                )
            } else {
                text_block(format!(
                    "[MCP 二进制资源：{} ({})]",
                    uri,
                    mime_type.unwrap_or_else(|| "application/octet-stream".to_owned())
                ))
            }
        }
        Content::ResourceLink {
            uri,
            name,
            title,
            mime_type,
            ..
        } => text_block(format!(
            "[MCP 资源链接：{} ({}){}]",
            title.as_deref().unwrap_or(&name),
            uri,
            mime_type.map_or_else(String::new, |mime| format!(", {mime}"))
        )),
        _ => text_block("[MCP 返回了当前版本不支持的 content 类型]".to_owned()),
    }
}

fn text_block(text: String) -> ContentBlock {
    ContentBlock::Text(TextContent {
        text,
        text_signature: None,
    })
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use schemars::JsonSchema;
    use serde::Deserialize;
    use tower_mcp::{
        CallToolResult, McpRouter, ToolBuilder,
        client::{ChannelTransport, McpClient},
    };

    use super::*;

    #[derive(Debug, Deserialize, JsonSchema)]
    struct EchoInput {
        text: String,
    }

    async fn test_server(server: &str) -> Arc<McpServerAdapter> {
        let tool = ToolBuilder::new("echo")
            .description("回显文本")
            .handler(|input: EchoInput| async move { Ok(CallToolResult::text(input.text)) })
            .build();
        let router = McpRouter::new().server_info("test", "1.0.0").tool(tool);
        let client = McpClient::connect(ChannelTransport::new(router))
            .await
            .expect("connect");
        Arc::new(
            McpServerAdapter::connect(server, client, Duration::from_secs(5))
                .await
                .expect("server adapter"),
        )
    }

    async fn test_plugin() -> Arc<McpPlugin> {
        let server = test_server("demo").await;
        Arc::new(McpPlugin::from_servers(vec![server], Vec::new()))
    }

    #[tokio::test]
    async fn installs_and_calls_remote_mcp_tools() {
        let plugin = test_plugin().await;
        let mut context = PluginContext::new();
        plugin.install(&mut context).expect("install");
        let tool = context
            .tools()
            .iter()
            .find(|tool| tool.name() == "mcp__demo__echo")
            .expect("MCP tool")
            .clone();

        let mut stream = tool
            .call(ToolCallRequest::new(tower_agent_provider::ToolCall {
                id: "call-1".to_owned(),
                name: tool.name().to_owned(),
                arguments: tower_agent_provider::Arguments::from(
                    json!({"text": "hello"})
                        .as_object()
                        .expect("object")
                        .clone(),
                ),
                thought_signature: None,
                namespace: None,
            }))
            .await
            .expect("call");
        let result = futures_util::StreamExt::next(&mut stream)
            .await
            .expect("result");
        assert!(!result.is_error);
        assert_eq!(result.content, vec![text_block("hello".to_owned())]);
        assert_eq!(
            result
                .details
                .as_ref()
                .and_then(|details| details.get("server")),
            Some(&json!("demo"))
        );

        assert!(plugin.shutdown().await.is_empty());
    }

    #[tokio::test]
    async fn plugin_disambiguates_duplicate_exposed_tool_names() {
        let first = test_server("a.b").await;
        let second = test_server("a_b").await;
        let plugin = McpPlugin::from_servers(vec![first, second], Vec::new());
        assert_eq!(plugin.tool_names(), ["mcp__a_b__echo", "mcp__a_b__echo_2"]);
    }

    #[test]
    fn tool_names_are_sanitized() {
        assert_eq!(
            exposed_tool_name("my server", "read.file"),
            "mcp__my_server__read_file"
        );
    }

    #[test]
    fn parses_manifest_and_annotations() {
        let definition = ToolDefinition {
            name: "read".to_owned(),
            title: Some("Read".to_owned()),
            description: Some("read file".to_owned()),
            input_schema: json!({"type": "object"}),
            output_schema: Some(json!({"type": "object"})),
            icons: None,
            annotations: Some(tower_mcp::ToolAnnotations {
                title: None,
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: false,
            }),
            execution: None,
            meta: None,
        };
        let connection = Arc::new(McpConnection {
            server: "demo".to_owned(),
            client: RwLock::new(None),
            call_timeout: Duration::from_secs(1),
        });
        let server =
            McpServerAdapter::from_definitions("demo".to_owned(), connection, vec![definition])
                .expect("server adapter");
        let plugin = McpPlugin::from_servers(vec![Arc::new(server)], Vec::new());
        assert_eq!(plugin.tool_names(), ["mcp__demo__read"]);
        assert_eq!(plugin.manifest().provides.len(), 1);
    }
}
