# 可观测性（OpenTelemetry）

`tower-agent` 的可观测性由可选的 `tower-agent-observability` crate 提供：本地结构化日志、
OTLP trace/metrics、可选 OTLP logs，以及跨 Provider HTTP / MCP / WASM guest 的 W3C trace
context 传播。

默认构建不引入任何 OpenTelemetry 依赖；引擎 crate 只依赖 `tracing` 并输出 span/event/指标事件。

## 1. 开关与构建

### facade（`tower-agent`）

| feature | 作用 |
|---|---|
| `observability` | 引入 `tower-agent-observability`、在 `tower-agent` 下再导出 `observability`，并开启内置 Provider HTTP 与 MCP client 的 trace 包装 |
| `observability-logs` | 增加 OTLP logs 导出（隐含 `observability`） |
| `observability-grpc` | 增加 OTLP/gRPC 传输（隐含 `observability`，需要 Tokio 运行时） |

### CLI（`tower-agent-cli`）

| feature | 作用 |
|---|---|
| `observability` | 转发到 `tower-agent/observability`，CLI 才会初始化 subscriber |
| `observability-logs` | 转发到 `tower-agent/observability-logs` |
| `observability-grpc` | 转发到 `tower-agent/observability-grpc` |

这些 feature 默认关闭，需要显式开启：

```sh
cargo build -p tower-agent-cli --features observability
cargo build -p tower-agent-cli --features observability,observability-logs
```

### CLI 开关

```text
--observability              开启可观测性（需要带 observability feature 编译）
--otel-endpoint <URL>        OTLP endpoint（默认读 OTEL_EXPORTER_OTLP_ENDPOINT / OTEL_EXPORTER_OTLP_TRACES_ENDPOINT）
--otel-protocol <grpc|http>  OTLP 传输，默认 http/protobuf；grpc 需要 observability-grpc
--otel-sampling <ratio>      head sampling 比例 [0, 1]，默认 0.1；0 关闭、1 全采
--otel-content               采集 prompt / 工具参数与结果（敏感内容，默认关闭）
--log-filter <FILTER>        本地日志过滤表达式，默认 info,tower_agent=debug；也读 RUST_LOG
--log-format <text|json>     本地日志格式，默认 text
--log-file <PATH>            写按天滚动的日志文件；交互式 TUI 未指定时默认写到 state 目录
--log-otlp                   同时通过 OTLP 导出日志（需要 observability-logs）
```

CLI 在以下任一条件成立时尝试初始化可观测性：`--observability`、任一 `--otel-*` /
`--log-*` 参数，或环境变量 `OTEL_EXPORTER_OTLP_ENDPOINT`、
`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`、`TOWER_AGENT_OBSERVABILITY` 存在。
`OTEL_SDK_DISABLED=1`（或 `true`）会直接跳过初始化。

行为细节：

- 只有 endpoint 存在时（`--otel-endpoint` 或上述 endpoint 环境变量）才创建 OTLP exporter；
  仅有本地日志参数时 `otlp_enabled = false`，仍安装日志与 tracing subscriber。
- 交互式 TUI 未指定 `--log-file` 时，日志写到
  `dirs::state_dir()/tower-agent/logs/tower-agent.log`（回退到 data local dir），按天滚动，
  最多保留 7 个文件；非交互模式下默认写 stderr。
- 未编译 `observability` feature 时，传入 `--observability` 或 `--otel-endpoint` 会打印提示并
  继续运行；其余 observability 参数不会生效。
- 初始化失败（例如 subscriber 已安装）只打印错误，不阻止 agent 启动。
- `ObservabilityGuard` 在退出/drop 时调用 `force_flush` 并带 5s 超时关闭 provider。

### 环境变量

| 变量 | 作用 |
|---|---|
| `OTEL_SDK_DISABLED` | `1` / `true` 时禁用初始化 |
| `OTEL_SERVICE_NAME` | `service.name`，默认 `tower-agent` |
| `OTEL_RESOURCE_ATTRIBUTES` | 读取 `deployment.environment.name` |
| `TOWER_AGENT_ENV` | `OTEL_RESOURCE_ATTRIBUTES` 未提供环境名时的回退 |
| `OTEL_EXPORTER_OTLP_ENDPOINT` / `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | 默认 OTLP endpoint；存在时 CLI 自动启用 |
| `OTEL_EXPORTER_OTLP_PROTOCOL` | `http/protobuf`（或 `http`/`http-proto`）或 `grpc` |
| `OTEL_TRACES_SAMPLER` / `OTEL_TRACES_SAMPLER_ARG` | sampler：`always_on` / `always_off` / `traceidratio` / `parentbased_traceidratio` 等；默认 `ParentBased(TraceIdRatio(0.1))` |
| `TOWER_AGENT_OBSERVABILITY` | 只要存在即触发 CLI 初始化 |
| `TOWER_AGENT_OTEL_CONTENT` | 设为 `1`/`true`/`yes`/`on` 开启内容采集 |
| `RUST_LOG` | 本地日志默认过滤器来源 |
| `OTEL_EXPORTER_OTLP_HEADERS` 等标准 SDK 变量 | 由 OTLP SDK 自行读取（未在 CLI 层额外解析） |

## 2. Crate 与 API

`tower-agent-observability` 公开：

```rust
pub struct ObservabilityConfig {
    pub service_name: String,
    pub service_version: String,
    pub environment: Option<String>,
    pub endpoint: Option<String>,
    pub otlp_enabled: bool,
    pub protocol: Protocol,              // HttpProtobuf | Grpc
    pub sampling: Sampling,              // ParentBased(ratio) | AlwaysOn | AlwaysOff
    pub export_timeout: Duration,        // 默认 5s
    pub max_attributes_per_span: u32,    // 默认 128
    pub max_events_per_span: u32,        // 默认 32
    pub log: LogConfig,
    pub content_capture: bool,
}

pub fn init(config: ObservabilityConfig) -> Result<ObservabilityGuard, ObservabilityError>;
```

`ObservabilityGuard` 提供 `shutdown()`（幂等，drop 时再次执行），用于 flush trace/metrics/log。
`init` 只能成功安装一次全局 subscriber，库宿主若已有 subscriber 应自行组合 layer。

内部模块：

| 模块 | 职责 |
|---|---|
| `config` | 环境变量 + CLI 配置合并、校验、默认值 |
| `logging` | `EnvFilter` + text/JSON 输出 + 按天滚动文件 + `tracing-log` 桥接 |
| `otel` | Resource、sampler、`BatchSpanProcessor`、`PeriodicReader`、OTLP exporters；注册 W3C TraceContext + Baggage propagator |
| `layers` | `TraceTransport`：provider `HttpTransport` 包装，生成 `http.client` span 并注入/提取 W3C context |
| `mcp` | `McpTraceTransport`：包装 `tower_mcp::client::ClientTransport`，在 `params._meta` 注入 W3C context 并生成 `mcp.rpc` span |
| `semconv` | span / metric 字段名常量 |

本地日志默认过滤器会追加 `,tower_metrics=off`，避免指标事件噪声进入日志。日志格式
`text` 在写 stderr 时启用 ANSI，写文件时禁用；`json` 为逐行 JSON 并带当前 span/span list。

## 3. 埋点

### Span 模型

| Span | 位置 | 关键属性 |
|---|---|---|
| `agent.request` | `AgentService::run` / `AgentService::run_stream` | `gen_ai.operation.name`、`agent.name`、`agent.session_id`、`agent.input.messages`、`agent.tools.count`、`gen_ai.request.model`、`gen_ai.provider.name`；流式带 `agent.stream=true` |
| `agent.run` | `runtime/src/agent.rs::Agent::run` | `gen_ai.operation.name=invoke_agent`、`agent.run.mode`、`agent.stop_reason`、`agent.cancelled`、`otel.status_code` |
| `agent.turn` | `runtime/src/agent_loop.rs` 每轮 | `agent.turn.index`、`agent.tool_calls.count`、`agent.stop_reason` |
| `gen_ai.chat` | `agent_loop.rs::stream_assistant_response` | provider/model、stream、usage（input/output/cache_read/cache_write）、`gen_ai.response.finish_reasons`、`agent.llm.ttft_ms`、`error.type`、`otel.status_code`；开启内容采集时的 `gen_ai.prompt`（截断 4 KiB） |
| `tool.call` | `agent_loop.rs::execute_prepared` | `gen_ai.tool.name`、`gen_ai.tool.call.id`、`tool.is_error`、`tool.result.blocks`、`error.type`、`otel.status_code`；内容采集时的 `tool.args.json` / `tool.result.text`（截断 4 KiB） |
| `vfs.op`（debug） | `tower-agent-vfs/src/workspace.rs` 的 `#[tracing::instrument]` | `vfs.op`、`vfs.path`、`vfs.bytes`、`vfs.range.*`、`vfs.from`、`vfs.to`、`vfs.recursive` 等 |
| `plugin.exec` | `tower-agent-plugin-host/src/host.rs::dispatch` | `plugin.id`、`plugin.call` |
| `http.client` | `tower-agent-observability::TraceTransport` | `otel.kind=client`、`http.request.method`、query 脱敏后的 `url.full`、provider/model、`http.response.status_code`、`error.type`、`otel.status_code`；不记录请求体 |
| `mcp.tool.call` | `tower-agent-plugin-mcp::McpToolService::call` | `mcp.server`、`mcp.tool`、`gen_ai.tool.name`、`gen_ai.tool.call.id`、`otel.status_code` |
| `mcp.rpc` | `tower-agent-observability::McpTraceTransport::send` | `mcp.method` |
| `sandbox.exec` | rquickjs / monty / `VfsCommandSandbox` | `sandbox.runtime`（`rquickjs` / `monty` / `wasi`）、monty 的 `sandbox.setup`、WASI 的 `sandbox.program` / `sandbox.argv_len` / `sandbox.exit_code` |

### Trace context 传播

- **Provider HTTP**：`tower-agent-plugin-providers` 在 `observability` feature 下用
  `TraceTransport<ReqwestTransport>` 包装底层传输，发送前注入 `traceparent` / `tracestate` /
  `baggage`。URL 会去掉 query/fragment 后再写入 span。
- **MCP**：`tower-agent-plugin-mcp` 的 `observability` feature（facade 的 `observability` 自动
  开启）用 `McpTraceTransport` 包装 stdio / Streamable HTTP 传输，对带 `method` 的 JSON-RPC
  消息写入 `params._meta` 下的 `traceparent` / `tracestate` / `baggage`，并生成 `mcp.rpc` span。
- **WASI 命令组件**：`VfsCommandSandbox` 把当前 context 注入 guest 环境变量 `TRACEPARENT` /
  `TRACESTATE` / `BAGGAGE`。
- **rquickjs codemode**：`run-opts.trace-context` 传 JSON，guest 暴露为 `globalThis.otel`。
- **monty codemode**：`start(source, trace-context)` 传 JSON，guest 暴露为
  `OTEL_TRACEPARENT` / `OTEL_TRACESTATE` / `OTEL_BAGGAGE`。
- 未开启可观测性时 `trace_context()` 返回 `None`，guest 仍正常运行。

`tower_agent_core::observability` 还提供进程级 `set_content_capture` / `content_capture` 与
`TraceContextData`（`envs()` / `to_json()`）。

## 4. Metrics

指标以 `target: "tower_metrics"` 的 tracing event 发出，由 `tracing-opentelemetry` 的
`MetricsLayer` 采集为 OTel metrics。当前实际发出：

| 指标 | 类型 | 主要标签 | 位置 |
|---|---|---|---|
| `agent_runs` | 单调计数器 | `status` | `Agent::run` |
| `agent_run_duration` | histogram（秒） | `status` | `Agent::run` |
| `agent_turns` | 单调计数器 | — | `agent_loop::run_loop` |
| `agent_llm_requests` | 单调计数器 | `provider`、`model`、`status` | `agent_loop` |
| `agent_llm_duration` | histogram（秒） | `provider`、`model` | `agent_loop` |
| `gen_ai_client_token_usage` | histogram（token） | `token_type`（`input` / `output`）、`provider`、`model` | `agent_loop` |
| `agent_tool_calls` | 单调计数器 | `tool`、`status` | `agent_loop` |
| `agent_tool_duration` | histogram（秒） | `tool` | `agent_loop` |
| `agent_pool_inflight` | counter（+1/-1） | — | `AgentPool::call` |
| `agent_pool_queued` | counter（+1/-1） | — | `AgentPool::poll_ready` |
| `agent_vfs_bytes` | 单调计数器（字节） | `op`（`read` / `write`） | `Workspace::read` / `write_with` |
| `agent_plugin_calls` | 单调计数器 | `call`、`status` | `Host::dispatch` |
| `agent_sandbox_duration` | histogram（秒） | `runtime` | `VfsCommandSandbox::run` |
| `agent_shutdown_duration` | histogram（秒） | `forced` | `ShutdownCoordinator::shutdown_with` |

约定：不使用 session id、路径、tool call id 作为 metric label；动态值只进 span 属性。
`semconv` 中的 `agent_telemetry_dropped` 等常量目前只是预留名称，尚未在代码中发出。

## 5. 性能与安全边界

- feature 关闭时完全不链接 OTel SDK，不启动导出线程；引擎 crate 只做 `tracing` 宏调用。
- 请求路径不做同步导出：trace/metrics 使用批量 exporter；内容采集默认关闭且截断到 4 KiB。
- `MessageUpdate` 这类逐 token 事件不会复制给遥测；`gen_ai.chat` 在终态记录 usage/TTFT。
- HTTP 请求体、工具结果原文默认不记录；provider URL 会去掉 query/fragment。
- 日志文件按天滚动；TUI 默认写文件避免污染界面。

## 6. 示例与测试

- 本地示例见 [`examples/observability/`](../examples/observability/README.md)（Collector + Jaeger）：

```sh
cd examples/observability
docker compose up -d
cargo run -p tower-agent-cli --features observability -- \
  --observability --otel-endpoint http://localhost:4318 --otel-sampling 1.0 \
  --log-format json --log-file /tmp/tower-agent.log "explain this repository"
```

- 集成测试：
  - `crates/tower-agent-observability/tests/init.rs`：本地日志文件、`http.client` span、
    `traceparent` 注入与 `TraceContextData`；
  - `crates/tower-agent-observability/tests/mcp.rs`：MCP `params._meta` 注入；
  - `crates/tower-agent-vfs/tests/trace.rs`、`crates/tower-agent-rquickjs/tests/smoke.rs`、
    `crates/tower-agent-plugin-monty/src/lib.rs`：`vfs.op` / `sandbox.exec` span 与 guest context。
