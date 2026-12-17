//! 单个 MCP 服务器的懒连接、协议发现、心跳与空闲释放。
//!
//! 每个 [`McpServer`] 在第一次被使用时才创建传输并完成 `server/discover`（2026-07-28）
//! 或 `initialize`（兼容协议）握手。连接建立后由后台任务定期发送心跳；超过空闲时间没有
//! 用户调用时自动断开并释放子进程 / HTTP 连接，下次使用时重新连接。

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, RwLock, watch};
use tower_mcp::{
    CallToolResult, ProtocolSupport,
    client::{HttpClientTransport, McpClient, StdioClientTransport},
    protocol::{ServerCapabilities, ToolDefinition},
};

use super::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_IDLE_TIMEOUT, McpError,
    McpProtocolMode, McpServerConfig,
};

/// 客户端在 MCP 握手中报告的名称。
pub(crate) const CLIENT_NAME: &str = "tower-agent";
/// 客户端版本（来自 Cargo 包版本）。
pub(crate) const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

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

/// 连接使用的协议生命周期。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpLifecycle {
    /// 2026-07-28 无状态 `server/discover` 生命周期。
    Discover,
    /// 兼容的 `initialize` 握手生命周期。
    Initialize,
}

impl McpLifecycle {
    /// 稳定字符串表示。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Discover => "discover",
            Self::Initialize => "initialize",
        }
    }
}

impl std::fmt::Display for McpLifecycle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 单个 MCP 服务器的连接状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectionState {
    /// 尚未连接（懒连接尚未被触发，或已空闲释放）。
    Disconnected,
    /// 正在建立连接与发现能力。
    Connecting,
    /// 已连接。
    Connected,
    /// 最近一次连接失败。
    Failed,
}

/// 已发现远端工具的概要信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolSummary {
    /// 远端工具名。
    pub name: String,
    /// 可选的显示标题。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 可选描述。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl From<&ToolDefinition> for McpToolSummary {
    fn from(definition: &ToolDefinition) -> Self {
        Self {
            name: definition.name.clone(),
            title: definition.title.clone(),
            description: definition.description.clone(),
        }
    }
}

/// 单个 MCP 服务器的运行状态快照（不会触发连接）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerStatus {
    /// 服务器名。
    pub server: String,
    /// 传输类型（`stdio` / `http` / `prebuilt` / `test`）。
    pub transport: String,
    /// 配置中是否启用。
    pub enabled: bool,
    /// 当前连接状态。
    pub state: McpConnectionState,
    /// 最近一次成功协商的生命周期。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<McpLifecycle>,
    /// 最近一次成功协商的协议版本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    /// 远端 server capabilities（JSON 表示）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Value>,
    /// 远端服务器实现信息（JSON 表示）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_info: Option<Value>,
    /// 远端使用说明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// 已发现工具摘要。
    #[serde(default)]
    pub tools: Vec<McpToolSummary>,
    /// 心跳间隔（毫秒）；0 表示关闭。
    pub heartbeat_interval_ms: u64,
    /// 空闲释放超时（毫秒）；0 表示不自动释放。
    pub idle_timeout_ms: u64,
    /// 最近一次连接建立时间（Unix 毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_at_ms: Option<u64>,
    /// 最近一次被使用时间（Unix 毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_ms: Option<u64>,
    /// 最近一次心跳时间（Unix 毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heartbeat_ms: Option<u64>,
    /// 成功心跳次数。
    #[serde(default)]
    pub heartbeats: u64,
    /// 重连次数（首次连接不计）。
    #[serde(default)]
    pub reconnects: u64,
    /// 最近一次错误。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// 按需连接并发现得到的 MCP 服务器信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpDiscovery {
    /// 服务器名。
    pub server: String,
    /// 传输类型。
    pub transport: String,
    /// 当前使用的协议生命周期。
    pub lifecycle: McpLifecycle,
    /// 当前协商的协议版本。
    pub protocol_version: String,
    /// 服务器声明支持的协议版本。
    #[serde(default)]
    pub supported_versions: Vec<String>,
    /// 服务器实现信息。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_info: Option<Value>,
    /// 服务器能力。
    pub capabilities: Value,
    /// 服务器使用说明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// 服务器暴露的工具（完整协议定义）。
    #[serde(default)]
    pub tools: Vec<Value>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct McpServerSettings {
    pub(crate) call_timeout: Duration,
    pub(crate) connect_timeout: Duration,
    pub(crate) heartbeat_interval: Duration,
    pub(crate) idle_timeout: Duration,
    pub(crate) protocol: McpProtocolMode,
}

impl From<&McpServerConfig> for McpServerSettings {
    fn from(config: &McpServerConfig) -> Self {
        Self {
            call_timeout: config.call_timeout(),
            connect_timeout: config.connect_timeout(),
            heartbeat_interval: config.heartbeat_interval(),
            idle_timeout: config.idle_timeout(),
            protocol: config.protocol_mode(),
        }
    }
}

#[cfg(test)]
type ClientFactory =
    Arc<dyn Fn(ProtocolSupport) -> BoxFuture<'static, Result<McpClient, McpError>> + Send + Sync>;

#[derive(Clone)]
enum TransportSource {
    Config(McpServerConfig),
    Prebuilt(Arc<AsyncMutex<Option<McpClient>>>),
    #[cfg(test)]
    Factory(ClientFactory),
}

struct ActiveConnection {
    client: RwLock<Option<McpClient>>,
    lifecycle: McpLifecycle,
    protocol_version: String,
    supported_versions: Vec<String>,
    capabilities: ServerCapabilities,
    server_info: Option<Value>,
    instructions: Option<String>,
    generation: u64,
    last_used: StdMutex<Instant>,
    last_heartbeat: StdMutex<Instant>,
    in_flight: AtomicUsize,
    shutdown_tx: watch::Sender<bool>,
}

impl ActiveConnection {
    fn touch(&self) {
        *self.last_used.lock().expect("MCP last_used poisoned") = Instant::now();
    }

    fn last_used(&self) -> Instant {
        *self.last_used.lock().expect("MCP last_used poisoned")
    }

    fn last_heartbeat(&self) -> Instant {
        *self
            .last_heartbeat
            .lock()
            .expect("MCP last_heartbeat poisoned")
    }

    fn mark_heartbeat(&self) {
        *self
            .last_heartbeat
            .lock()
            .expect("MCP last_heartbeat poisoned") = Instant::now();
    }
}

struct InFlightGuard {
    active: Arc<ActiveConnection>,
}

impl InFlightGuard {
    fn new(active: Arc<ActiveConnection>) -> Self {
        active.in_flight.fetch_add(1, Ordering::AcqRel);
        Self { active }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.active.in_flight.fetch_sub(1, Ordering::AcqRel);
        self.active.touch();
    }
}

struct EstablishedSession {
    client: McpClient,
    lifecycle: McpLifecycle,
    protocol_version: String,
    supported_versions: Vec<String>,
    capabilities: ServerCapabilities,
    server_info: Option<Value>,
    instructions: Option<String>,
    tools: Vec<ToolDefinition>,
}

/// 单个 MCP 服务器的懒连接管理。
pub(crate) struct McpServer {
    name: String,
    config: Option<McpServerConfig>,
    source: TransportSource,
    settings: McpServerSettings,
    state: RwLock<Option<Arc<ActiveConnection>>>,
    connect_lock: AsyncMutex<()>,
    status: StdMutex<McpServerStatus>,
    active_generation: StdMutex<Option<u64>>,
    tools: StdMutex<Vec<ToolDefinition>>,
    heartbeat_task: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    learned_lifecycle: StdMutex<Option<McpLifecycle>>,
    ever_connected: AtomicBool,
    next_generation: AtomicU64,
}

impl std::fmt::Debug for McpServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpServer")
            .field("server", &self.name)
            .field("transport", &self.transport_name())
            .finish_non_exhaustive()
    }
}

impl McpServer {
    pub(crate) fn new_config(name: impl Into<String>, config: McpServerConfig) -> Self {
        let name = name.into();
        let settings = McpServerSettings::from(&config);
        let status = Self::initial_status(
            &name,
            config.transport_name().to_owned(),
            config.enabled(),
            settings,
        );
        Self {
            name,
            config: Some(config.clone()),
            source: TransportSource::Config(config),
            settings,
            state: RwLock::new(None),
            connect_lock: AsyncMutex::new(()),
            status: StdMutex::new(status),
            active_generation: StdMutex::new(None),
            tools: StdMutex::new(Vec::new()),
            heartbeat_task: StdMutex::new(None),
            learned_lifecycle: StdMutex::new(None),
            ever_connected: AtomicBool::new(false),
            next_generation: AtomicU64::new(0),
        }
    }

    pub(crate) fn new_prebuilt(
        name: impl Into<String>,
        client: McpClient,
        call_timeout: Duration,
    ) -> Self {
        let name = name.into();
        let settings = McpServerSettings {
            call_timeout,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            protocol: McpProtocolMode::Auto,
        };
        let status = Self::initial_status(&name, "prebuilt".to_owned(), true, settings);
        Self {
            name,
            config: None,
            source: TransportSource::Prebuilt(Arc::new(AsyncMutex::new(Some(client)))),
            settings,
            state: RwLock::new(None),
            connect_lock: AsyncMutex::new(()),
            status: StdMutex::new(status),
            active_generation: StdMutex::new(None),
            tools: StdMutex::new(Vec::new()),
            heartbeat_task: StdMutex::new(None),
            learned_lifecycle: StdMutex::new(None),
            ever_connected: AtomicBool::new(false),
            next_generation: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_test_factory(
        name: impl Into<String>,
        settings: McpServerSettings,
        factory: ClientFactory,
    ) -> Self {
        let name = name.into();
        let status = Self::initial_status(&name, "test".to_owned(), true, settings);
        Self {
            name,
            config: None,
            source: TransportSource::Factory(factory),
            settings,
            state: RwLock::new(None),
            connect_lock: AsyncMutex::new(()),
            status: StdMutex::new(status),
            active_generation: StdMutex::new(None),
            tools: StdMutex::new(Vec::new()),
            heartbeat_task: StdMutex::new(None),
            learned_lifecycle: StdMutex::new(None),
            ever_connected: AtomicBool::new(false),
            next_generation: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_test_with_definitions(
        name: impl Into<String>,
        definitions: Vec<ToolDefinition>,
    ) -> Self {
        let name = name.into();
        let settings = McpServerSettings {
            call_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(5),
            heartbeat_interval: Duration::ZERO,
            idle_timeout: Duration::ZERO,
            protocol: McpProtocolMode::Auto,
        };
        let mut status = Self::initial_status(&name, "test".to_owned(), true, settings);
        status.tools = definitions.iter().map(McpToolSummary::from).collect();
        Self {
            name,
            config: None,
            source: TransportSource::Prebuilt(Arc::new(AsyncMutex::new(None))),
            settings,
            state: RwLock::new(None),
            connect_lock: AsyncMutex::new(()),
            status: StdMutex::new(status),
            active_generation: StdMutex::new(None),
            tools: StdMutex::new(definitions),
            heartbeat_task: StdMutex::new(None),
            learned_lifecycle: StdMutex::new(None),
            ever_connected: AtomicBool::new(false),
            next_generation: AtomicU64::new(0),
        }
    }

    fn initial_status(
        name: &str,
        transport: String,
        enabled: bool,
        settings: McpServerSettings,
    ) -> McpServerStatus {
        McpServerStatus {
            server: name.to_owned(),
            transport,
            enabled,
            state: McpConnectionState::Disconnected,
            lifecycle: None,
            protocol_version: None,
            capabilities: None,
            server_info: None,
            instructions: None,
            tools: Vec::new(),
            heartbeat_interval_ms: duration_ms(settings.heartbeat_interval),
            idle_timeout_ms: duration_ms(settings.idle_timeout),
            connected_at_ms: None,
            last_used_ms: None,
            last_heartbeat_ms: None,
            heartbeats: 0,
            reconnects: 0,
            last_error: None,
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn transport_name(&self) -> String {
        self.status
            .lock()
            .expect("MCP status poisoned")
            .transport
            .clone()
    }

    pub(crate) fn matches_config(&self, config: &McpServerConfig) -> bool {
        self.config.as_ref() == Some(config)
    }

    pub(crate) fn status(&self) -> McpServerStatus {
        self.status.lock().expect("MCP status poisoned").clone()
    }

    pub(crate) fn tools_snapshot(&self) -> Vec<ToolDefinition> {
        self.tools.lock().expect("MCP tools poisoned").clone()
    }

    pub(crate) async fn discover(self: &Arc<Self>) -> Result<McpDiscovery, McpError> {
        let active = self.ensure_connected().await?;
        self.record_touch();
        let tools = self.tools_snapshot();
        let status = self.status();
        Ok(McpDiscovery {
            server: self.name.clone(),
            transport: status.transport,
            lifecycle: active.lifecycle,
            protocol_version: active.protocol_version.clone(),
            supported_versions: active.supported_versions.clone(),
            server_info: active.server_info.clone(),
            capabilities: serde_json::to_value(&active.capabilities).unwrap_or_else(|_| json!({})),
            instructions: active.instructions.clone(),
            tools: tools
                .iter()
                .map(|tool| serde_json::to_value(tool).unwrap_or(Value::Null))
                .collect(),
        })
    }

    pub(crate) async fn call_tool(
        self: &Arc<Self>,
        tool: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpError> {
        let active = self.ensure_connected().await?;
        active.touch();
        self.record_touch();
        let _in_flight = InFlightGuard::new(Arc::clone(&active));
        let client_guard = active.client.read().await;
        let client = client_guard
            .as_ref()
            .ok_or_else(|| McpError::Closed(self.name.clone()))?;
        let timeout = self.settings.call_timeout;
        match tokio::time::timeout(timeout, client.call_tool(tool, arguments)).await {
            Ok(result) => result.map_err(|error| McpError::CallTool {
                server: self.name.clone(),
                tool: tool.to_owned(),
                message: error.to_string(),
            }),
            Err(_) => Err(McpError::Timeout {
                server: self.name.clone(),
                tool: tool.to_owned(),
                timeout_ms: duration_ms(timeout),
            }),
        }
    }

    pub(crate) async fn disconnect(&self) {
        let _guard = self.connect_lock.lock().await;
        self.disconnect_generation(None, None, true).await;
    }

    pub(crate) async fn shutdown(&self) -> Result<(), McpError> {
        self.disconnect().await;
        Ok(())
    }

    async fn ensure_connected(self: &Arc<Self>) -> Result<Arc<ActiveConnection>, McpError> {
        if let Some(active) = self.current_active().await {
            if self.client_alive(&active).await {
                active.touch();
                self.record_touch();
                return Ok(active);
            }
            self.disconnect_generation(
                Some(active.generation),
                Some("MCP transport closed".to_owned()),
                false,
            )
            .await;
        }

        let _connect_guard = self.connect_lock.lock().await;
        if let Some(active) = self.current_active().await {
            if self.client_alive(&active).await {
                active.touch();
                self.record_touch();
                return Ok(active);
            }
            self.disconnect_generation(
                Some(active.generation),
                Some("MCP transport closed".to_owned()),
                false,
            )
            .await;
        }
        if self.config.as_ref().is_some_and(|config| !config.enabled()) {
            return Err(McpError::Disabled {
                server: self.name.clone(),
            });
        }

        self.set_connecting();
        match self.establish_session().await {
            Ok(established) => {
                let EstablishedSession {
                    client,
                    lifecycle,
                    protocol_version,
                    supported_versions,
                    capabilities,
                    server_info,
                    instructions,
                    tools,
                } = established;
                let generation = self.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
                let (shutdown_tx, _) = watch::channel(false);
                *self
                    .learned_lifecycle
                    .lock()
                    .expect("MCP learned lifecycle poisoned") = Some(lifecycle);
                let active = Arc::new(ActiveConnection {
                    client: RwLock::new(Some(client)),
                    lifecycle,
                    protocol_version,
                    supported_versions,
                    capabilities,
                    server_info,
                    instructions,
                    generation,
                    last_used: StdMutex::new(Instant::now()),
                    last_heartbeat: StdMutex::new(Instant::now()),
                    in_flight: AtomicUsize::new(0),
                    shutdown_tx,
                });
                *self.state.write().await = Some(Arc::clone(&active));
                self.mark_connected(&active, &tools);
                self.spawn_heartbeat(Arc::clone(&active));
                Ok(active)
            }
            Err(error) => {
                self.mark_connect_failed(&error);
                Err(error)
            }
        }
    }

    async fn current_active(&self) -> Option<Arc<ActiveConnection>> {
        self.state.read().await.clone()
    }

    async fn client_alive(&self, active: &ActiveConnection) -> bool {
        active
            .client
            .read()
            .await
            .as_ref()
            .is_some_and(McpClient::is_connected)
    }

    async fn establish_session(&self) -> Result<EstablishedSession, McpError> {
        if self.settings.protocol == McpProtocolMode::Auto
            && matches!(self.source, TransportSource::Prebuilt(_))
        {
            return self.establish_prebuilt().await;
        }
        match self.source.clone() {
            TransportSource::Config(config) => {
                let server = self.name.clone();
                let factory = config.clone();
                self.establish_reconnectable(move |support| {
                    let server = server.clone();
                    let config = factory.clone();
                    Box::pin(
                        async move { connect_configured_client(&server, &config, support).await },
                    )
                })
                .await
            }
            #[cfg(test)]
            TransportSource::Factory(factory) => {
                self.establish_reconnectable(move |support| factory(support))
                    .await
            }
            TransportSource::Prebuilt(_) => self.establish_prebuilt().await,
        }
    }

    async fn establish_prebuilt(&self) -> Result<EstablishedSession, McpError> {
        let TransportSource::Prebuilt(source) = &self.source else {
            unreachable!("establish_prebuilt only called for prebuilt source");
        };
        let client = source
            .lock()
            .await
            .take()
            .ok_or_else(|| McpError::Closed(self.name.clone()))?;
        match self.settings.protocol {
            McpProtocolMode::Stable => {
                let result = self.initialize_and_finish(client).await;
                result
            }
            McpProtocolMode::Latest => {
                let result = self.discover_and_finish(client).await;
                result
            }
            McpProtocolMode::Auto => {
                let client = client;
                match discover_with_client(&self.name, &client, self.settings.connect_timeout).await
                {
                    Ok(session) => self.finish_session(client, session).await,
                    Err(discover_error) => {
                        match initialize_with_client(
                            &self.name,
                            &client,
                            self.settings.connect_timeout,
                        )
                        .await
                        {
                            Ok(session) => self.finish_session(client, session).await,
                            Err(initialize_error) => {
                                let _ = client.shutdown().await;
                                Err(McpError::Initialize {
                                    server: self.name.clone(),
                                    message: format!(
                                        "server/discover 失败：{discover_error}；initialize 回退失败：{initialize_error}"
                                    ),
                                })
                            }
                        }
                    }
                }
            }
        }
    }

    async fn initialize_and_finish(
        &self,
        client: McpClient,
    ) -> Result<EstablishedSession, McpError> {
        match initialize_with_client(&self.name, &client, self.settings.connect_timeout).await {
            Ok(session) => self.finish_session(client, session).await,
            Err(error) => {
                let _ = client.shutdown().await;
                Err(error)
            }
        }
    }

    async fn discover_and_finish(&self, client: McpClient) -> Result<EstablishedSession, McpError> {
        match discover_with_client(&self.name, &client, self.settings.connect_timeout).await {
            Ok(session) => self.finish_session(client, session).await,
            Err(error) => {
                let _ = client.shutdown().await;
                Err(error)
            }
        }
    }

    async fn establish_reconnectable<F>(
        &self,
        make_client: F,
    ) -> Result<EstablishedSession, McpError>
    where
        F: Fn(ProtocolSupport) -> BoxFuture<'static, Result<McpClient, McpError>>,
    {
        match self.settings.protocol {
            McpProtocolMode::Stable => {
                let client = make_client(ProtocolSupport::stable()).await?;
                self.initialize_and_finish(client).await
            }
            McpProtocolMode::Latest => {
                let client = make_client(ProtocolSupport::default()).await?;
                self.discover_and_finish(client).await
            }
            McpProtocolMode::Auto => {
                let learned = *self
                    .learned_lifecycle
                    .lock()
                    .expect("MCP learned lifecycle poisoned");
                if let Some(learned) = learned {
                    return match learned {
                        McpLifecycle::Discover => {
                            let client = make_client(ProtocolSupport::default()).await?;
                            self.discover_and_finish(client).await
                        }
                        McpLifecycle::Initialize => {
                            let client = make_client(ProtocolSupport::stable()).await?;
                            self.initialize_and_finish(client).await
                        }
                    };
                }
                let client = make_client(ProtocolSupport::default()).await?;
                match discover_with_client(&self.name, &client, self.settings.connect_timeout).await
                {
                    Ok(session) => self.finish_session(client, session).await,
                    Err(discover_error) => {
                        let _ = client.shutdown().await;
                        tracing::debug!(
                            server = %self.name,
                            error = %discover_error,
                            "server/discover 不可用，使用新连接回退到 initialize"
                        );
                        let client = make_client(ProtocolSupport::stable()).await?;
                        match initialize_with_client(
                            &self.name,
                            &client,
                            self.settings.connect_timeout,
                        )
                        .await
                        {
                            Ok(session) => self.finish_session(client, session).await,
                            Err(initialize_error) => {
                                let _ = client.shutdown().await;
                                Err(McpError::Initialize {
                                    server: self.name.clone(),
                                    message: format!(
                                        "server/discover 失败：{discover_error}；initialize 回退失败：{initialize_error}"
                                    ),
                                })
                            }
                        }
                    }
                }
            }
        }
    }

    async fn finish_session(
        &self,
        client: McpClient,
        session: DiscoveredSession,
    ) -> Result<EstablishedSession, McpError> {
        let timeout = self.settings.connect_timeout;
        let list_result = tokio::time::timeout(timeout, client.list_all_tools()).await;
        let tools = match list_result {
            Ok(Ok(tools)) => tools,
            Ok(Err(error)) if session.capabilities.tools.is_none() => {
                tracing::debug!(
                    server = %self.name,
                    error = %error,
                    "MCP 服务器未声明 tools capability，忽略 tools/list 错误"
                );
                Vec::new()
            }
            Ok(Err(error)) => {
                let _ = client.shutdown().await;
                return Err(McpError::ListTools {
                    server: self.name.clone(),
                    message: error.to_string(),
                });
            }
            Err(_) if session.capabilities.tools.is_none() => Vec::new(),
            Err(_) => {
                let _ = client.shutdown().await;
                return Err(McpError::ListTools {
                    server: self.name.clone(),
                    message: format!("工具发现超过 {} ms", duration_ms(timeout)),
                });
            }
        };
        Ok(EstablishedSession {
            client,
            lifecycle: session.lifecycle,
            protocol_version: session.protocol_version,
            supported_versions: session.supported_versions,
            capabilities: session.capabilities,
            server_info: session.server_info,
            instructions: session.instructions,
            tools,
        })
    }

    fn spawn_heartbeat(self: &Arc<Self>, active: Arc<ActiveConnection>) {
        let heartbeat = self.settings.heartbeat_interval;
        let idle = self.settings.idle_timeout;
        if heartbeat.is_zero() && idle.is_zero() {
            return;
        }
        let mut tick = if heartbeat.is_zero() {
            idle / 2
        } else {
            heartbeat
        };
        if !idle.is_zero() {
            tick = tick.min(idle / 2);
        }
        if tick.is_zero() {
            tick = Duration::from_millis(1);
        }
        if let Some(old) = self
            .heartbeat_task
            .lock()
            .expect("MCP heartbeat task poisoned")
            .take()
        {
            old.abort();
        }
        let weak = Arc::downgrade(self);
        let generation = active.generation;
        let timeout = self.settings.connect_timeout;
        let name = self.name.clone();
        let mut shutdown_rx = active.shutdown_tx.subscribe();
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(tick) => {}
                }
                if *shutdown_rx.borrow() {
                    break;
                }
                let Some(server) = weak.upgrade() else {
                    break;
                };
                let Some(active_now) = server.active_for_generation(generation).await else {
                    break;
                };
                if !idle.is_zero()
                    && active_now.in_flight.load(Ordering::Acquire) == 0
                    && active_now.last_used().elapsed() >= idle
                {
                    tracing::debug!(server = %name, "MCP 连接空闲超时，释放连接");
                    server
                        .disconnect_generation(
                            Some(generation),
                            Some("idle timeout".to_owned()),
                            false,
                        )
                        .await;
                    break;
                }
                if !heartbeat.is_zero() && active_now.last_heartbeat().elapsed() >= heartbeat {
                    match heartbeat_active(&name, &active_now, timeout).await {
                        Ok(refreshed_tools) => {
                            active_now.mark_heartbeat();
                            server.record_heartbeat(refreshed_tools);
                        }
                        Err(error) => {
                            tracing::warn!(server = %name, error = %error, "MCP 心跳失败，断开连接");
                            server
                                .disconnect_generation(
                                    Some(generation),
                                    Some(error.to_string()),
                                    false,
                                )
                                .await;
                            break;
                        }
                    }
                }
            }
        });
        *self
            .heartbeat_task
            .lock()
            .expect("MCP heartbeat task poisoned") = Some(handle);
    }

    async fn active_for_generation(&self, generation: u64) -> Option<Arc<ActiveConnection>> {
        self.state
            .read()
            .await
            .as_ref()
            .filter(|active| active.generation == generation)
            .cloned()
    }

    async fn disconnect_generation(
        &self,
        generation: Option<u64>,
        reason: Option<String>,
        abort_heartbeat: bool,
    ) {
        let removed = {
            let mut state = self.state.write().await;
            match state.as_ref() {
                Some(active) if generation.is_none_or(|value| active.generation == value) => {
                    state.take()
                }
                _ => None,
            }
        };
        let Some(active) = removed else {
            return;
        };
        let _ = active.shutdown_tx.send(true);
        if abort_heartbeat
            && let Some(handle) = self
                .heartbeat_task
                .lock()
                .expect("MCP heartbeat task poisoned")
                .take()
        {
            handle.abort();
        }
        let client = active.client.write().await.take();
        if let Some(client) = client
            && let Err(error) = client.shutdown().await
        {
            tracing::debug!(server = %self.name, error = %error, "关闭 MCP client 时出错");
        }
        self.mark_disconnected(active.generation, reason);
    }

    fn set_connecting(&self) {
        let mut status = self.status.lock().expect("MCP status poisoned");
        status.state = McpConnectionState::Connecting;
        status.connected_at_ms = None;
    }

    fn mark_connected(&self, active: &ActiveConnection, tools: &[ToolDefinition]) {
        let now = now_ms();
        {
            let mut stored = self.tools.lock().expect("MCP tools poisoned");
            *stored = tools.to_vec();
        }
        let mut status = self.status.lock().expect("MCP status poisoned");
        let first_connect = !self.ever_connected.swap(true, Ordering::AcqRel);
        if !first_connect {
            status.reconnects += 1;
        }
        status.state = McpConnectionState::Connected;
        status.lifecycle = Some(active.lifecycle);
        status.protocol_version = Some(active.protocol_version.clone());
        status.capabilities = serde_json::to_value(&active.capabilities).ok();
        status.server_info = active.server_info.clone();
        status.instructions = active.instructions.clone();
        status.tools = tools.iter().map(McpToolSummary::from).collect();
        status.connected_at_ms = Some(now);
        status.last_used_ms = Some(now);
        status.last_heartbeat_ms = Some(now);
        status.last_error = None;
        *self
            .active_generation
            .lock()
            .expect("MCP active generation poisoned") = Some(active.generation);
    }

    fn record_touch(&self) {
        self.status
            .lock()
            .expect("MCP status poisoned")
            .last_used_ms = Some(now_ms());
    }

    fn record_heartbeat(&self, refreshed_tools: Option<Vec<ToolDefinition>>) {
        let now = now_ms();
        let mut status = self.status.lock().expect("MCP status poisoned");
        status.last_heartbeat_ms = Some(now);
        status.heartbeats += 1;
        if let Some(tools) = refreshed_tools {
            status.tools = tools.iter().map(McpToolSummary::from).collect();
            drop(status);
            *self.tools.lock().expect("MCP tools poisoned") = tools;
        }
    }

    fn mark_connect_failed(&self, error: &McpError) {
        let mut status = self.status.lock().expect("MCP status poisoned");
        status.state = McpConnectionState::Failed;
        status.connected_at_ms = None;
        status.last_error = Some(error.to_string());
    }

    fn mark_disconnected(&self, generation: u64, reason: Option<String>) {
        let matches_generation = *self
            .active_generation
            .lock()
            .expect("MCP active generation poisoned")
            == Some(generation);
        if !matches_generation {
            return;
        }
        let mut status = self.status.lock().expect("MCP status poisoned");
        status.state = McpConnectionState::Disconnected;
        status.connected_at_ms = None;
        if let Some(reason) = reason {
            status.last_error = Some(reason);
        }
    }
}

struct DiscoveredSession {
    lifecycle: McpLifecycle,
    protocol_version: String,
    supported_versions: Vec<String>,
    capabilities: ServerCapabilities,
    server_info: Option<Value>,
    instructions: Option<String>,
}

async fn discover_with_client(
    server: &str,
    client: &McpClient,
    timeout: Duration,
) -> Result<DiscoveredSession, McpError> {
    let result = tokio::time::timeout(timeout, client.discover(CLIENT_NAME, CLIENT_VERSION))
        .await
        .map_err(|_| McpError::Discover {
            server: server.to_owned(),
            message: format!("server/discover 超过 {} ms", duration_ms(timeout)),
        })?
        .map_err(|error| McpError::Discover {
            server: server.to_owned(),
            message: error.to_string(),
        })?;
    let protocol_version = client
        .selected_protocol_version()
        .await
        .unwrap_or_else(|| "2026-07-28".to_owned());
    let server_info = result
        .meta
        .as_ref()
        .and_then(|meta| meta.server_info.as_ref())
        .and_then(|info| serde_json::to_value(info).ok());
    Ok(DiscoveredSession {
        lifecycle: McpLifecycle::Discover,
        protocol_version,
        supported_versions: result.supported_versions,
        capabilities: result.capabilities,
        server_info,
        instructions: result.instructions,
    })
}

async fn initialize_with_client(
    server: &str,
    client: &McpClient,
    timeout: Duration,
) -> Result<DiscoveredSession, McpError> {
    let result = tokio::time::timeout(timeout, client.initialize(CLIENT_NAME, CLIENT_VERSION))
        .await
        .map_err(|_| McpError::Initialize {
            server: server.to_owned(),
            message: format!("握手超过 {} ms", duration_ms(timeout)),
        })?
        .map_err(|error| McpError::Initialize {
            server: server.to_owned(),
            message: error.to_string(),
        })?;
    Ok(DiscoveredSession {
        lifecycle: McpLifecycle::Initialize,
        protocol_version: result.protocol_version.clone(),
        supported_versions: vec![result.protocol_version],
        capabilities: result.capabilities,
        server_info: serde_json::to_value(&result.server_info).ok(),
        instructions: result.instructions,
    })
}

async fn heartbeat_active(
    server: &str,
    active: &ActiveConnection,
    timeout: Duration,
) -> Result<Option<Vec<ToolDefinition>>, McpError> {
    let guard = active.client.read().await;
    let client = guard
        .as_ref()
        .ok_or_else(|| McpError::Closed(server.to_owned()))?;
    let outcome = tokio::time::timeout(timeout, async {
        match active.lifecycle {
            McpLifecycle::Initialize => client
                .ping()
                .await
                .map(|()| None)
                .map_err(|error| error.to_string()),
            McpLifecycle::Discover => {
                if active.capabilities.tools.is_some() {
                    client
                        .list_all_tools()
                        .await
                        .map(Some)
                        .map_err(|error| error.to_string())
                } else if active.capabilities.resources.is_some() {
                    client
                        .list_all_resources()
                        .await
                        .map(|_| None)
                        .map_err(|error| error.to_string())
                } else if active.capabilities.prompts.is_some() {
                    client
                        .list_all_prompts()
                        .await
                        .map(|_| None)
                        .map_err(|error| error.to_string())
                } else if client.is_connected() {
                    Ok(None)
                } else {
                    Err("transport is disconnected".to_owned())
                }
            }
        }
    })
    .await;
    match outcome {
        Ok(Ok(tools)) => Ok(tools),
        Ok(Err(message)) => Err(McpError::Heartbeat {
            server: server.to_owned(),
            message,
        }),
        Err(_) => Err(McpError::Heartbeat {
            server: server.to_owned(),
            message: format!("心跳超过 {} ms", duration_ms(timeout)),
        }),
    }
}

async fn connect_configured_client(
    server: &str,
    config: &McpServerConfig,
    support: ProtocolSupport,
) -> Result<McpClient, McpError> {
    match config {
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
            McpClient::builder()
                .protocol_support(support)
                .connect_simple(trace_transport(transport))
                .await
                .map_err(|error| McpError::Connect {
                    server: server.to_owned(),
                    message: error.to_string(),
                })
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
            McpClient::builder()
                .protocol_support(support)
                .connect_simple(trace_transport(transport))
                .await
                .map_err(|error| McpError::Connect {
                    server: server.to_owned(),
                    message: error.to_string(),
                })
        }
    }
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

/// 供插件侧按名字索引服务器。
pub(crate) type ServerMap = BTreeMap<String, Arc<McpServer>>;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_trait::async_trait;
    use futures_util::StreamExt as _;
    use schemars::JsonSchema;
    use serde::Deserialize;
    use serde_json::json;
    use tokio::sync::mpsc;
    use tower_agent_plugin_sdk::storage::{
        ConfigScope, ConfigStore, Namespace, Storage, StorageEntry, StorageFuture,
    };
    use tower_agent_provider::{Arguments, ToolCall};
    use tower_agent_runtime::{AgentTool, AgentToolResult, ToolCallRequest, ToolRegistration};
    use tower_mcp::client::ClientTransport;

    use super::*;
    use crate::{
        CONFIG_KEY, MCP_CALL_TOOL, MCP_DISCONNECT_TOOL, MCP_DISCOVER_TOOL, MCP_STATUS_TOOL,
        META_TOOL_NAMES, McpConfig, McpPlugin, McpProtocolMode, McpServerConfig,
    };

    #[derive(Default)]
    struct FakeState {
        methods: StdMutex<Vec<String>>,
        fail_heartbeat: AtomicBool,
        supports_2026: bool,
        tool_calls: AtomicUsize,
    }

    impl FakeState {
        fn new(supports_2026: bool) -> Self {
            Self {
                supports_2026,
                ..Self::default()
            }
        }

        fn methods(&self) -> Vec<String> {
            self.methods.lock().expect("fake methods poisoned").clone()
        }

        fn count(&self, method: &str) -> usize {
            self.methods().iter().filter(|name| *name == method).count()
        }
    }

    struct FakeTransport {
        state: Arc<FakeState>,
        tx: mpsc::UnboundedSender<String>,
        rx: mpsc::UnboundedReceiver<String>,
        connected: bool,
    }

    impl FakeTransport {
        fn new(state: Arc<FakeState>) -> Self {
            let (tx, rx) = mpsc::unbounded_channel();
            Self {
                state,
                tx,
                rx,
                connected: true,
            }
        }

        fn respond(&self, id: &Value, result: Value) {
            let _ = self.tx.send(
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                })
                .to_string(),
            );
        }

        fn error(&self, id: &Value, code: i64, message: &str) {
            let _ = self.tx.send(
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": code, "message": message},
                })
                .to_string(),
            );
        }
    }

    #[async_trait]
    impl ClientTransport for FakeTransport {
        async fn send(&mut self, message: &str) -> tower_mcp::Result<()> {
            let value: Value = serde_json::from_str(message)
                .map_err(|error| tower_mcp::Error::Transport(error.to_string()))?;
            let method = value
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if !method.is_empty() {
                self.state
                    .methods
                    .lock()
                    .expect("fake methods poisoned")
                    .push(method.clone());
            }
            let Some(id) = value.get("id").cloned() else {
                return Ok(());
            };
            let supports_2026 = self.state.supports_2026;
            let tools = json!([{
                "name": "echo",
                "description": "Echo text",
                "inputSchema": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"]
                }
            }]);
            match method.as_str() {
                "server/discover" => {
                    if supports_2026 {
                        self.respond(
                            &id,
                            json!({
                                "resultType": "complete",
                                "supportedVersions": ["2026-07-28"],
                                "capabilities": {"tools": {"listChanged": false}},
                                "instructions": "fake discovery",
                                "ttlMs": 0,
                                "cacheScope": "private",
                                "_meta": {
                                    "io.modelcontextprotocol/serverInfo": {
                                        "name": "fake",
                                        "version": "1.0.0"
                                    }
                                }
                            }),
                        );
                    } else {
                        self.error(&id, -32601, "Method not found: server/discover");
                    }
                }
                "initialize" => {
                    self.respond(
                        &id,
                        json!({
                            "protocolVersion": "2025-11-25",
                            "capabilities": {"tools": {"listChanged": false}},
                            "serverInfo": {"name": "fake", "version": "1.0.0"},
                            "instructions": "fake legacy"
                        }),
                    );
                }
                "tools/list" => {
                    if self.state.fail_heartbeat.load(Ordering::Acquire) {
                        self.error(&id, -32603, "heartbeat failed");
                    } else if supports_2026 {
                        self.respond(
                            &id,
                            json!({
                                "resultType": "complete",
                                "tools": tools,
                                "ttlMs": 0,
                                "cacheScope": "private"
                            }),
                        );
                    } else {
                        self.respond(&id, json!({ "tools": tools }));
                    }
                }
                "tools/call" => {
                    self.state.tool_calls.fetch_add(1, Ordering::AcqRel);
                    let text = value
                        .pointer("/params/arguments/text")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let content = json!([{"type": "text", "text": text}]);
                    if supports_2026 {
                        self.respond(
                            &id,
                            json!({
                                "resultType": "complete",
                                "content": content,
                            }),
                        );
                    } else {
                        self.respond(&id, json!({ "content": content }));
                    }
                }
                "ping" => {
                    if self.state.fail_heartbeat.load(Ordering::Acquire) {
                        self.error(&id, -32603, "heartbeat failed");
                    } else {
                        self.respond(&id, json!({}));
                    }
                }
                other => self.error(&id, -32601, &format!("Method not found: {other}")),
            }
            Ok(())
        }

        async fn recv(&mut self) -> tower_mcp::Result<Option<String>> {
            let message = self.rx.recv().await;
            if message.is_none() {
                self.connected = false;
            }
            Ok(message)
        }

        fn is_connected(&self) -> bool {
            self.connected
        }

        async fn close(&mut self) -> tower_mcp::Result<()> {
            self.connected = false;
            self.rx.close();
            Ok(())
        }
    }

    fn fake_factory(state: Arc<FakeState>, factory_calls: Arc<AtomicUsize>) -> ClientFactory {
        Arc::new(move |support| {
            let state = Arc::clone(&state);
            let factory_calls = Arc::clone(&factory_calls);
            Box::pin(async move {
                factory_calls.fetch_add(1, Ordering::AcqRel);
                let transport = FakeTransport::new(state);
                McpClient::builder()
                    .protocol_support(support)
                    .connect_simple(transport)
                    .await
                    .map_err(|error| McpError::Connect {
                        server: "fake".to_owned(),
                        message: error.to_string(),
                    })
            })
        })
    }

    fn settings(
        protocol: McpProtocolMode,
        heartbeat_interval: Duration,
        idle_timeout: Duration,
    ) -> McpServerSettings {
        McpServerSettings {
            call_timeout: Duration::from_secs(2),
            connect_timeout: Duration::from_secs(2),
            heartbeat_interval,
            idle_timeout,
            protocol,
        }
    }

    fn text_of(result: &AgentToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|block| match block {
                tower_agent_provider::ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn call_tool(tools: &[AgentTool], name: &str, arguments: Value) -> AgentToolResult {
        let tool = tools
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("missing tool `{name}`"))
            .clone();
        let request = ToolCallRequest::new(ToolCall {
            id: format!("call:{name}"),
            name: name.to_owned(),
            arguments: Arguments::from(arguments.as_object().cloned().unwrap_or_default()),
            thought_signature: None,
            namespace: None,
        });
        let mut stream = tool.call(request).await.expect("tool call");
        stream.next().await.expect("tool result")
    }

    async fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        condition()
    }

    #[tokio::test]
    async fn lazy_plugin_discovers_without_connecting_until_used() {
        let config = McpConfig::from_value(json!({
            "mcpServers": {
                "demo": {
                    "command": "definitely-missing-tower-agent-mcp-binary",
                    "args": [],
                    "heartbeatIntervalMs": 0,
                    "idleTimeoutMs": 0
                }
            }
        }))
        .expect("config");
        let plugin = McpPlugin::from_config(&config).expect("plugin");
        assert_eq!(plugin.server_names(), ["demo"]);
        assert_eq!(plugin.tool_names(), META_TOOL_NAMES);
        assert!(plugin.failures().is_empty());
        assert_eq!(
            plugin.status("demo").expect("status").state,
            McpConnectionState::Disconnected
        );

        let mut context = tower_agent_plugin_sdk::PluginContext::new();
        tower_agent_plugin_sdk::StaticPlugin::install(&plugin, &mut context).expect("install");
        let tools = context.tools();

        let listed = call_tool(&tools, MCP_DISCOVER_TOOL, json!({})).await;
        assert!(!listed.is_error, "{}", text_of(&listed));
        let servers = listed
            .structured_content
            .as_ref()
            .and_then(|value| value.get("servers"))
            .and_then(Value::as_array)
            .expect("servers");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["server"], "demo");
        assert_eq!(servers[0]["state"], "disconnected");

        let status = call_tool(&tools, MCP_STATUS_TOOL, json!({"server": "demo"})).await;
        assert!(!status.is_error, "{}", text_of(&status));
        assert_eq!(
            status
                .structured_content
                .as_ref()
                .and_then(|value| value.pointer("/servers/0/state"))
                .and_then(Value::as_str),
            Some("disconnected")
        );

        // 只有真正访问服务器时才尝试启动连接；缺失二进制应只影响该 server。
        let discover = call_tool(&tools, MCP_DISCOVER_TOOL, json!({"server": "demo"})).await;
        assert!(discover.is_error, "expected lazy connect failure");
        assert!(
            text_of(&discover).contains("连接失败") || text_of(&discover).contains("No such file"),
            "{}",
            text_of(&discover)
        );
        let status = plugin.status("demo").expect("status");
        assert_eq!(status.state, McpConnectionState::Failed);
        assert!(status.last_error.is_some());

        let call = call_tool(
            &tools,
            MCP_CALL_TOOL,
            json!({"server": "demo", "tool": "echo", "arguments": {"text": "hi"}}),
        )
        .await;
        assert!(call.is_error);
        assert!(plugin.shutdown().await.is_empty());
    }

    #[tokio::test]
    async fn latest_discover_heartbeat_idle_release_and_reconnect() {
        let state = Arc::new(FakeState::new(true));
        let factory_calls = Arc::new(AtomicUsize::new(0));
        let server = Arc::new(McpServer::new_test_factory(
            "demo",
            settings(
                McpProtocolMode::Auto,
                Duration::from_millis(20),
                Duration::from_millis(160),
            ),
            fake_factory(Arc::clone(&state), Arc::clone(&factory_calls)),
        ));
        assert_eq!(factory_calls.load(Ordering::Acquire), 0);
        assert_eq!(server.status().state, McpConnectionState::Disconnected);

        let discovery = server.discover().await.expect("discover");
        assert_eq!(factory_calls.load(Ordering::Acquire), 1);
        assert_eq!(discovery.lifecycle, McpLifecycle::Discover);
        assert_eq!(discovery.protocol_version, "2026-07-28");
        assert_eq!(discovery.tools.len(), 1);
        assert_eq!(discovery.tools[0]["name"], "echo");
        assert_eq!(state.count("server/discover"), 1);
        assert!(server.status().connected_at_ms.is_some());

        let heartbeat_seen = wait_until(Duration::from_millis(500), || {
            server.status().heartbeats >= 1
        })
        .await;
        assert!(heartbeat_seen, "expected at least one heartbeat");
        assert_eq!(server.status().state, McpConnectionState::Connected);
        assert!(state.count("tools/list") >= 2);

        let released = wait_until(Duration::from_millis(800), || {
            server.status().state == McpConnectionState::Disconnected
        })
        .await;
        assert!(released, "expected idle release");
        assert_eq!(server.status().last_error.as_deref(), Some("idle timeout"));
        assert_eq!(
            factory_calls.load(Ordering::Acquire),
            1,
            "idle release must not reconnect"
        );

        let result = server
            .call_tool("echo", json!({"text": "after idle"}))
            .await
            .expect("reconnect call");
        assert_eq!(factory_calls.load(Ordering::Acquire), 2);
        assert_eq!(result.first_text(), Some("after idle"));
        let status = server.status();
        assert_eq!(status.state, McpConnectionState::Connected);
        assert_eq!(status.reconnects, 1);

        server.disconnect().await;
        assert_eq!(server.status().state, McpConnectionState::Disconnected);
        assert_eq!(factory_calls.load(Ordering::Acquire), 2);
        server.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn auto_falls_back_to_initialize_and_heartbeat_failure_disconnects() {
        let state = Arc::new(FakeState::new(false));
        let factory_calls = Arc::new(AtomicUsize::new(0));
        let server = Arc::new(McpServer::new_test_factory(
            "legacy",
            settings(
                McpProtocolMode::Auto,
                Duration::from_millis(20),
                Duration::ZERO,
            ),
            fake_factory(Arc::clone(&state), Arc::clone(&factory_calls)),
        ));

        let discovery = server.discover().await.expect("fallback discover");
        assert_eq!(discovery.lifecycle, McpLifecycle::Initialize);
        assert_eq!(discovery.protocol_version, "2025-11-25");
        assert_eq!(discovery.instructions.as_deref(), Some("fake legacy"));
        assert_eq!(factory_calls.load(Ordering::Acquire), 2);
        assert_eq!(state.count("server/discover"), 1);
        assert_eq!(state.count("initialize"), 1);
        assert_eq!(state.count("ping"), 0);

        let pinged = wait_until(Duration::from_millis(500), || {
            state.count("ping") >= 1 && server.status().heartbeats >= 1
        })
        .await;
        assert!(pinged, "legacy heartbeat should use ping");
        assert_eq!(server.status().state, McpConnectionState::Connected);

        state.fail_heartbeat.store(true, Ordering::Release);
        let failed = wait_until(Duration::from_millis(800), || {
            server.status().state == McpConnectionState::Disconnected
        })
        .await;
        assert!(failed, "heartbeat failure should disconnect");
        assert!(
            server
                .status()
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("心跳失败")),
            "{:?}",
            server.status().last_error
        );
        assert_eq!(factory_calls.load(Ordering::Acquire), 2);

        state.fail_heartbeat.store(false, Ordering::Release);
        let result = server
            .call_tool("echo", json!({"text": "back"}))
            .await
            .expect("reconnect after heartbeat failure");
        assert_eq!(result.first_text(), Some("back"));
        assert_eq!(factory_calls.load(Ordering::Acquire), 3);
        assert_eq!(server.status().reconnects, 1);

        server.shutdown().await.expect("shutdown");
    }

    #[derive(Default)]
    struct MemoryStore {
        entries: StdMutex<BTreeMap<(Namespace, String), Value>>,
    }

    impl Storage for MemoryStore {
        fn get(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, Option<StorageEntry>> {
            let namespace = namespace.clone();
            let key = key.to_owned();
            Box::pin(async move {
                Ok(self
                    .entries
                    .lock()
                    .expect("memory store poisoned")
                    .get(&(namespace, key.clone()))
                    .cloned()
                    .map(|value| StorageEntry { key, value }))
            })
        }

        fn put(&self, namespace: &Namespace, key: &str, value: Value) -> StorageFuture<'_, ()> {
            let namespace = namespace.clone();
            let key = key.to_owned();
            Box::pin(async move {
                self.entries
                    .lock()
                    .expect("memory store poisoned")
                    .insert((namespace, key), value);
                Ok(())
            })
        }

        fn delete(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, ()> {
            let namespace = namespace.clone();
            let key = key.to_owned();
            Box::pin(async move {
                self.entries
                    .lock()
                    .expect("memory store poisoned")
                    .remove(&(namespace, key));
                Ok(())
            })
        }

        fn list(
            &self,
            namespace: &Namespace,
            prefix: Option<&str>,
        ) -> StorageFuture<'_, Vec<StorageEntry>> {
            let namespace = namespace.clone();
            let prefix = prefix.map(str::to_owned);
            Box::pin(async move {
                let mut entries: Vec<StorageEntry> = self
                    .entries
                    .lock()
                    .expect("memory store poisoned")
                    .iter()
                    .filter(|((candidate, key), _)| {
                        candidate == &namespace
                            && prefix
                                .as_deref()
                                .is_none_or(|prefix| key.starts_with(prefix))
                    })
                    .map(|((_, key), value)| StorageEntry {
                        key: key.clone(),
                        value: value.clone(),
                    })
                    .collect();
                entries.sort_by(|left, right| left.key.cmp(&right.key));
                Ok(entries)
            })
        }

        fn list_namespaces(&self) -> StorageFuture<'_, Vec<Namespace>> {
            Box::pin(async move {
                let mut namespaces: Vec<Namespace> = self
                    .entries
                    .lock()
                    .expect("memory store poisoned")
                    .keys()
                    .map(|(namespace, _)| namespace.clone())
                    .collect();
                namespaces.sort();
                namespaces.dedup();
                Ok(namespaces)
            })
        }

        fn flush(&self) -> StorageFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn storage_refresh_discovers_added_and_removed_servers_without_connecting() {
        let memory = Arc::new(MemoryStore::default());
        memory
            .set_config(
                &ConfigScope::User,
                CONFIG_KEY,
                json!({
                    "alpha": {
                        "command": "missing-alpha",
                        "heartbeatIntervalMs": 0,
                        "idleTimeoutMs": 0
                    },
                    "disabled": {
                        "command": "missing-disabled",
                        "enabled": false
                    }
                }),
            )
            .await
            .expect("set config");
        let store: Arc<dyn ConfigStore> = memory.clone();
        let plugin = McpPlugin::from_store_best_effort(store, "/work/demo")
            .await
            .expect("load")
            .expect("plugin");
        assert_eq!(plugin.server_names(), ["alpha", "disabled"]);
        assert!(!plugin.status("disabled").expect("status").enabled);
        assert_eq!(
            plugin.status("alpha").expect("status").state,
            McpConnectionState::Disconnected
        );

        memory
            .set_config(
                &ConfigScope::User,
                CONFIG_KEY,
                json!({
                    "beta": {
                        "command": "missing-beta",
                        "heartbeatIntervalMs": 0,
                        "idleTimeoutMs": 0
                    }
                }),
            )
            .await
            .expect("update config");

        let mut context = tower_agent_plugin_sdk::PluginContext::new();
        tower_agent_plugin_sdk::StaticPlugin::install(&plugin, &mut context).expect("install");
        let result = call_tool(context.tools(), MCP_DISCOVER_TOOL, json!({})).await;
        assert!(!result.is_error, "{}", text_of(&result));
        let servers = result
            .structured_content
            .as_ref()
            .and_then(|value| value.get("servers"))
            .and_then(Value::as_array)
            .expect("servers");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["server"], "beta");
        assert_eq!(plugin.server_names(), ["beta"]);
        assert!(plugin.shutdown().await.is_empty());
    }

    #[allow(dead_code)]
    fn _assert_config_types() {
        let _: Option<McpServerConfig> = None;
        let _ =
            ToolRegistration::new::<EmptyParams, _, _>("noop", "noop", |_params, _request| async {
                Ok(AgentToolResult::text("noop"))
            });
    }

    #[derive(Debug, Deserialize, JsonSchema)]
    struct EmptyParams {}

    #[test]
    fn server_status_is_serializable() {
        let server = McpServer::new_config(
            "demo",
            McpServerConfig::Stdio(crate::McpStdioConfig {
                command: "demo".to_owned(),
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
                enabled: true,
                call_timeout_ms: None,
                connect_timeout_ms: None,
                heartbeat_interval_ms: Some(0),
                idle_timeout_ms: Some(0),
                protocol: McpProtocolMode::Latest,
            }),
        );
        let status = server.status();
        assert_eq!(status.server, "demo");
        assert_eq!(status.heartbeat_interval_ms, 0);
        assert_eq!(status.idle_timeout_ms, 0);
        assert!(serde_json::to_value(&status).is_ok());
    }

    #[allow(dead_code)]
    fn _meta_tools_are_named() {
        assert_eq!(META_TOOL_NAMES.len(), 4);
        assert!(META_TOOL_NAMES.contains(&MCP_DISCONNECT_TOOL));
    }
}
