//! MCP 客户端插件配置。

use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};
use tower_agent_plugin_sdk::storage::{ConfigStore, resolve_config};

use super::McpError;

/// MCP server 配置在 storage 中使用的 key。
pub const CONFIG_KEY: &str = "mcp.servers";

/// 默认单次 MCP 工具调用超时。
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// 默认连接、发现与工具清单请求超时。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// 默认已连接 MCP 服务器的心跳间隔。
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
/// 默认空闲释放连接超时（超过该时间没有工具调用则断开，释放子进程 / HTTP 连接）。
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// MCP 协议生命周期选择。
///
/// `auto` 会先用 2026-07-28 的 `server/discover` 探测；失败时新建连接并回退到
/// 兼容的 `initialize` 握手。`latest` 只使用 2026-07-28，`stable` 只使用
/// `initialize`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpProtocolMode {
    /// 优先 `server/discover`，失败后回退 `initialize`。
    #[default]
    Auto,
    /// 只使用 2026-07-28 的无状态 `server/discover` 生命周期。
    #[serde(alias = "2026-07-28", alias = "stateless")]
    Latest,
    /// 只使用 `initialize` 兼容生命周期。
    #[serde(alias = "2025-11-25", alias = "legacy", alias = "initialize")]
    Stable,
}

impl McpProtocolMode {
    /// 稳定字符串表示。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Latest => "latest",
            Self::Stable => "stable",
        }
    }
}

impl std::fmt::Display for McpProtocolMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// MCP storage 配置中的服务器集合。
///
/// 兼容常见的 `mcpServers` 字段，同时接受更简短的 `servers` 别名。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConfig {
    /// 服务器名到连接配置的映射。
    #[serde(default, alias = "servers")]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

impl McpConfig {
    /// 从 JSON 文本解析配置。
    pub fn from_json(input: &str) -> Result<Self, McpError> {
        serde_json::from_str(input)
            .map_err(|error| McpError::Configuration(format!("MCP JSON 无效：{error}")))
    }

    /// 从 storage 的 JSON 配置值解析 MCP server 集合。
    ///
    /// 值既可以是标准 `{ "mcpServers": ... }` 对象，也可以直接是
    /// `{ "<server>": { ... } }` 映射。
    pub fn from_value(value: serde_json::Value) -> Result<Self, McpError> {
        let serde_json::Value::Object(object) = value else {
            return Err(McpError::Configuration(
                "MCP storage 配置必须是 JSON 对象".to_owned(),
            ));
        };
        if object.contains_key("mcpServers") || object.contains_key("servers") {
            return serde_json::from_value(serde_json::Value::Object(object)).map_err(|error| {
                McpError::Configuration(format!("MCP storage 配置无效：{error}"))
            });
        }
        let servers = serde_json::from_value(serde_json::Value::Object(object))
            .map_err(|error| McpError::Configuration(format!("MCP server 映射无效：{error}")))?;
        Ok(Self {
            mcp_servers: servers,
        })
    }

    /// 从 SDK storage 的有效配置中读取 MCP server 集合。
    pub async fn load_from_store(
        store: &dyn ConfigStore,
        project: &str,
    ) -> Result<Option<Self>, McpError> {
        let value = resolve_config(store, Some(project), CONFIG_KEY)
            .await
            .map_err(|error| McpError::Configuration(error.to_string()))?;
        value.map(Self::from_value).transpose()
    }

    /// 用后加载配置覆盖同名服务器。
    pub fn merge(&mut self, other: Self) {
        self.mcp_servers.extend(other.mcp_servers);
    }

    /// 返回已启用的服务器，按服务器名稳定排序。
    pub fn enabled_servers(&self) -> impl Iterator<Item = (&str, &McpServerConfig)> {
        self.mcp_servers
            .iter()
            .filter(|(_, config)| config.enabled())
            .map(|(name, config)| (name.as_str(), config))
    }

    /// 校验所有已启用服务器。
    pub fn validate(&self) -> Result<(), McpError> {
        for (name, config) in self.enabled_servers() {
            if name.trim().is_empty() {
                return Err(McpError::Configuration("MCP 服务器名不能为空".to_owned()));
            }
            config.validate(name)?;
        }
        Ok(())
    }
}

/// 单个 MCP 服务器的连接配置。
///
/// 配置采用无标签枚举：存在 `command` 时走 stdio，存在 `url` 时走 Streamable HTTP。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpServerConfig {
    /// 启动子进程并使用 stdio 传输。
    Stdio(McpStdioConfig),
    /// 连接远端 Streamable HTTP 端点。
    Http(McpHttpConfig),
}

impl McpServerConfig {
    /// 是否启用该服务器。
    #[must_use]
    pub fn enabled(&self) -> bool {
        match self {
            Self::Stdio(config) => config.enabled,
            Self::Http(config) => config.enabled,
        }
    }

    /// 单次工具调用超时。
    #[must_use]
    pub fn call_timeout(&self) -> Duration {
        let milliseconds = match self {
            Self::Stdio(config) => config.call_timeout_ms,
            Self::Http(config) => config.call_timeout_ms,
        };
        milliseconds.map_or(DEFAULT_CALL_TIMEOUT, Duration::from_millis)
    }

    /// 连接、发现与工具清单超时。
    #[must_use]
    pub fn connect_timeout(&self) -> Duration {
        let milliseconds = match self {
            Self::Stdio(config) => config.connect_timeout_ms,
            Self::Http(config) => config.connect_timeout_ms,
        };
        milliseconds.map_or(DEFAULT_CONNECT_TIMEOUT, |ms| {
            Duration::from_millis(ms.max(1))
        })
    }

    /// 心跳间隔；`0` 表示关闭心跳。
    #[must_use]
    pub fn heartbeat_interval(&self) -> Duration {
        let milliseconds = match self {
            Self::Stdio(config) => config.heartbeat_interval_ms,
            Self::Http(config) => config.heartbeat_interval_ms,
        };
        milliseconds.map_or(DEFAULT_HEARTBEAT_INTERVAL, Duration::from_millis)
    }

    /// 空闲释放超时；`0` 表示不自动释放连接。
    #[must_use]
    pub fn idle_timeout(&self) -> Duration {
        let milliseconds = match self {
            Self::Stdio(config) => config.idle_timeout_ms,
            Self::Http(config) => config.idle_timeout_ms,
        };
        milliseconds.map_or(DEFAULT_IDLE_TIMEOUT, Duration::from_millis)
    }

    /// 协议生命周期选择。
    #[must_use]
    pub fn protocol_mode(&self) -> McpProtocolMode {
        match self {
            Self::Stdio(config) => config.protocol,
            Self::Http(config) => config.protocol,
        }
    }

    /// 传输名称（`stdio` / `http`）。
    #[must_use]
    pub const fn transport_name(&self) -> &'static str {
        match self {
            Self::Stdio(_) => "stdio",
            Self::Http(_) => "http",
        }
    }

    fn validate(&self, server: &str) -> Result<(), McpError> {
        match self {
            Self::Stdio(config) if config.command.trim().is_empty() => Err(
                McpError::Configuration(format!("MCP 服务器 `{server}` 的 command 不能为空")),
            ),
            Self::Http(config) if config.url.trim().is_empty() => Err(McpError::Configuration(
                format!("MCP 服务器 `{server}` 的 url 不能为空"),
            )),
            Self::Stdio(_) | Self::Http(_) => Ok(()),
        }
    }
}

/// stdio MCP 服务器配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStdioConfig {
    /// 要启动的可执行文件。
    pub command: String,
    /// 命令行参数。
    #[serde(default)]
    pub args: Vec<String>,
    /// 追加到子进程的环境变量。
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// 子进程工作目录。
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// 是否启用；默认启用。
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// 单次工具调用超时，单位毫秒。
    #[serde(default)]
    pub call_timeout_ms: Option<u64>,
    /// 连接 / 发现超时，单位毫秒。
    #[serde(default)]
    pub connect_timeout_ms: Option<u64>,
    /// 心跳间隔，单位毫秒；0 关闭心跳。
    #[serde(default)]
    pub heartbeat_interval_ms: Option<u64>,
    /// 空闲释放超时，单位毫秒；0 不自动释放连接。
    #[serde(default)]
    pub idle_timeout_ms: Option<u64>,
    /// 协议生命周期选择，默认 `auto`。
    #[serde(default)]
    pub protocol: McpProtocolMode,
}

/// Streamable HTTP MCP 服务器配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpHttpConfig {
    /// MCP Streamable HTTP 端点。
    pub url: String,
    /// 每个请求都附加的 HTTP 头。
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// 从该环境变量读取 Bearer Token，避免把密钥写进配置。
    #[serde(default)]
    pub bearer_token_env: Option<String>,
    /// 是否启用；默认启用。
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// 单次工具调用超时，单位毫秒。
    #[serde(default)]
    pub call_timeout_ms: Option<u64>,
    /// 连接 / 发现超时，单位毫秒。
    #[serde(default)]
    pub connect_timeout_ms: Option<u64>,
    /// 心跳间隔，单位毫秒；0 关闭心跳。
    #[serde(default)]
    pub heartbeat_interval_ms: Option<u64>,
    /// 空闲释放超时，单位毫秒；0 不自动释放连接。
    #[serde(default)]
    pub idle_timeout_ms: Option<u64>,
    /// 协议生命周期选择，默认 `auto`。
    #[serde(default)]
    pub protocol: McpProtocolMode,
}

const fn default_enabled() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_stdio_and_http_servers() {
        let config = McpConfig::from_json(
            r#"{
                "mcpServers": {
                    "local": {
                        "command": "my-mcp",
                        "args": ["--stdio"],
                        "env": {"TOKEN": "x"}
                    },
                    "remote": {
                        "url": "https://example.test/mcp",
                        "headers": {"X-Tenant": "demo"},
                        "bearerTokenEnv": "MCP_TOKEN"
                    },
                    "disabled": {
                        "command": "unused",
                        "enabled": false
                    }
                }
            }"#,
        )
        .expect("config");
        config.validate().expect("valid config");

        assert!(matches!(
            config.mcp_servers.get("local"),
            Some(McpServerConfig::Stdio(_))
        ));
        assert!(matches!(
            config.mcp_servers.get("remote"),
            Some(McpServerConfig::Http(_))
        ));
        assert_eq!(config.enabled_servers().count(), 2);
    }

    #[test]
    fn accepts_servers_alias_and_rejects_empty_endpoints() {
        let mut config =
            McpConfig::from_json(r#"{"servers":{"bad":{"command":"","enabled":true}}}"#)
                .expect("config");
        assert!(config.validate().is_err());

        config
            .mcp_servers
            .get_mut("bad")
            .expect("server")
            .clone_from(&McpServerConfig::Stdio(McpStdioConfig {
                command: "ok".to_owned(),
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
                enabled: true,
                call_timeout_ms: None,
                connect_timeout_ms: None,
                heartbeat_interval_ms: None,
                idle_timeout_ms: None,
                protocol: McpProtocolMode::Auto,
            }));
        config.validate().expect("valid config");
    }

    #[test]
    fn parses_lifecycle_and_resource_control_fields() {
        let config = McpConfig::from_value(serde_json::json!({
            "mcpServers": {
                "demo": {
                    "url": "https://example.test/mcp",
                    "protocol": "latest",
                    "connectTimeoutMs": 5000,
                    "heartbeatIntervalMs": 0,
                    "idleTimeoutMs": 60000
                }
            }
        }))
        .expect("config");
        let server = config.mcp_servers.get("demo").expect("server");
        assert_eq!(server.protocol_mode(), McpProtocolMode::Latest);
        assert_eq!(server.connect_timeout(), Duration::from_millis(5000));
        assert_eq!(server.heartbeat_interval(), Duration::ZERO);
        assert_eq!(server.idle_timeout(), Duration::from_millis(60000));
        assert_eq!(server.transport_name(), "http");
    }

    #[test]
    fn parses_direct_storage_mapping() {
        let config = McpConfig::from_value(serde_json::json!({
            "demo": {"command": "demo-mcp", "args": []}
        }))
        .expect("config");
        assert!(matches!(
            config.mcp_servers.get("demo"),
            Some(McpServerConfig::Stdio(_))
        ));
    }
}
