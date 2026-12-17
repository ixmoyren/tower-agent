# 可观测性方案（OpenTelemetry）

状态：Phase 0–3 主体已落地。`tower-agent-observability` 已提供本地结构化日志、
OTLP trace/metrics、可选 OTLP logs、W3C 传播和 `http.client` 传输层；引擎 crate 的
run/turn/LLM/tool/plugin/sandbox/VFS 埋点已接入；MCP `_meta` 与 WASM guest
 trace context 已打通。默认构建仍不引入 OTel。

实现入口：

- facade feature：`observability`（`observability-logs` / `observability-grpc` 扩展）；
- CLI feature：`observability`（`observability-logs` / `observability-grpc`）；
- 本地示例：`examples/observability/`（Collector + Jaeger）。

## 1. 现状

- `tracing` 只在 `runtime` / `vfs` / `sandbox` / `plugin-monty` 中以零散事件出现：
  `runtime/src/shutdown.rs`、`vfs/src/workspace.rs`、`vfs/src/locks.rs` 等。
- `core` / `provider` / `plugin` / `plugin-host` / `storage` / `command` 基本没有日志。
- 库代码里仍有 `eprintln!`（`plugin-host/src/host.rs`、`plugin-sdk/src/jit_host.rs`、
  `plugin-rquickjs/src/lib.rs`、`cli` 各处），无法被统一收集、过滤或关联到一次 run。
- CLI 没有初始化 subscriber；TUI 模式下错误日志直接写 stderr 会干扰界面。
- 没有 trace/metric/log 导出，没有 trace context 传播，没有请求级关联。
- 但架构本身有两个很好的切入点：
  1. Provider、工具、agent 都是 `tower::Service` / `Layer`，天然适合在边界生成 span；
  2. `AgentEvent` 已经描述 run/turn/tool 的生命周期，可作为低侵入的辅助观测点。

## 2. 目标与非目标

### 目标

- 一次 agent run 能看到完整调用树：
  `agent.run → agent.turn → gen_ai.chat → http.client → tool.call → vfs/plugin/sandbox`。
- 三类信号：
  - **Trace 为主**：带 GenAI 语义约定、token usage、错误与取消。
  - **Metrics 为辅**：run/turn/LLM/tool 的计数、时延、token、并发与错误。
  - **Logs**：结构化、可落文件、可选择性导出 OTLP；TUI 不被污染。
- 通过 W3C TraceContext 与上游（axum/协议/CLI）和下游（provider HTTP、MCP）关联。
- **feature 关闭时**：不引入 OTel 依赖、不启动导出线程、不分配 span 属性；
  库只保留 `tracing` 元数据，宿主可自行安装 subscriber。
- **feature 开启时**：默认低采样、批量异步导出，请求路径不做同步 I/O。

### 非目标

- 不自建 Collector / 后端；只输出 OTLP。
- 默认不采集 prompt、文件内容、工具参数、密钥等敏感内容。
- 首期不做跨进程/跨 WASM 的完整 trace 传播；动态 `cdylib` 插件与宿主同进程，先复用
  tracing 上下文，WASM guest 的传播放到后续阶段。
- 不把 `AgentEvent` 变成遥测总线；`MessageUpdate` 这类逐 token 事件不复制给遥测。

## 3. 总体架构

```
┌──────────────────────────────────────────────────────────────┐
│ 宿主：CLI / TUI / axum / 自研服务                            │
│  tower-agent-observability（可选）                            │
│  ├─ subscriber：EnvFilter + fmt/file + OTel layers            │
│  ├─ resource / sampler / batch exporter / shutdown flush      │
│  ├─ TraceTransport + 引擎内的 run/turn/LLM/tool span         │
│  └─ metrics instruments + 语义约定常量                        │
└───────────────▲──────────────────────────────────────────────┘
                │ tracing 宏 / OTel layer（可选依赖）
┌───────────────┴──────────────────────────────────────────────┐
│ 引擎 crate（无 OTel 依赖，只有 tracing）                      │
│ core / runtime / provider / plugin / plugin-host / vfs /      │
│ sandbox / storage / command / plugin-sdk                     │
└──────────────────────────────────────────────────────────────┘
```

关键决策：**埋点与导出分离**。

- 引擎 crate 只依赖 `tracing`，写结构化 span/event，不依赖 OpenTelemetry。
- 新 crate `tower-agent-observability` 依赖 OTel SDK/OTLP，负责初始化、采样、指标、
  日志与关闭时 flush；只有宿主显式开启 feature 才被编译进来。
- 这样库使用者可以：
  - 不开启 feature：完全无 OTel；
  - 开启 feature：使用内置 OTLP；
  - 只依赖引擎 crate：用自己的 `tracing-subscriber` / OTel 方案接管。

## 4. Feature 设计

### 4.1 workspace / 门面

```toml
# Cargo.toml（workspace）—— 当前实现版本
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter", "fmt", "json", "registry", "tracing-log"] }
tracing-appender = "0.2"
tracing-opentelemetry = "0.34"
opentelemetry = "0.33"
opentelemetry_sdk = "0.33"
opentelemetry-otlp = { version = "0.33", default-features = false }
opentelemetry-appender-tracing = { version = "0.33", default-features = false }
```

```toml
# crates/tower-agent/Cargo.toml
[features]
# 默认关闭；开启后可使用内置 OTLP + 本地结构化日志
observability = ["dep:tower-agent-observability", "tower-agent-plugin-providers/observability"]
observability-logs = ["observability", "tower-agent-observability/otlp-logs"]
observability-grpc = ["observability", "tower-agent-observability/otlp-grpc"]

[dependencies]
tower-agent-observability = { workspace = true, optional = true }
```

```toml
# crates/tower-agent-observability/Cargo.toml
[features]
default = ["fmt", "otlp"]

# 本地结构化日志（tracing-subscriber + 滚动文件）
fmt = ["dep:tracing-appender", "dep:tracing-log"]
# OTLP trace + metrics（默认 HTTP/protobuf，批量导出）
otlp = [
  "dep:tower-agent-provider",
  "dep:futures-util",
  "dep:opentelemetry",
  "dep:opentelemetry_sdk",
  "dep:opentelemetry-otlp",
  "dep:tracing-opentelemetry",
  "opentelemetry-otlp/http-proto",
  "opentelemetry-otlp/reqwest-blocking-client",
  "opentelemetry-otlp/trace",
  "opentelemetry-otlp/metrics",
]
# 可选 gRPC 传输
otlp-grpc = ["otlp", "dep:tokio", "opentelemetry-otlp/grpc-tonic"]
# MCP client transport 包装：把 trace context 注入 params._meta
mcp = ["otlp", "dep:tower-mcp", "dep:async-trait", "dep:serde_json"]
# OTLP logs（默认不导出，成本高）
otlp-logs = ["otlp", "dep:opentelemetry-appender-tracing", "opentelemetry-otlp/logs", "opentelemetry_sdk/logs"]
```

```toml
# crates/tower-agent-cli/Cargo.toml
[features]
observability = ["tower-agent/observability"]
observability-logs = ["observability", "tower-agent/observability-logs"]
observability-grpc = ["observability", "tower-agent/observability-grpc"]
```

说明：

- `observability` 是**门面 feature**，不会把 OTel 依赖传染给只使用
  `tower-agent-core/runtime/provider` 的宿主。
- 引擎 crate 只需要新增 `tracing = { workspace = true }`，不新增 feature，
  避免 20 多个 crate 的 feature 组合爆炸。
- 如果宿主需要严格“编译期零埋点”，可以：
  - 只依赖具体引擎 crate 并自行控制编译特性；或
  - 在 release 使用 `tracing` 的 `release_max_level_*` 特性，把低级别日志编译掉。
  这是宿主级选择，不放进 `tower-agent` 默认 feature。

### 4.2 CLI 开关

```text
--observability              开启可观测（默认关闭；需要二进制带 feature 编译）
--otel-endpoint <URL>        OTLP endpoint；默认读 OTEL_EXPORTER_OTLP_ENDPOINT
--otel-protocol <grpc|http>  默认 http/protobuf（gRPC 需 `observability-grpc`）
--otel-sampling <ratio>      head sampling 比例，默认 0.1；本地调试 1.0
--otel-content              采集 prompt / 工具参数与结果（危险，默认关闭）
--log-filter <FILTER>       默认 info,tower_agent=debug；读 RUST_LOG
--log-format <text|json>    默认 text
--log-file <PATH>           TUI / 守护模式写文件；默认 XDG state 目录下按天滚动
--log-otlp                  同时导出 OTLP logs（需 `observability-logs`）
```

标准 OTel 环境变量优先兼容：

`OTEL_SDK_DISABLED`、`OTEL_SERVICE_NAME`、`OTEL_RESOURCE_ATTRIBUTES`、
`OTEL_EXPORTER_OTLP_ENDPOINT`、`OTEL_EXPORTER_OTLP_PROTOCOL`、
`OTEL_EXPORTER_OTLP_HEADERS`、`OTEL_TRACES_SAMPLER`、
`OTEL_TRACES_SAMPLER_ARG`、`OTEL_METRICS_EXPORTER`、`OTEL_LOGS_EXPORTER`。

## 5. 新 crate：`tower-agent-observability`

建议对外 API：

```rust
pub struct ObservabilityConfig {
    pub service_name: String,          // 默认 "tower-agent"
    pub service_version: String,       // env!("CARGO_PKG_VERSION")
    pub environment: Option<String>,   // OTEL_RESOURCE_ATTRIBUTES / config
    pub endpoint: Option<String>,
    pub otlp_enabled: bool,            // false 时只保留本地日志/不导出
    pub protocol: Protocol,            // Grpc | HttpProtobuf
    pub sampling: Sampling,            // ParentBased(TraceIdRatio) / AlwaysOn/Off
    pub export_timeout: Duration,      // 默认 5s
    pub max_attributes_per_span: u32,
    pub max_events_per_span: u32,
    pub log: LogConfig,                // filter / format / file / otlp
    pub content_capture: bool,         // 默认 false
}

pub struct ObservabilityGuard { /* 持有 providers 与 logger guard */ }

pub fn init(config: ObservabilityConfig) -> Result<ObservabilityGuard, ObservabilityError>;
// guard.shutdown() 立即 force_flush；Drop 时再次有界 flush
```

内部模块：

| 模块 | 职责 |
|------|------|
| `config` | 环境变量 + CLI 配置合并、校验、脱敏 |
| `layers` | `TraceTransport`（HTTP span + W3C 注入/提取） |
| `otel` | Resource、sampler、BatchSpanProcessor、PeriodicReader、OTLP exporters |
| `semconv` | GenAI / HTTP / VFS / plugin / metric 名称常量 |
| `logging` | fmt/JSON/file appender、TUI 安全输出、`tracing-log` 桥接 |
| `tests/init.rs` | 本地日志 + W3C `traceparent` 注入的集成冒烟测试 |

`shutdown` 顺序很重要：先停止接收新 run → 等待在途 run → flush span/metric/log →
关闭 exporter。与现有 `ShutdownCoordinator` 对接，不要用 `std::process::exit`。

## 6. Span 模型

### 6.1 调用树

```
agent.run                         (根/或接上游 traceparent)
├─ agent.turn                     (turn.index)
│  ├─ gen_ai.chat                 (provider/model/stream)
│  │  ├─ http.client              (method/status/retry.attempt)
│  │  └─ agent.llm.first_token    (event，或 attribute ttft_ms)
│  ├─ tool.call                   (tool.name/call.id，并行时多个兄弟)
│  │  ├─ vfs.op                    (op/path/bytes/from/to)
│  │  ├─ plugin.exec              (plugin.id/kind)
│  │  └─ sandbox.exec             (runtime/exit_code)
│  └─ agent.compaction            (reason/before/after tokens)
└─ agent.shutdown                 (inflight/duration，可选)
```

### 6.2 Span 与属性

| Span | 位置 | 关键属性 | 说明 |
|------|------|----------|------|
| `agent.request` | `Agent::call` / `AgentService::run` / `run_stream` | `agent.session_id`、`agent.input.messages`、`agent.tools.count`、`gen_ai.request.model`、`gen_ai.provider.name` | 请求边界；流式接口在 spawn 前创建并 `.instrument` |
| `agent.run` | `runtime/src/agent.rs::Agent::run` | `gen_ai.operation.name=invoke_agent`、`agent.name=tower-agent`、`gen_ai.request.model`、`gen_ai.provider.name`、`agent.run.mode`、`agent.stop_reason`、`agent.cancelled` | 一次 `Agent::run` 一个；使用当前上下文作为 parent |
| `agent.turn` | `runtime/src/agent_loop.rs::run_loop` 每轮 | `agent.turn.index`、`agent.tool_calls.count`、`agent.stop_reason` | 放在 turn 循环体内，`skip_all` 避免 Debug 整个 context |
| `gen_ai.chat` | `agent_loop.rs::stream_assistant_response` / `consume_response` | `gen_ai.provider.name`、`gen_ai.request.model`、`gen_ai.request.stream=true`、`gen_ai.request.max_tokens`、`gen_ai.request.temperature`、`gen_ai.usage.*`、`gen_ai.response.finish_reasons`、`agent.llm.ttft_ms`、`gen_ai.prompt`（仅 content capture） | usage 在终态事件后 `record`；错误写 `error.type` |
| `http.client` | 新增 `TraceTransport`，包在 `ReqwestTransport` 外层 | `http.request.method`、`url.full`（去掉 query）、`http.response.status_code`、`http.resend_count`、`error.type` | 在 `provider::layers` 同层实现；重试层内的每次 attempt 是子 span |
| `tool.call` | `agent_loop.rs::execute_prepared`（覆盖实际工具执行） | `gen_ai.tool.name`、`gen_ai.tool.call.id`、`tool.args.json`（仅 content capture）、`tool.result.blocks`、`tool.result.text`（仅 content capture）、`tool.is_error`、`tool.execution.mode` | 默认不记录原始参数；`--otel-content` 开启时参数/结果截断到 4KB |
| `vfs.op` | `vfs/src/workspace.rs` 的 `#[tracing::instrument]` | `vfs.op`、`vfs.path`、`vfs.bytes`、`vfs.range.*`、`vfs.from`、`vfs.to`、`vfs.recursive`、`vfs.offset`、`vfs.len` | debug 级 span；覆盖 read/write/stat/list/remove/rename/copy/mkdir/symlink 等 |
| `plugin.exec` | `plugin-host/src/host.rs::dispatch` | `plugin.id`、`plugin.call`、`status` | 动态插件加载/卸载用 event |
| `mcp.tool.call` | `tower-agent-plugin-mcp::McpToolService::call` | `mcp.server`、`mcp.tool`、`gen_ai.tool.name`、`gen_ai.tool.call.id` | 远端 MCP 工具调用；子 span `mcp.rpc` |
| `mcp.rpc` | `tower-agent-observability::McpTraceTransport::send` | `mcp.method` | 每条 MCP 请求/通知；注入 `params._meta` |
| `sandbox.exec` | `sandbox` WASI runner、rquickjs/monty codemode host | `sandbox.runtime`、`sandbox.program`、`sandbox.exit_code`、`sandbox.setup` | 不记录脚本内容；trace context 通过 env / WIT 传入 guest |
| `agent.compaction` | `runtime/src/agent_loop.rs` 压缩调用 | `compaction.reason`、`compaction.before_tokens`、`compaction.after_tokens` | 压缩本身会调 LLM，子 span 自然嵌套 |
| `agent.shutdown` | `runtime/src/shutdown.rs` | `shutdown.inflight`、`shutdown.duration`、`shutdown.forced` | 现有 info 日志升级为 span + event |

### 6.3 语义约定

- 优先使用 OTel GenAI semantic conventions，字段名集中放在 `semconv` 模块，避免各 crate
  字符串漂移。
- 错误统一：
  - span status = `Error`；
  - `error.type` 用稳定的错误枚举字符串（如 `provider_timeout`、`tool_not_found`）；
  - 不把完整错误消息作为 span name，只作为 event 或 `exception.message`（脱敏）。
- 取消：`agent.run` 记录 `agent.cancelled=true`，不当作异常栈。
- 不使用 session id、user id、路径、tool call id 作为 metric label；它们只进 trace
  attribute，避免高基数。

## 7. Metrics

首期只做粗粒度、低基数指标，全部通过 OTel Meter 异步聚合；逐 token/tool 更新不进指标。

| 指标 | 类型 | 单位 | 标签 |
|------|------|------|------|
| `agent_runs` | Counter | `{run}` | `agent.status`（ok/error/cancelled） |
| `agent_run_duration` | Histogram | `s` | `agent.status` |
| `agent_turns` | Counter | `{turn}` | — |
| `agent_llm_requests` | Counter | `{request}` | `gen_ai.provider.name`、`gen_ai.request.model`、`status` |
| `agent_llm_duration` | Histogram | `s` | provider/model |
| `agent_llm_ttft` | Histogram | `s` | provider/model |
| `gen_ai_client_token_usage` | Histogram | `{token}` | `gen_ai.token.type`（input/output/cache_read/cache_write） |
| `agent_tool_calls` | Counter | `{call}` | `gen_ai.tool.name`、`status` |
| `agent_tool_duration` | Histogram | `s` | `gen_ai.tool.name` |
| `agent_pool_inflight` | UpDownCounter | `{request}` | — |
| `agent_pool_queued` | UpDownCounter | `{request}` | — |
| `agent_vfs_bytes` | Counter | `By` | `op`（read/write） |
| `agent_plugin_calls` | Counter | `{call}` | `plugin.kind`、`status` |
| `agent_sandbox_duration` | Histogram | `s` | `sandbox.runtime` |
| `agent_telemetry_dropped` | Counter | `{span}` | `reason`（队列满） |

Histogram 边界建议：时延 `[0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30, 60]` 秒；
token `[1, 8, 16, 64, 256, 1024, 4096, 16384, 65536]`。

实现上优先用 **Collector 的 span metrics connector** 从 trace 派生指标；应用侧只保留
`agent_pool_*`、`agent_telemetry_dropped` 等 trace 无法表达的指标。这样可以在高负载时
只采样 trace、仍得到全量指标，避免 SDK 双写。

## 8. 日志方案

### 8.1 库代码

- 所有库 crate 统一使用 `tracing`，禁止新增 `println!/eprintln!` 作为诊断输出。
- 分级：
  - `error`：无法恢复的初始化/导出失败；
  - `warn`：降级、配额、重试耗尽、插件加载失败；
  - `info`：run 开始/结束、插件加载/卸载、shutdown、storage 选择；
  - `debug`：工具、VFS、provider 请求、pool 排队；
  - `trace`：逐 chunk、插件内部细节；VFS 操作使用 debug span。
- 现有 `eprintln!` 迁移：
  - `plugin-host/src/host.rs` → `tracing::warn!/debug!`；
  - `plugin-sdk/src/jit_host.rs`、`plugin-rquickjs/src/lib.rs` → `tracing`；
  - CLI 中“给用户看的”输出保留 stdout/stderr，诊断日志改 `tracing`。
- 对第三方 `log` 记录启用 `tracing-log` 桥接。
- 初始化只在宿主（CLI / axum 示例）做，库 crate 不调用 `init()`。

### 8.2 输出目标

- 普通模式：`stderr`，`text` 或 `json`，受 `RUST_LOG` 控制。
- TUI 模式：默认写滚动文件（`tracing-appender`），绝不写 stderr；错误通过 UI 事件展示。
- 守护/服务模式：JSON 到 stdout 或文件，便于采集。
- OTLP logs 默认关闭；需要时通过 `otlp-logs` + `--log-otlp` 开启，并限制 level ≥ info。
- 日志字段与 trace 关联：subscriber 自动带 `trace_id`/`span_id`；没有 trace 时留空。

## 9. 性能设计（重点）

1. **默认零遥测开销**
   - feature 关闭：不链接 OTel SDK，不启动 batch 线程/定时器，不初始化 subscriber。
   - 引擎 crate 的 `tracing` 事件只在有 subscriber 时生成 span；无 subscriber 时仅做静态
     level 检查。
2. **不观测逐 token 事件**
   - `MessageUpdate` 每个 chunk 都克隆 partial message，已经足够重；遥测不订阅它。
   - `gen_ai.chat` 用终态 usage/stop reason，TTFT 用首次 chunk 的瞬时记录，不建子 span。
3. **span 字段惰性记录**
   - 用 `tracing::field::Empty` 建 span，结束时 `Span::record` 填 usage/status；
   - 不在创建时 `format!`/`serde_json::to_string`；
   - `#[instrument(skip_all, fields(...))]`，避免 `Debug` 大对象；
   - 昂贵属性用 `if tracing::enabled!(Level::DEBUG)` 守卫。
4. **采样**
   - 默认 `ParentBased(TraceIdRatio)`，服务端 1%–10%，CLI 本地可 100%；
   - 深度/属性数限制：`SpanLimits`（如 128 attributes、32 events、1KB/属性）；
   - 采样决策在 trace 根，子 span 不重复随机；Collector 可做 tail sampling。
5. **异步批量导出**
   - `BatchSpanProcessor`（默认 queue 2048、batch 512、5s 超时），禁止 `SimpleSpanProcessor`；
   - metrics 用 PeriodicReader（10s）；
   - 队列满时丢弃并 `agent.telemetry.dropped++`，不阻塞请求。
6. **避免同步 I/O / 锁**
   - 请求路径不写文件、不 flush、不 `block_on`；
   - instrument 缓存用 `OnceLock`，metrics instrument 初始化一次；
   - 不在 span 里持有 `MutexGuard` 跨 await。
7. **控制基数与体积**
   - span name 只用静态名（`gen_ai.chat`），动态值进 attribute；
   - 工具名是受控集合；provider/model 受控；session/user/path 不进 metrics；
   - 内容采集单独 feature，默认只记长度/哈希。
8. **编译期成本隔离**
   - OTel 依赖只进 `tower-agent-observability`，`cargo tree` 在 feature 关闭时不应出现
     `opentelemetry*`；
   - 可选 release 配置 `tracing` 的 `release_max_level_info/debug` 降低体积与分支。
9. **基准与预算**
   - 用 criterion 比较 feature off / on（0% 采样）/ on（10% 采样）：
     - feature off：目标 < 1% 吞吐/时延回归；
     - feature on 10% 采样：目标 p99 < 3% 回归，无同步阻塞；
   - 记录每 run 的分配次数，确认没有为 span 克隆消息内容。

## 10. 代码落点清单

### 10.1 新增

- `crates/tower-agent-observability/`：配置、init/shutdown、subscriber、OTLP、metrics、
  `TraceTransport`、semconv、测试 exporter。
- `docs/observability.md`（本文）。
- 示例：`examples/observability/`（本地 OTLP Collector + Jaeger/Tempo compose）。

### 10.2 修改

| 文件 | 改动 |
|------|------|
| `Cargo.toml` | 增加 tracing/OTel workspace 依赖；`members` 加入新 crate |
| `crates/tower-agent/Cargo.toml` | `observability` feature、可选依赖、门面 re-export |
| `crates/tower-agent-cli/Cargo.toml` | `observability` feature、可选依赖 |
| `crates/tower-agent-cli/src/main.rs` | 参数解析后、创建 runtime 前 `observability::init`；退出前 flush；TUI 日志落文件 |
| `crates/tower-agent-cli/src/args.rs` | 新 CLI 参数 |
| `crates/tower-agent-cli/src/session.rs` | TUI 路径不写 stderr；错误走 UI |
| `crates/tower-agent-cli/src/stack.rs` | 无需额外 layer；span 在 runtime 的 `Agent`/`AgentService` 内生成 |
| `crates/tower-agent-runtime/src/agent.rs` | `Agent::run` 根 span；`run_stream` 的 spawned task 用 `.instrument(span)` |
| `crates/tower-agent-runtime/src/service.rs` | `AgentService/AgentStreamService/AgentPool` 的 pool 等待、inflight/queued 指标；跨 spawn 传递 span |
| `crates/tower-agent-runtime/src/agent_loop.rs` | turn span、LLM span、TTFT、compaction span、工具批次属性 |
| `crates/tower-agent-runtime/src/shutdown.rs` | shutdown span + 指标；保留现有 info 日志 |
| `crates/tower-agent-provider/src/provider/layers.rs` | 新增 `TraceTransport`（或放 observability crate，实现 `HttpTransport`） |
| `crates/tower-agent-plugin-providers/src/lib.rs` | 在 `ReqwestTransport` 与 `RetryTransport` 之间插入可选 `TraceTransport` |
| `crates/tower-agent-core/src/service.rs` | 首期不改 `AgentRequest`；请求上游上下文由宿主 span 承载。后续如需要，再评估 `trace_context` 字段 |
| `crates/tower-agent-vfs/src/workspace.rs` | 关键操作加 `vfs.op` debug span（`#[tracing::instrument]`）；保留读写字节 metrics |
| `crates/tower-agent-plugin-host/src/host.rs` | `exec`/`host_tool_call` span；`eprintln!` → tracing |
| `crates/tower-agent-plugin-sdk/src/jit_host.rs` | `eprintln!` → tracing |
| `crates/tower-agent-plugin-rquickjs/src/lib.rs` | `eprintln!` → tracing |
| `crates/tower-agent-sandbox/src/*` | wasm 执行 span；与 codemode 解释器衔接 |
| `crates/tower-agent-storage/src/*` | 初始化/错误日志；高频 KV 操作只 metrics |
| `crates/tower-agent-tui/*` | 不在 stderr 输出日志；通过 UI 事件呈现错误 |

### 10.3 关键实现细节

- **跨 `tokio::spawn` 的上下文**：`AgentService::run_stream` 会 spawn 生产者和 watcher。
  必须在 spawn 前捕获 `tracing::Span::current()`，对 spawned future 使用
  `.instrument(span)`；否则 trace 断裂。
- **流式响应的 span 生命周期**：`run_stream` 返回的 `AgentEventStream` 是异步消费的，
  root span 应跟随生产者任务结束；若消费者提前 drop，`CancelOnDrop` 取消后 span 记录
  `agent.cancelled=true`。
- **Provider 重试**：`RetryTransport` 内部的 attempt 循环需要 `http.client` 子 span；
  可在 `RetryTransport` 内计数并记录 `http.resend_count`，或把 `TraceTransport` 包在
  `RetryTransport` 外层只记录最终结果，再用 event 记录每次重试。推荐前者，但只记
  状态码与耗时，不记录请求体。
- **trace context 注入**：`HttpHeaders` 是普通 map；`TraceTransport` 在发送前用
  `opentelemetry::global::get_text_map_propagator(|p| p.inject_context(...))` 注入
  `traceparent`/`tracestate`/`baggage`。注意不要覆盖用户显式设置的同名头（或明确以
  遥测为准并文档说明）。
- **TUI**：`tracing_subscriber::fmt` 的 writer 选择文件；`--log-file` 默认放在
  `dirs::state_dir()/tower-agent/logs/`，按天滚动并保留 N 天。
- **错误处理**：导出失败只 `warn!` 一次并计数，不在请求路径重试；CLI 启动时如果
  endpoint 不可达，不应阻止 agent 启动（除非显式 `--otel-required`）。

## 11. 采样与配置策略

| 场景 | 建议 |
|------|------|
| 本地 CLI/TUI 调试 | `--otel-sampling 1.0`，trace 全采；日志 text 到文件 |
| 单机服务 | 1%–10% head sampling；metrics 全量；Collector tail sampling 保留错误/慢请求 |
| 多租户服务 | 按 tenant/workspace 维度做 tail sampling；不要把 tenant id 放进 metric label，放 resource/span |
| 生产排障 | 动态提高采样率（通过 Collector 或重启配置）；避免请求路径动态改全局采样器 |
| 敏感环境 | 关闭 `content-capture`；日志脱敏；OTLP 走内网 TLS，headers 从 secret 注入 |

配置优先级：CLI 参数 > 环境变量 > 配置文件 > 默认值。

## 12. 分阶段落地

### Phase 0：统一日志与骨架（1–2 天）

- 新增 `tower-agent-observability` crate 与 feature 占位；不接 OTLP。
- CLI 初始化 `tracing-subscriber`（EnvFilter + fmt/file），TUI 写文件。
- 清理库内 `eprintln!`，补 `tracing` 依赖到缺失 crate。
- 验收：`--log-file` 可用；TUI 不被日志破坏；`cargo tree -e features` 在 feature off 时无 OTel。

### Phase 1：Trace（3–5 天）

- 实现 `agent.run` / `agent.turn` / `gen_ai.chat` / `http.client` / `tool.call`。
- 接 OTLP trace，BatchSpanProcessor，resource，parent-based sampler。
- 记录 usage、stop reason、TTFT、错误/取消。
- 验收：一次 run 在 Jaeger/Tempo 中看到完整树；失败请求带 `error.type`；
  并行工具是兄弟 span。

### Phase 2：Metrics + Logs（3–5 天）

- 实现第 7 节指标；pool inflight/queued；telemetry dropped。
- OTLP logs 可选；日志与 trace 关联。
- 本地 compose 示例 + 基础 dashboard/告警建议。
- 验收：token/时延/错误面板可用；高负载下导出不阻塞。

## 12.1 MCP 与 WASM guest 传播

### MCP

`tower-agent-observability` 的 `mcp` feature 提供 `McpTraceTransport<T>`，在
`tower-agent-plugin-mcp` 的 feature `observability`（由 facade 的 `observability` 自动
开启）下包装 stdio / Streamable HTTP transport：

- 每条带 `method` 的 JSON-RPC 消息，把 W3C 字段写入 `params._meta`：
  `_meta.traceparent`、`_meta.tracestate`、`_meta.baggage`；
- 不改写响应、错误和已有 `_meta` 的其它字段；
- 每个请求/通知生成 `mcp.rpc` span（`mcp.method`）；
- 远端 MCP server 只需按 MCP trace-context 约定读取 `_meta`，无需改传输层。

`params._meta` 对 stdio 和 HTTP 都适用；HTTP 传输本身的自定义 header 是连接级配置，
不适合承载逐请求变化的 `traceparent`，因此这里选择协议级传播。

### WASM guest

- **WASI 命令组件**（`tower-agent-sandbox` 的 `VfsCommandSandbox`）在构建 `WasiCtx` 时
  注入 `TRACEPARENT` / `TRACESTATE` / `BAGGAGE` 环境变量；guest 可直接读取并创建子 span。
- **rquickjs codemode**：`run-opts.trace-context` 携带 JSON；guest 以
  `globalThis.otel = { traceparent, tracestate?, baggage? }` 暴露给脚本。
- **monty codemode**：`start(source, trace-context)` 携带同一 JSON；guest 注入 Python
  全局变量 `OTEL_TRACEPARENT` / `OTEL_TRACESTATE` / `OTEL_BAGGAGE`。
- 宿主侧为每次脚本执行生成 `sandbox.exec` span（`sandbox.runtime` =
  `rquickjs` / `monty` / `wasi`），guest 内部的 span 应以上述 context 作为 parent。
- 未开启可观测性时，这些字段为空，guest 仍能正常运行。

示例：

```js
// rquickjs
console.log(otel.traceparent);
```

```python
# monty
print(OTEL_TRACEPARENT)
```

### Phase 3：传播与深层边界（按需）

- 已提供 `extract_context` / `inject_current_context`；provider HTTP 已自动注入 `traceparent`。
- MCP transport 已把 context 写入 `params._meta`；WASM guest 通过 env / WIT 拿到 context。
- 插件 host、MCP、sandbox、codemode、VFS 已有 span；VFS 另保留字节 metrics。
- 后续：axum/协议层入口主动 extract、guest 内自动创建 span（需 guest 侧 OTel）、
  Collector tail sampling / span metrics connector / 成本归集。
- 验收：HTTP → agent → provider/MCP 全链路同一 trace；WASM 执行有独立子 span 且 guest 能读到 parent。

## 13. 测试与 CI

- 单元测试用 `tracing-subscriber` 的 test writer 或自定义 layer 断言 span 名/字段；
  或 `opentelemetry_sdk` 的 in-memory exporter（放 `tower-agent-observability/testing`）。
- 覆盖：
  - 成功 run 的 span 层级与 usage；
  - provider 错误/超时；
  - 工具错误、未知工具、并行工具；
  - 取消/停机；
  - feature off 时无 OTel 依赖、无后台线程。
- CI 增加：
  - `cargo check -p tower-agent --no-default-features`
  - `cargo check -p tower-agent --features observability`
  - `cargo test -p tower-agent-observability`
  - `cargo tree -p tower-agent --no-default-features | grep opentelemetry` 必须为空。
- 基准：`benches/observability.rs`，比较 off / on / 采样；阈值写入 CI（或仅报告）。

## 14. 风险与对策

| 风险 | 对策 |
|------|------|
| OTel 依赖体积/编译时间 | 隔离到新 crate + feature；默认不编译 |
| OTel crate 版本频繁变动 | 锁定兼容版本；semconv 常量集中；隔离适配层 |
| 高基数导致后端爆炸 | 动态值只进 trace；metrics label 限制；采样 |
| 敏感信息泄漏 | 默认不采集内容；`content-capture` 显式开启；日志脱敏与截断 |
| TUI 被日志污染 | TUI 模式强制写文件；错误走 UI 事件 |
| 导出阻塞请求 | batch + bounded queue + 丢弃计数；请求路径无 flush |
| 跨 spawn/流式上下文丢失 | 统一 `.instrument(span)`；为 stream 生命周期显式管理 span |
| 重复采集 | trace 为主，metrics 尽量由 Collector span metrics 派生；日志只保留关键事件 |
| 多宿主重复初始化 | 库不 init；`init` 幂等或返回 `AlreadyInitialized`；测试用独立 provider |

## 15. 验收标准

1. `--features observability` + OTLP endpoint 启动后，一次 agent run 在 Collector 中
   呈现完整 trace：`agent.run > agent.turn > gen_ai.chat > http.client` 与
   `tool.call`，带 provider/model、usage、status。
2. 默认构建（feature off）不出现 `opentelemetry*` 依赖，不启动遥测线程；
   agent loop 基准回归 < 1%。
3. 开启后 10% 采样，p99 回归 < 3%，无同步导出/文件 I/O 阻塞。
4. 库代码不再新增 `eprintln!`；TUI 模式日志只写文件；错误可在日志中关联到 trace_id。
5. 所有 span 名为静态字符串；session/path/tool call id 不出现在 metric label。
6. 停机时在超时内 flush 完成；导出失败不阻止进程退出。
