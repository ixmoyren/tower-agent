# MCP 客户端

`tower-agent` 使用 [`tower-mcp`](https://crates.io/crates/tower-mcp) 实现 Model Context
Protocol 客户端。MCP 在这里是一个静态内置插件 `tower-agent-plugin-mcp`，不是 agent
runtime 或插件 SDK 的内置能力。

`tower-agent-plugin-mcp` 启用了 `tower-mcp` 的 `protocol-2026-07-28` 特性，支持最新的
无状态 MCP 生命周期、`server/discover` 服务发现、`_meta` 按请求元数据、MRTR、Tasks 与
响应缓存提示；同时保留对 `initialize` 旧协议的兼容回退。

`tower-agent` 作为 MCP server 不在当前范围内；将来实现时应与 `tower-agent-cli` 一样位于
宿主/门面层。

## 插件边界

- `tower-agent-plugin-mcp` 依赖 `tower-agent-plugin-sdk`，实现 `StaticPlugin`。
- 一个插件可以管理多个 MCP server，但对插件注册表只暴露一个名为 `mcp` 的清单。
- 配置驱动的插件默认**懒连接**，只暴露 4 个 MCP 管理工具；`from_client` / `from_servers`
  用于已经持有连接的宿主或测试，直接暴露 `mcp__<server>__<tool>` 工具。
- `tower-agent` facade 通过 `mcp` feature 再导出该插件；CLI 默认启用。
- SDK 不依赖 `tower-mcp`，也不会出现 `mcp` feature。

## 配置来源与服务发现

MCP 配置通过 `tower-agent-plugin-sdk` 的 `storage` 契约读取，key 为 `mcp.servers`。
项目作用域中的值覆盖用户作用域，与其他 storage 配置使用相同的有效值规则。

配置值使用常见的 `mcpServers` 字段，也可以直接写成 server 名到连接配置的映射：

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/workspace"],
      "env": {
        "LOG_LEVEL": "warn"
      },
      "heartbeatIntervalMs": 30000,
      "idleTimeoutMs": 300000
    },
    "remote": {
      "url": "https://mcp.example.com/mcp",
      "headers": {
        "X-Tenant": "demo"
      },
      "bearerTokenEnv": "MCP_ACCESS_TOKEN",
      "callTimeoutMs": 120000,
      "connectTimeoutMs": 30000,
      "protocol": "auto"
    }
  }
}
```

写入用户级配置：

```sh
tower-agent --config-set \
  'mcp.servers={"demo":{"command":"demo-mcp","args":[]}}' \
  --config-scope user
```

`--no-mcp` 完全关闭本次运行的 MCP client。

### 通用字段

stdio 与 Streamable HTTP server 都支持：

| 字段 | 默认 | 说明 |
|---|---|---|
| `enabled` | `true` | 是否启用该 server；禁用的 server 仍会出现在发现列表中但不能连接 |
| `callTimeoutMs` | `120000` | 单次 `tools/call` 超时 |
| `connectTimeoutMs` | `30000` | 连接、握手、服务发现与 `tools/list` 超时 |
| `heartbeatIntervalMs` | `30000` | 已连接期间的心跳间隔；`0` 关闭心跳 |
| `idleTimeoutMs` | `300000` | 无调用超过该时间后自动断开并释放资源；`0` 不自动释放 |
| `protocol` | `"auto"` | `auto` 优先 `server/discover`，失败回退 `initialize`；`latest` 只用 2026-07-28；`stable` 只用 `initialize` |

stdio 额外支持 `command`、`args`、`env`、`cwd`；Streamable HTTP 额外支持 `url`、
`headers`、`bearerTokenEnv`。

认证 token 建议通过 `bearerTokenEnv` 指向环境变量，不要把长期密钥直接写进项目配置。

### 运行期重新发现

- CLI 使用 `McpPlugin::from_store_best_effort(Arc<dyn ConfigStore>, project)` 保留 storage
  引用，MCP 插件可随运行期配置更新重新发现 server。
- `mcp_discover` 默认在列 server 或发现指定 server 前刷新一次 storage 配置；
  `refresh=false` 可跳过刷新。
- `McpPlugin::refresh_servers()` 也会执行同样的发现与协调：新增 server 立即登记，
  配置不变的 server 保留现有连接，配置变化或删除的 server 会关闭连接。
- 没有配置存储时，使用构造插件时传入的静态配置。

## 工具

### 懒连接模式（配置构造 / CLI）

`connect*`、`from_config`、`from_store*` 只校验并登记配置，**不会在启动时连接任何 server**。
插件暴露 4 个标准 `AgentTool`：

| 工具 | 作用 |
|---|---|
| `mcp_discover` | 不传 `server` 时列出已发现 server 的状态（不连接）；传 `server` 时按需连接并返回协议生命周期、版本、capabilities、instructions 与完整工具定义 |
| `mcp_call` | 调用指定 server 的远端工具；首次调用才建立连接，之后受心跳与空闲释放管理 |
| `mcp_status` | 查看 server 状态（连接态、生命周期、协议版本、工具摘要、心跳次数、最近错误等），不触发连接 |
| `mcp_disconnect` | 立即断开单个或全部连接并释放子进程 / HTTP 资源；下次使用时再懒重连 |

`mcp_call` 的参数：

```json
{
  "server": "filesystem",
  "tool": "read_file",
  "arguments": { "path": "/workspace/README.md" }
}
```

`arguments` 可以是 JSON 对象，也可以是包含 JSON 对象的字符串。

### 直接工具模式（已连接客户端）

`from_client` / `from_servers` 保留兼容的直接工具映射：

```text
server = "github"
remote tool = "search.code"
agent tool = "mcp__github__search_code"
```

多个 server 可以暴露同名工具，插件会对规范化后的重名追加稳定数字后缀（例如 `_2`）。
server 名会写入 `ToolNamespace`；MCP annotations 会映射为 `ToolAnnotations`。

### 调用结果转换

- MCP 文本转为 `ContentBlock::Text`。
- MCP 图片转为 `ContentBlock::Image`。
- 音频和不支持直接展示的二进制资源转为说明文本，完整原始 content 保留在工具 details。
- `structuredContent` 保留到 `AgentToolResult::structured_content`。
- 协议级 `isError` 保留到 `AgentToolResult::is_error`。

## 懒连接、心跳与空闲释放

每个 server 独立维护运行状态：

1. **首次使用才连接**：`mcp_discover(server=...)` 或 `mcp_call` 触发连接；启动时不 spawn
   子进程、不创建 HTTP 会话、不启动后台心跳任务。
2. **协议发现**：`protocol=auto`（默认）先以 2026-07-28 客户端配置调用
   `server/discover`；如果旧 server 不支持（例如返回 method not found / 版本不匹配），
   关闭本次探测连接并**新建连接**回退到 `initialize`，避免复用半探测状态。第一次成功后
   会记住实际生命周期，后续重连直接使用它。
3. **心跳**：连接期间后台任务按 `heartbeatIntervalMs` 维持连接：
   - `initialize` 生命周期使用 `ping`；
   - 2026-07-28 生命周期已移除 `ping`，使用能力允许的轻量列表请求（通常是
     `tools/list`，同时刷新工具缓存；没有 tools 时退回 resources / prompts，最后检查
     传输连接状态）。
4. **心跳失败**：记录错误到 `last_error`，关闭传输并回到 `Disconnected`；不会在后台无限
   重连。
5. **空闲释放**：超过 `idleTimeoutMs` 没有用户调用且没有进行中的工具调用时自动断开，
   停止心跳、关闭 stdio 子进程 / HTTP 连接。之后再次调用工具会重新懒连接。
6. **手动释放**：`mcp_disconnect` / `McpConnection::shutdown` / `Host::shutdown_async`
   都会停止心跳并关闭连接。

`McpServerStatus` 暴露 `state`、`lifecycle`、`protocol_version`、`capabilities`、
`server_info`、`instructions`、`tools`、`heartbeat_interval_ms`、`idle_timeout_ms`、
`connected_at_ms`、`last_used_ms`、`last_heartbeat_ms`、`heartbeats`、`reconnects` 与
`last_error`，可用于 TUI / 监控 / 健康检查。

## 启动与停机

CLI 启动时只从 storage 发现并登记 MCP server 配置，不主动连接；因此不可达或缺失二进制的
server 不会阻止会话启动或内置工具加载。连接失败会在对应工具结果和 `mcp_status` /
`mcp_discover` 的状态中出现。

MCP 插件在 `StaticPlugin::install` 时通过 `PluginContext::register_extension` 注册异步关闭 Hook，
`Host::shutdown_async` 会 await 各 server 关闭（取消心跳任务并关闭 stdio 子进程 / HTTP 连接）。
`McpPlugin::shutdown` 也实现了同步回退（有 Tokio 时 spawn 关闭任务），但宿主应优先通过
`Host::shutdown_async` 或把插件注册为 `ShutdownCoordinator` 的资源 Hook 以获得完成点。

## 库宿主

```rust
use std::sync::Arc;
use tower_agent::mcp::McpPlugin;

let plugin = Arc::new(
    McpPlugin::from_store_best_effort(store.clone(), project)
        .await?
        .expect("storage 中存在 MCP 配置"),
);
// 或者静态配置（同样懒连接）：
// let plugin = Arc::new(McpPlugin::connect(&config).await?);

let tools = tower_agent::assembly::HostPlugins::new(cwd)
    .with_mcp(plugin.clone())
    .tools()?;
```

需要直接管理某个 server 时，可通过 `plugin.status(name)`、`plugin.connection(name)`、
`plugin.refresh_servers()` 与 `plugin.shutdown().await`；`McpConnection` 提供
`discover()`、`call_tool()`、`shutdown()` 与 `status()`。

宿主停机时应调用 `Host::shutdown_async`（会执行插件注册的关闭扩展），或直接 await
`plugin.shutdown()` / 把插件注册为 `ShutdownCoordinator` 的资源 Hook。

## 当前限制

- 2026-07-28 协议没有 `ping`，所以该生命周期的心跳使用轻量列表请求 / 连接检查；如果
  server 对可缓存列表返回很长 TTL，心跳可能主要验证本地传输仍存活。
- 配置驱动的懒连接模式不预先注册 `mcp__<server>__<tool>` 直接工具，而是通过
  `mcp_discover` + `mcp_call` 动态发现和调用；直接工具模式仍保留在 `from_client` /
  `from_servers`。
- 不实现 MCP resources、prompts、sampling、elicitation 和 roots 的 agent 高层入口；
  `tools/list` 在连接建立与心跳时刷新。
- 暂不实现 tower-agent MCP server。
