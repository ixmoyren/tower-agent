//! MCP client 集成：按需连接与发现 MCP server，并把远端工具适配为本地 [`AgentTool`]。
//!
//! 本插件只实现 client。tower-agent 作为 MCP server 的入口属于宿主/门面层，
//! 不进入 agent runtime 或通用插件 SDK。
//!
//! 运行时行为：
//!
//! - **服务发现**：配置中的 server 可以先只登记不连接；`mcp_discover` 可列出全部已发现
//!   server，或在指定 server 时按需连接并执行 2026-07-28 `server/discover`（失败自动
//!   回退 `initialize`）与 `tools/list`。
//! - **懒连接**：`connect*` / `from_config` 不连接任何 server；只有工具调用或显式
//!   `mcp_discover(server=...)` 才建立连接。
//! - **心跳与空闲释放**：连接活跃期间后台任务按心跳间隔维持连接（旧协议用 `ping`，
//!   2026-07-28 用轻量列表请求 / 连接状态检查）；超过空闲时间无调用时自动断开并释放
//!   子进程 / HTTP 连接，下一次使用时再重连。
//! - **兼容直接工具模式**：`from_client` / `from_servers` 用于已经持有连接的宿主/测试，
//!   仍直接暴露 `mcp__<server>__<tool>` 工具。

mod config;
mod server;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use semver::Version;
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;
use tower::Service;
use tower_agent_provider::{ContentBlock, ImageContent, TextContent};
use tower_agent_runtime::{
    AgentError, AgentTool, AgentToolResult, ShutdownHook, ToolCallRequest, ToolRegistration,
    ToolResultStream,
};
use tower_mcp::{CallToolResult, Content, ResourceContent, client::McpClient};
use tracing::Instrument as _;

use tower_agent_plugin_sdk::{
    CapabilityId, PluginContext, PluginError, PluginKind, PluginManifest, StaticPlugin,
    ToolAnnotations, ToolDescriptor as PluginToolDescriptor, ToolNamespace, storage::ConfigStore,
};

use server::{McpServer, ServerMap};

pub use config::{
    CONFIG_KEY, DEFAULT_CALL_TIMEOUT, DEFAULT_CONNECT_TIMEOUT, DEFAULT_HEARTBEAT_INTERVAL,
    DEFAULT_IDLE_TIMEOUT, McpConfig, McpHttpConfig, McpProtocolMode, McpServerConfig,
    McpStdioConfig,
};
pub use server::{McpConnectionState, McpDiscovery, McpLifecycle, McpServerStatus, McpToolSummary};

/// `mcp_discover` 工具名。
pub const MCP_DISCOVER_TOOL: &str = "mcp_discover";
/// `mcp_call` 工具名。
pub const MCP_CALL_TOOL: &str = "mcp_call";
/// `mcp_status` 工具名。
pub const MCP_STATUS_TOOL: &str = "mcp_status";
/// `mcp_disconnect` 工具名。
pub const MCP_DISCONNECT_TOOL: &str = "mcp_disconnect";

/// 懒连接模式暴露的全部 MCP 管理工具名。
pub const META_TOOL_NAMES: [&str; 4] = [
    MCP_DISCOVER_TOOL,
    MCP_CALL_TOOL,
    MCP_STATUS_TOOL,
    MCP_DISCONNECT_TOOL,
];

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

    /// MCP `server/discover` 服务发现失败。
    #[error("MCP 服务器 `{server}` 服务发现失败：{message}")]
    Discover {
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

    /// MCP 心跳失败。
    #[error("MCP 服务器 `{server}` 心跳失败：{message}")]
    Heartbeat {
        /// 服务器名。
        server: String,
        /// 失败详情。
        message: String,
    },

    /// 配置中没有发现该服务器。
    #[error("MCP 服务器 `{0}` 未在配置中发现")]
    UnknownServer(String),

    /// 服务器在配置中被禁用。
    #[error("MCP 服务器 `{server}` 已被禁用")]
    Disabled {
        /// 服务器名。
        server: String,
    },

    /// 连接已经关闭，且该来源不可重连。
    #[error("MCP 服务器 `{0}` 的连接已关闭")]
    Closed(String),
}

/// 一个 MCP 服务器连接（对 [`McpServer`] 的公开弱包装）。
#[derive(Clone)]
pub struct McpConnection {
    inner: Arc<McpServer>,
}

impl McpConnection {
    /// 服务器名。
    #[must_use]
    pub fn server(&self) -> &str {
        self.inner.name()
    }

    /// 按需连接并返回服务发现信息（协议、能力、工具）。
    pub async fn discover(&self) -> Result<McpDiscovery, McpError> {
        self.inner.discover().await
    }

    /// 调用远端 MCP 工具。
    pub async fn call_tool(
        &self,
        tool: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpError> {
        self.inner.call_tool(tool, arguments).await
    }

    /// 关闭 MCP 连接并释放资源。
    pub async fn shutdown(&self) -> Result<(), McpError> {
        self.inner.shutdown().await
    }

    /// 当前状态快照（不触发连接）。
    #[must_use]
    pub fn status(&self) -> McpServerStatus {
        self.inner.status()
    }
}

/// 服务器注册表：保存已发现的配置（以及可选配置源用于动态刷新）。
struct McpRegistry {
    servers: StdMutex<ServerMap>,
    store: Option<Arc<dyn ConfigStore>>,
    project: Option<String>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl McpRegistry {
    fn from_servers(
        servers: ServerMap,
        store: Option<Arc<dyn ConfigStore>>,
        project: Option<String>,
    ) -> Self {
        Self {
            servers: StdMutex::new(servers),
            store,
            project,
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn snapshot(&self) -> Vec<Arc<McpServer>> {
        self.servers
            .lock()
            .expect("MCP server registry poisoned")
            .values()
            .cloned()
            .collect()
    }

    fn get(&self, name: &str) -> Option<Arc<McpServer>> {
        self.servers
            .lock()
            .expect("MCP server registry poisoned")
            .get(name)
            .cloned()
    }

    async fn refresh(&self) -> Result<(), McpError> {
        let Some(store) = self.store.clone() else {
            return Ok(());
        };
        let _guard = self.refresh_lock.lock().await;
        let project = self
            .project
            .as_deref()
            .ok_or_else(|| McpError::Configuration("MCP storage 刷新缺少项目作用域".to_owned()))?;
        let config = McpConfig::load_from_store(store.as_ref(), project).await?;
        let configured: BTreeMap<String, McpServerConfig> = match config {
            Some(config) => {
                config.validate()?;
                config.mcp_servers
            }
            None => BTreeMap::new(),
        };

        let existing = self
            .servers
            .lock()
            .expect("MCP server registry poisoned")
            .clone();
        let mut next = BTreeMap::new();
        let mut to_shutdown = Vec::new();
        for (name, config) in &configured {
            if let Some(old) = existing.get(name) {
                if old.matches_config(config) {
                    next.insert(name.clone(), Arc::clone(old));
                    continue;
                }
                to_shutdown.push(Arc::clone(old));
            }
            next.insert(
                name.clone(),
                Arc::new(McpServer::new_config(name.clone(), config.clone())),
            );
        }
        for (name, old) in existing {
            if !configured.contains_key(&name) {
                to_shutdown.push(old);
            }
        }
        *self.servers.lock().expect("MCP server registry poisoned") = next;
        for old in to_shutdown {
            old.shutdown().await?;
        }
        Ok(())
    }

    async fn get_or_refresh(&self, name: &str) -> Result<Arc<McpServer>, McpError> {
        if let Some(server) = self.get(name) {
            return Ok(server);
        }
        self.refresh().await?;
        self.get(name)
            .ok_or_else(|| McpError::UnknownServer(name.to_owned()))
    }
}

/// tower-agent 的静态内置 MCP client 插件。
///
/// 配置驱动构造的插件默认懒连接，只暴露 [`META_TOOL_NAMES`] 管理工具；
/// `from_client` / `from_servers` 保留直接 `mcp__<server>__<tool>` 工具模式。
pub struct McpPlugin {
    version: Version,
    registry: Arc<McpRegistry>,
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
    /// 从配置构造懒连接插件（只校验配置，不建立任何连接）。
    pub fn from_config(config: &McpConfig) -> Result<Self, McpError> {
        config.validate()?;
        let servers = config
            .mcp_servers
            .iter()
            .map(|(name, server_config)| {
                (
                    name.clone(),
                    Arc::new(McpServer::new_config(name.clone(), server_config.clone())),
                )
            })
            .collect();
        Ok(Self::from_registry(
            Arc::new(McpRegistry::from_servers(servers, None, None)),
            Vec::new(),
        ))
    }

    /// 从 SDK storage 读取配置并构造带动态刷新能力的懒连接插件。
    pub async fn from_store(
        store: Arc<dyn ConfigStore>,
        project: impl Into<String>,
    ) -> Result<Option<Self>, McpError> {
        let project = project.into();
        let Some(config) = McpConfig::load_from_store(store.as_ref(), &project).await? else {
            return Ok(None);
        };
        config.validate()?;
        let servers = config
            .mcp_servers
            .iter()
            .map(|(name, server_config)| {
                (
                    name.clone(),
                    Arc::new(McpServer::new_config(name.clone(), server_config.clone())),
                )
            })
            .collect();
        Ok(Some(Self::from_registry(
            Arc::new(McpRegistry::from_servers(
                servers,
                Some(store),
                Some(project),
            )),
            Vec::new(),
        )))
    }

    /// 从 SDK storage 读取配置并构造带动态刷新能力的懒连接插件；配置错误记录在 failures 中。
    pub async fn from_store_best_effort(
        store: Arc<dyn ConfigStore>,
        project: impl Into<String>,
    ) -> Result<Option<Self>, McpError> {
        let project = project.into();
        let Some(config) = McpConfig::load_from_store(store.as_ref(), &project).await? else {
            return Ok(None);
        };
        if let Err(error) = config.validate() {
            return Ok(Some(Self::empty(vec![McpServerFailure {
                server: "<config>".to_owned(),
                message: error.to_string(),
            }])));
        }
        let servers = config
            .mcp_servers
            .iter()
            .map(|(name, server_config)| {
                (
                    name.clone(),
                    Arc::new(McpServer::new_config(name.clone(), server_config.clone())),
                )
            })
            .collect();
        Ok(Some(Self::from_registry(
            Arc::new(McpRegistry::from_servers(
                servers,
                Some(store),
                Some(project),
            )),
            Vec::new(),
        )))
    }

    /// 从 SDK storage 读取配置并严格校验（懒连接，不主动连接服务器）。
    pub async fn connect_from_store(
        store: &dyn ConfigStore,
        project: &str,
    ) -> Result<Option<Self>, McpError> {
        let Some(config) = McpConfig::load_from_store(store, project).await? else {
            return Ok(None);
        };
        Self::from_config(&config).map(Some)
    }

    /// 从 SDK storage 读取配置并尽力构造（懒连接，不主动连接服务器）。
    pub async fn connect_from_store_best_effort(
        store: &dyn ConfigStore,
        project: &str,
    ) -> Result<Option<Self>, McpError> {
        let Some(config) = McpConfig::load_from_store(store, project).await? else {
            return Ok(None);
        };
        Ok(Some(Self::from_config_best_effort(&config)))
    }

    /// 按配置构造懒连接插件（只校验配置，不立即连接服务器）。
    pub async fn connect(config: &McpConfig) -> Result<Self, McpError> {
        Self::from_config(config)
    }

    /// 尽力校验配置并构造懒连接插件；配置错误保存在插件中。
    pub async fn connect_best_effort(config: &McpConfig) -> Self {
        Self::from_config_best_effort(config)
    }

    fn from_config_best_effort(config: &McpConfig) -> Self {
        if let Err(error) = config.validate() {
            return Self::empty(vec![McpServerFailure {
                server: "<config>".to_owned(),
                message: error.to_string(),
            }]);
        }
        Self::from_config(config).unwrap_or_else(|error| {
            Self::empty(vec![McpServerFailure {
                server: "<config>".to_owned(),
                message: error.to_string(),
            }])
        })
    }

    /// 使用一个已经连接并初始化的 MCP 客户端构造直接工具插件。
    pub async fn from_client(
        server: impl Into<String>,
        client: McpClient,
        call_timeout: Duration,
    ) -> Result<Self, McpError> {
        let server = Arc::new(McpServer::new_prebuilt(server, client, call_timeout));
        server.discover().await?;
        Ok(Self::from_servers(vec![server], Vec::new()))
    }

    /// 已发现的 MCP 服务器名（含未连接或禁用服务器）。
    #[must_use]
    pub fn server_names(&self) -> Vec<String> {
        self.registry
            .snapshot()
            .into_iter()
            .map(|server| server.name().to_owned())
            .collect()
    }

    /// 插件暴露给 agent 的工具名。
    #[must_use]
    pub fn tool_names(&self) -> &[String] {
        &self.tool_names
    }

    /// 启动阶段未能加载的配置错误。
    #[must_use]
    pub fn failures(&self) -> &[McpServerFailure] {
        &self.failures
    }

    /// 全部 MCP 服务器状态快照（不触发连接）。
    #[must_use]
    pub fn statuses(&self) -> Vec<McpServerStatus> {
        self.registry
            .snapshot()
            .into_iter()
            .map(|server| server.status())
            .collect()
    }

    /// 单个 MCP 服务器状态（不触发连接）。
    #[must_use]
    pub fn status(&self, server: &str) -> Option<McpServerStatus> {
        self.registry.get(server).map(|server| server.status())
    }

    /// 获取某个 MCP 服务器的连接包装。
    #[must_use]
    pub fn connection(&self, server: &str) -> Option<McpConnection> {
        self.registry
            .get(server)
            .map(|inner| McpConnection { inner })
    }

    /// 全部 MCP 服务器的连接包装（不触发连接）。
    #[must_use]
    pub fn connections(&self) -> Vec<McpConnection> {
        self.registry
            .snapshot()
            .into_iter()
            .map(|inner| McpConnection { inner })
            .collect()
    }

    /// 从已配置的 storage 重新发现 MCP 服务器配置并协调连接。
    pub async fn refresh_servers(&self) -> Result<(), McpError> {
        self.registry.refresh().await
    }

    /// 关闭全部 MCP 客户端连接。
    pub async fn shutdown(&self) -> Vec<McpServerFailure> {
        shutdown_servers(&self.registry.snapshot()).await
    }

    fn from_registry(registry: Arc<McpRegistry>, failures: Vec<McpServerFailure>) -> Self {
        let tools = meta_tools(Arc::clone(&registry));
        Self::finish(registry, tools, failures)
    }

    fn from_servers(servers: Vec<Arc<McpServer>>, failures: Vec<McpServerFailure>) -> Self {
        let mut map = BTreeMap::new();
        for server in &servers {
            map.insert(server.name().to_owned(), Arc::clone(server));
        }
        let registry = Arc::new(McpRegistry::from_servers(map, None, None));
        let tools = direct_tools(&servers);
        Self::finish(registry, tools, failures)
    }

    fn empty(failures: Vec<McpServerFailure>) -> Self {
        let registry = Arc::new(McpRegistry::from_servers(BTreeMap::new(), None, None));
        Self::finish(registry, Vec::new(), failures)
    }

    fn finish(
        registry: Arc<McpRegistry>,
        tools: Vec<AgentTool>,
        failures: Vec<McpServerFailure>,
    ) -> Self {
        let tool_names = tools.iter().map(|tool| tool.name().to_owned()).collect();
        let descriptors = tools.iter().map(tool_descriptor).collect();
        Self {
            version: Version::parse(env!("CARGO_PKG_VERSION"))
                .expect("workspace package version must be semver"),
            registry,
            tools: StdMutex::new(tools),
            tool_names,
            descriptors,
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
            registry: Arc::clone(&self.registry),
        });
        context.register_extension(hook);
        Ok(())
    }

    fn shutdown(&self) -> Result<(), PluginError> {
        // 同步注册表停机接口无法 await；有 Tokio 时先启动异步关闭，异步宿主应同时把
        // 本插件注册为 ShutdownHook，以获得关闭完成点。
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let registry = Arc::clone(&self.registry);
            handle.spawn(async move {
                let _ = shutdown_servers(&registry.snapshot()).await;
            });
        }
        Ok(())
    }
}

/// 供插件扩展点注册的 MCP server 关闭 Hook。
struct McpServerShutdownHook {
    registry: Arc<McpRegistry>,
}

impl ShutdownHook for McpServerShutdownHook {
    fn shutdown(&self) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
        let registry = Arc::clone(&self.registry);
        Box::pin(async move {
            let failures = shutdown_servers(&registry.snapshot()).await;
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
        let registry = Arc::clone(&self.registry);
        Box::pin(async move {
            let failures = shutdown_servers(&registry.snapshot()).await;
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

async fn shutdown_servers(servers: &[Arc<McpServer>]) -> Vec<McpServerFailure> {
    let mut failures = Vec::new();
    for server in servers {
        if let Err(error) = server.shutdown().await {
            failures.push(McpServerFailure {
                server: server.name().to_owned(),
                message: error.to_string(),
            });
        }
    }
    failures
}

fn tool_descriptor(tool: &AgentTool) -> PluginToolDescriptor {
    PluginToolDescriptor {
        name: tool.name().to_owned(),
        description: tool.tool_description().to_owned(),
        parameters_json: tool.tool_parameters().to_string(),
        output_schema_json: tool.declared_output_schema().map(Value::to_string),
    }
}

fn direct_tools(servers: &[Arc<McpServer>]) -> Vec<AgentTool> {
    let mut used_names = BTreeSet::new();
    let mut tools = Vec::new();
    for server in servers {
        let server_name = server.name().to_owned();
        for definition in server.tools_snapshot() {
            let base = exposed_tool_name(&server_name, &definition.name);
            let name = unique_tool_name(base, &mut used_names);
            let description = definition.description.clone().unwrap_or_else(|| {
                format!(
                    "MCP 工具 `{}`，来自服务器 `{server_name}`。",
                    definition.name
                )
            });
            let label = definition
                .title
                .clone()
                .unwrap_or_else(|| definition.name.clone());
            let service = McpToolService {
                server: Arc::clone(server),
                remote_name: definition.name.clone(),
            };
            let mut tool = AgentTool::new(name, service)
                .label(label)
                .description(description)
                .parameters(definition.input_schema.clone())
                .namespace(ToolNamespace::new(server_name.clone()));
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
            tools.push(tool);
        }
    }
    tools
}

fn meta_tools(registry: Arc<McpRegistry>) -> Vec<AgentTool> {
    let namespace = ToolNamespace::new("mcp");
    [
        tool_discover(Arc::clone(&registry)),
        tool_call(registry.clone()),
        tool_status(Arc::clone(&registry)),
        tool_disconnect(registry),
    ]
    .into_iter()
    .map(|tool| tool.namespace(namespace.clone()))
    .collect()
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DiscoverToolParams {
    /// Optional server name. Omit to list discovered/configured servers without connecting;
    /// set it to lazily connect to that server and discover its protocol, capabilities and tools.
    #[serde(default)]
    server: Option<String>,
    /// Refresh server configuration from storage before discovery (default true).
    #[serde(default)]
    refresh: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CallToolParams {
    /// MCP server name.
    server: String,
    /// Remote MCP tool name.
    tool: String,
    /// Tool arguments as a JSON object (or a JSON string containing an object).
    #[serde(default)]
    arguments: Option<Value>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StatusToolParams {
    /// Optional server name filter.
    #[serde(default)]
    server: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DisconnectToolParams {
    /// Optional server name; omit to disconnect every connected MCP server.
    #[serde(default)]
    server: Option<String>,
}

fn tool_error(message: impl Into<String>) -> AgentToolResult {
    AgentToolResult::error(message)
}

fn result_with_json(text: impl Into<String>, value: Value) -> AgentToolResult {
    AgentToolResult {
        structured_content: Some(value),
        ..AgentToolResult::text(text)
    }
}

fn format_statuses(statuses: &[McpServerStatus]) -> String {
    if statuses.is_empty() {
        return "No MCP servers discovered.".to_owned();
    }
    statuses
        .iter()
        .map(|status| {
            let protocol = status
                .protocol_version
                .as_deref()
                .map(|version| format!(" protocol={version}"))
                .unwrap_or_default();
            let error = status
                .last_error
                .as_deref()
                .map(|error| format!(" error={error}"))
                .unwrap_or_default();
            format!(
                "- {} [{}] state={:?}{protocol} tools={}{error}",
                status.server,
                status.transport,
                status.state,
                status.tools.len()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalize_arguments(value: Option<Value>) -> Result<Value, String> {
    match value {
        None | Some(Value::Null) => Ok(json!({})),
        Some(Value::Object(_)) => Ok(value.unwrap_or_else(|| json!({}))),
        Some(Value::String(text)) => {
            let parsed: Value = serde_json::from_str(&text)
                .map_err(|error| format!("arguments JSON 无效：{error}"))?;
            if parsed.is_object() {
                Ok(parsed)
            } else {
                Err("arguments 必须是 JSON 对象".to_owned())
            }
        }
        Some(_) => Err("arguments 必须是 JSON 对象".to_owned()),
    }
}

async fn run_discover(
    registry: &McpRegistry,
    params: DiscoverToolParams,
) -> Result<AgentToolResult, String> {
    if params.refresh.unwrap_or(true) {
        registry
            .refresh()
            .await
            .map_err(|error| error.to_string())?;
    }
    match params.server.as_deref() {
        Some(name) => {
            let server = registry
                .get(name)
                .ok_or_else(|| format!("MCP 服务器 `{name}` 未在配置中发现"))?;
            if !server.status().enabled {
                return Err(format!("MCP 服务器 `{name}` 已被禁用"));
            }
            let discovery = server.discover().await.map_err(|error| error.to_string())?;
            let tool_names = discovery
                .tools
                .iter()
                .filter_map(|tool| tool.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ");
            let text = format!(
                "Discovered MCP server `{}` via {} lifecycle (protocol {}, {} tools).\nTools: {}",
                discovery.server,
                discovery.lifecycle,
                discovery.protocol_version,
                discovery.tools.len(),
                if tool_names.is_empty() {
                    "(none)"
                } else {
                    &tool_names
                }
            );
            let value = serde_json::to_value(&discovery).unwrap_or(Value::Null);
            Ok(result_with_json(text, value))
        }
        None => {
            let statuses = registry
                .snapshot()
                .into_iter()
                .map(|server| server.status())
                .collect::<Vec<_>>();
            let text = format_statuses(&statuses);
            Ok(result_with_json(text, json!({ "servers": statuses })))
        }
    }
}

async fn run_call(
    registry: &McpRegistry,
    params: CallToolParams,
    signal: Option<tokio_util::sync::CancellationToken>,
) -> Result<AgentToolResult, String> {
    let arguments = normalize_arguments(params.arguments)?;
    let server = registry
        .get_or_refresh(&params.server)
        .await
        .map_err(|error| error.to_string())?;
    if !server.status().enabled {
        return Err(format!("MCP 服务器 `{}` 已被禁用", params.server));
    }
    let server_name = server.name().to_owned();
    let remote_tool = params.tool.clone();
    let call = server.call_tool(&remote_tool, arguments);
    let result = match signal {
        Some(signal) => tokio::select! {
            _ = signal.cancelled() => {
                return Err(format!("MCP 工具 `{server_name}/{remote_tool}` 调用已取消"));
            }
            result = call => result,
        },
        None => call.await,
    };
    match result {
        Ok(result) => Ok(map_result(result, &server_name, &remote_tool)),
        Err(error) => Err(error.to_string()),
    }
}

fn run_status(registry: &McpRegistry, params: StatusToolParams) -> Result<AgentToolResult, String> {
    let statuses = match params.server.as_deref() {
        Some(name) => {
            let server = registry
                .get(name)
                .ok_or_else(|| format!("MCP 服务器 `{name}` 未在配置中发现"))?;
            vec![server.status()]
        }
        None => registry
            .snapshot()
            .into_iter()
            .map(|server| server.status())
            .collect(),
    };
    let text = format_statuses(&statuses);
    Ok(result_with_json(text, json!({ "servers": statuses })))
}

async fn run_disconnect(
    registry: &McpRegistry,
    params: DisconnectToolParams,
) -> Result<AgentToolResult, String> {
    let servers: Vec<Arc<McpServer>> = match params.server.as_deref() {
        Some(name) => {
            let server = registry
                .get(name)
                .ok_or_else(|| format!("MCP 服务器 `{name}` 未在配置中发现"))?;
            vec![server]
        }
        None => registry.snapshot(),
    };
    let mut disconnected = Vec::new();
    for server in servers {
        let was_connected = server.status().state == McpConnectionState::Connected;
        server.disconnect().await;
        if was_connected {
            disconnected.push(server.name().to_owned());
        }
    }
    let text = if disconnected.is_empty() {
        "No connected MCP servers needed disconnecting.".to_owned()
    } else {
        format!("Disconnected MCP servers: {}", disconnected.join(", "))
    };
    Ok(result_with_json(
        text,
        json!({
            "disconnected": disconnected,
        }),
    ))
}

fn tool_discover(registry: Arc<McpRegistry>) -> AgentTool {
    ToolRegistration::new::<DiscoverToolParams, _, _>(
        MCP_DISCOVER_TOOL,
        "Discover MCP servers without connecting. Omit `server` to list configured/discovered servers and their state; pass `server` to lazily connect via the latest 2026-07-28 `server/discover` lifecycle (falling back to `initialize` when needed) and return its capabilities and tools. Use `mcp_call` to invoke a discovered tool.",
        move |params, _request| {
            let registry = Arc::clone(&registry);
            async move {
                Ok(match run_discover(&registry, params).await {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
}

fn tool_call(registry: Arc<McpRegistry>) -> AgentTool {
    ToolRegistration::new::<CallToolParams, _, _>(
        MCP_CALL_TOOL,
        "Call a tool on an MCP server. The server is connected lazily on first use and released after the idle timeout; heartbeat keeps active connections alive. Pass `arguments` as a JSON object matching the tool's input schema.",
        move |params, request| {
            let registry = Arc::clone(&registry);
            async move {
                Ok(match run_call(&registry, params, request.signal).await {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
}

fn tool_status(registry: Arc<McpRegistry>) -> AgentTool {
    ToolRegistration::new::<StatusToolParams, _, _>(
        MCP_STATUS_TOOL,
        "Show MCP server discovery and connection status (state, lifecycle, protocol version, tool count, heartbeats, last error) without connecting.",
        move |params, _request| {
            let registry = Arc::clone(&registry);
            async move {
                Ok(match run_status(&registry, params) {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
}

fn tool_disconnect(registry: Arc<McpRegistry>) -> AgentTool {
    ToolRegistration::new::<DisconnectToolParams, _, _>(
        MCP_DISCONNECT_TOOL,
        "Disconnect one or all MCP servers and release their subprocess/HTTP resources immediately. Connections reconnect lazily the next time they are used.",
        move |params, _request| {
            let registry = Arc::clone(&registry);
            async move {
                Ok(match run_disconnect(&registry, params).await {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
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
    server: Arc<McpServer>,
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
        let server = Arc::clone(&self.server);
        let server_name = server.name().to_owned();
        let remote_name = self.remote_name.clone();
        let arguments = Value::Object(request.tool_call.arguments.as_object().clone());
        let signal = request.signal;
        let span = tracing::info_span!(
            "mcp.tool.call",
            "mcp.server" = %server_name,
            "mcp.tool" = %remote_name,
            "gen_ai.tool.name" = %remote_name,
            "gen_ai.tool.call.id" = %request.tool_call.id,
            "otel.status_code" = tracing::field::Empty,
        );
        Box::pin(
            async move {
                let call = server.call_tool(&remote_name, arguments);
                let result = match signal {
                    Some(signal) => tokio::select! {
                        _ = signal.cancelled() => Err(McpError::CallTool {
                            server: server_name.clone(),
                            tool: remote_name.clone(),
                            message: "调用已取消".to_owned(),
                        }),
                        result = call => result,
                    },
                    None => call.await,
                };
                let result = match result {
                    Ok(result) => map_result(result, &server_name, &remote_name),
                    Err(error) => {
                        tracing::Span::current().record("otel.status_code", "ERROR");
                        AgentToolResult::error(error.to_string())
                    }
                };
                Ok(ToolResultStream::once(result))
            }
            .instrument(span),
        )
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
        CallToolResult, McpRouter, ToolBuilder, ToolDefinition,
        client::{ChannelTransport, McpClient},
    };

    use super::*;

    #[derive(Debug, Deserialize, JsonSchema)]
    struct EchoInput {
        text: String,
    }

    async fn test_server(server: &str) -> Arc<McpServer> {
        let tool = ToolBuilder::new("echo")
            .description("回显文本")
            .handler(|input: EchoInput| async move { Ok(CallToolResult::text(input.text)) })
            .build();
        let router = McpRouter::new().server_info("test", "1.0.0").tool(tool);
        let client = McpClient::connect(ChannelTransport::new(router))
            .await
            .expect("connect");
        let server = Arc::new(McpServer::new_prebuilt(
            server,
            client,
            Duration::from_secs(5),
        ));
        server.discover().await.expect("server adapter");
        server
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
        let server = Arc::new(McpServer::new_test_with_definitions(
            "demo",
            vec![definition],
        ));
        let plugin = McpPlugin::from_servers(vec![server], Vec::new());
        assert_eq!(plugin.tool_names(), ["mcp__demo__read"]);
        assert_eq!(plugin.manifest().provides.len(), 1);
    }
}
