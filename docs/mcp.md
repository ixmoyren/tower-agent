# MCP 客户端

`tower-agent` 使用 [`tower-mcp`](https://crates.io/crates/tower-mcp) 实现 Model Context
Protocol 客户端。MCP 在这里是一个静态内置插件 `tower-agent-plugin-mcp`，不是 agent
runtime 或插件 SDK 的内置能力。

本轮只实现 MCP client：agent 可以连接外部 MCP server、发现其工具，并像调用本地工具一样
调用这些远端工具。`tower-agent` 作为 MCP server 不在本轮范围内；将来实现时应与
`tower-agent-cli` 一样位于宿主/门面层。

## 插件边界

- `tower-agent-plugin-mcp` 依赖 `tower-agent-plugin-sdk`，实现 `StaticPlugin`。
- 一个插件可以同时管理多个 MCP server 连接，但对插件注册表只暴露一个名为 `mcp` 的清单。
- 每个远端工具都会转成标准 `AgentTool`，因此能使用现有工具过滤、权限、Hook、UI 和并发模型。
- `tower-agent` facade 通过 `mcp` feature 再导出该插件；CLI 默认启用。
- SDK 不依赖 `tower-mcp`，也不会出现 `mcp` feature。

## 配置来源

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
      }
    },
    "remote": {
      "url": "https://mcp.example.com/mcp",
      "headers": {
        "X-Tenant": "demo"
      },
      "bearerTokenEnv": "MCP_ACCESS_TOKEN",
      "callTimeoutMs": 120000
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

stdio server 支持 `command`、`args`、`env`、`cwd`、`enabled` 和 `callTimeoutMs`。
Streamable HTTP server 支持 `url`、`headers`、`bearerTokenEnv`、`enabled` 和
`callTimeoutMs`。默认单次调用超时为 120 秒。

认证 token 建议通过 `bearerTokenEnv` 指向环境变量，不要把长期密钥直接写进项目配置。

## 工具映射

远端工具名会加上稳定的 server 前缀并做安全字符规范化：

```text
server = "github"
remote tool = "search.code"
agent tool = "mcp__github__search_code"
```

这样多个 server 可以暴露同名工具，同时避免模型工具名中的点号等字符。server 名会写入
`ToolNamespace`；MCP annotations 会映射为 `ToolAnnotations`。如果规范化后仍发生重名，
插件会追加稳定的数字后缀（例如 `_2`）。

调用结果按以下规则转换：

- MCP 文本转为 `ContentBlock::Text`。
- MCP 图片转为 `ContentBlock::Image`。
- 音频和不支持直接展示的二进制资源转为说明文本，完整原始 content 保留在工具 details。
- `structuredContent` 保留到 `AgentToolResult::structured_content`。
- 协议级 `isError` 保留到 `AgentToolResult::is_error`。

## 启动与停机

CLI 在创建 agent 会话前连接 MCP server 并发现工具。某个 server 连接失败不会阻止其他
server 或内置工具启动；失败信息会显示在 TUI notice 或 print 模式 stderr 中。

MCP 插件在 `StaticPlugin::install` 时通过 `PluginContext::register_extension` 注册异步关闭 Hook，
`Host::shutdown_async` 会 await 各 server 关闭（取消后台循环并关闭 stdio 子进程 / HTTP 连接）。
`McpPlugin::shutdown` 也实现了同步回退（有 Tokio 时 spawn 关闭任务），但宿主应优先通过
`Host::shutdown_async` 或把插件注册为 `ShutdownCoordinator` 的资源 Hook 以获得完成点。

## 库宿主

异步连接完成后，把插件加入 `HostPlugins`：

```rust
let plugin = std::sync::Arc::new(
    tower_agent::mcp::McpPlugin::connect_from_store_best_effort(&store, project)
        .await?
        .expect("storage 中存在 MCP 配置"),
);
let tools = tower_agent::assembly::HostPlugins::new(cwd)
    .with_mcp(plugin.clone())
    .tools()?;
```

宿主停机时应调用 `Host::shutdown_async`（会执行插件注册的关闭扩展），或直接 await
`plugin.shutdown()` / 把插件注册为 `ShutdownCoordinator` 的资源 Hook。

## 当前限制

- 不刷新运行期变化的 `tools/list`；配置或 server 工具变化后需重新创建插件。
- 不实现 MCP resources、prompts、sampling、elicitation 和 roots 的 agent 高层入口。
- 暂不实现 tower-agent MCP server。
