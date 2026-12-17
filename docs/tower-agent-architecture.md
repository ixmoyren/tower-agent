# tower-agent 架构与演进

> 状态：当前架构与后续演进方向。
> 目标：`tower-agent` 是独立的 tower-native 通用 agent，定位类似 `tower-mcp` / `tower-llm`，可被 axum / tonic / cli / web 等宿主集成。pi-agent 只作为 agent 能力模型的参考，不是兼容性目标。
> 关联：[`design.md`](./design.md)、[`architecture-division.md`](./architecture-division.md)、[`plugins.md`](./plugins.md)。

## 1. 已确认决策

1. **TUI 做成插件**；宿主入口可以是 axum / tonic / cli / web。
2. **脚本与热重载运行时使用 wasmtime 沙箱**：monty（Python 子集）与 rquickjs（JavaScript）都编译为
   wasm 组件，资源超限和 trap 被隔离为脚本失败。
3. **仓库与 crate 统一使用 `tower-agent` 前缀**，对外发布 facade `tower-agent`。
4. **core 只放契约**：`tower-agent-core` 承载 `AgentRequest` / `AgentResponse` /
   `AgentEventStream` / 工具边界 / Layer 扩展点 / 错误。
5. **无状态 / 池化 / 流式并存**：有状态 `Agent`、无状态 `AgentService`、流式
   `AgentStreamService` 与信号量背压的 `AgentPool` 共享 core 契约。
6. **CLI 以 Service / Layer 组合**：provider 中间件与 runtime 通过 `ServiceBuilder` 装配。
7. **静态插件以 Layer 表达中间件**，同时可贡献工具、Provider、Hook、UI、存储等能力。
8. **响应形态两种都要**：非流式 `AgentResponse`（流式的 fold）与流式 `AgentEventStream`。
9. **MCP server、axum / tonic 适配**仍作为后续宿主层工作。

## 2. 当前 crate 布局

```text
tower-agent/                      facade + HostPlugins 装配器（可选导出 ui/mcp/observability 等）
├─ 契约与运行时
│  ├─ tower-agent-core/            AgentRequest/Response、事件、工具边界、Layer 扩展点、错误
│  ├─ tower-agent-runtime/         有状态 Agent、编排循环、队列/事件总线、无状态/流式/池化 Service、压缩、优雅停机
│  ├─ tower-agent-provider/        Provider 协议：消息/模型/请求/事件、Stream Service、Models、HTTP/SSE、插件契约
├─ 资源与沙箱
│  ├─ tower-agent-vfs/             工作区 VFS：路径、挂载、StdFs/OpenDAL 后端、配额、审计、锁、执行根、materializer
│  ├─ tower-agent-sandbox/         WASI VFS（wasi）、wasmtime 引擎/实例池（wasmtime）、命令宿主 ToolHost
│  └─ tower-agent-command/         VFS 之上的命令面（58 个 coreutils 风格命令，argv → 字节流 + 退出码）
├─ 插件体系
│  ├─ tower-agent-plugin/          通用插件宿主：注册表、解析、生命周期、HostApi、权限、动态 ABI
│  ├─ tower-agent-plugin-host/     宿主能力中心：注册表 + 工具目录 + UI + exec + 权限 + Hook + 动态插件桥 + VFS 能力路由
│  └─ tower-agent-plugin-sdk/      插件作者 SDK：静态/动态声明、HostApi、tool/hook；可选 provider/storage/codemode/jit/wasmtime/vfs/command
├─ 内置扩展实现
│  ├─ tower-agent-plugin-tools/    七个静态工具插件（read/edit/write/grep/find/ls/command）
│  ├─ tower-agent-plugin-providers/ 内置 provider 插件与 OpenAI 兼容 / sidecar / 动态 provider
│  ├─ tower-agent-plugin-mcp/      MCP client 静态插件
│  ├─ tower-agent-plugin-skill/    Skill / AGENT.md（本地 / storage，动态加载卸载）
│  ├─ tower-agent-plugin-shell/    动态 cdylib shell 插件（bashkit + WorkspaceFs）
│  ├─ tower-agent-plugin-monty/    monty Python 子集 codemode + JIT
│  ├─ tower-agent-plugin-rquickjs/ rquickjs JavaScript codemode + JIT
│  ├─ tower-agent-plugin-turso/    默认 Turso 存储后端
│  ├─ tower-agent-plugin-ui/       前端无关 UI 归约、会话视图与斜杠命令
│  └─ tower-agent-storage/         命名空间 KV 核心与业务存储适配器（不依赖 plugin）
├─ 可选横切能力
│  └─ tower-agent-observability/   结构化日志、OTLP trace/metrics/logs、W3C 传播
└─ 前端与应用
   ├─ tower-agent-tui/             ratatui / termina 渲染、编辑器与终端事件循环
   └─ tower-agent-cli/             CLI 宿主（二进制名 `tower-agent`）
```

规划中的宿主适配（不属于当前 workspace）：`tower-agent-axum`、`tower-agent-tonic`。

## 3. 分层与 tower 映射

| 概念 | tower / Rust 落点 | 说明 |
|---|---|---|
| Agent（无状态） | `Service<AgentRequest, Response = AgentResponse>` | 请求携带完整上下文；可选 `SessionStore` |
| Agent（流式） | `Service<AgentRequest, Response = AgentEventStream>` | SSE / TUI 消费 `BoxStream<AgentEvent>` |
| Agent（有状态） | `Agent` + `AgentService` / `AgentPool` | CLI/TUI 会话持 transcript、队列与事件 |
| Provider 调用 | `Service<StreamRequest, Response = AssistantEventStream>` | `Service::Error` 只表示建立流前失败 |
| 工具执行 | `Service<ToolCallRequest, Response = ToolResultStream>` | 每个工具同时可组合为 `tower::Layer` |
| 生命周期钩子 | `BeforeToolCallLayer` / `AfterToolResultLayer` | 可改写/拦截工具调用与结果 |
| 静态插件 | 一组 Layer + 工具/能力 | `agent_layers()` / `tool_layers()` / `event_handlers()` |
| 动态插件 | stabby `cdylib` ABI | `libloading` 加载，可卸载，in-flight 记账 |
| JIT 插件 | wasmtime 内脚本 | monty / rquickjs；注册进同一 `PluginRegistry` |
| 事件流 | 逐订阅者 `mpsc` + `Stream` | push、多订阅、背压；不进通用中间件 |

## 4. 关键设计

### 4.1 core 契约

`tower-agent-core` 只放类型与 trait：`AgentRequest` / `AgentResponse` / `AgentEventStream`、
消息与事件（`AgentMessage` / `AgentEvent`）、工具边界（`AgentTool` / `ToolCallRequest` /
`ToolResultStream` / `AgentToolResult`）、Layer 扩展点、`BoxAgentService` / `AgentServiceExt`、
错误/取消、`ToolRegistration` 与 `SessionStore`。不依赖 runtime / plugin / 前端。

### 4.2 运行时与会话

- `Agent` 是有状态运行时：持 transcript、事件订阅、steer / follow-up 队列、压缩器与钩子。
- `AgentService` 每次用请求里的 `messages`（或 `SessionStore` 中的 transcript）创建全新 Agent；
  `AgentStreamService` 返回事件流；`AgentPool` 用信号量限制并发并在 `poll_ready` 背压。
- 优雅停机由 `ShutdownCoordinator` 统一：拒绝新请求、排空、超时强制取消、按顺序运行资源
  Hook、输出 `ShutdownReport`；`AgentService` / `AgentStreamService` / `AgentPool` 均已接入。
- 上下文压缩由 `Compactor` 在模型请求前自动触发；provider 溢出或长度截断时压缩一次后重试；
  `CompactionHook` 提供 `before` / `after` / `failed`；压缩状态可持久化并随会话恢复。

### 4.3 CLI 以 Service / Layer 组合

`tower-agent-cli` 的 `stack::assemble` 用 `ServiceBuilder` + `ConcurrencyLimitLayer` 把运行时
装配成类型擦除的 `BoxAgentService`（单写者串行 turn），控制面抽为 `AgentControl` /
`BoxAgentControl`（订阅、状态、切换模型/工具/流、取消、重置）。`Session` 不直接持具体
`Agent` 类型。provider 栈由 `provider` 模块装配 `TraceTransport`（可选）→ `RetryTransport` →
`ReqwestTransport` 加 `TimeoutService`。

### 4.4 UI 后端与 TUI 分离

- `tower-agent-plugin-ui` 是前端无关会话后端：归约 `AgentEvent`、维护 `UiModel`、执行斜杠命令，
  输出 `submit` / `handled` / `quit` 动作；GUI / axum 可直接持有 `AgentUi` 或序列化快照。
- `tower-agent-tui` 只负责 ratatui / termina 渲染、编辑器与事件循环；它依赖 plugin-ui，不被
  facade 默认依赖。
- 入口适配器：`tower-agent-cli`（现有）；axum / tonic / web 为后续。

### 4.5 插件体系

- 通用机制在 `tower-agent-plugin`：能力/依赖/版本收敛、静态 < 动态 < JIT 覆盖、`protected`
  不可遮蔽、生命周期/in-flight、`HostApi` / `PluginAccess`、动态 ABI 与加载。
- `tower-agent-plugin-host` 是宿主侧聚合：`Host` 持注册表、工具目录、UI 状态、exec 路由、
  权限/Hook、VFS 作用域句柄、插件 KV 与动态插件桥。
- `tower-agent-plugin-sdk` 是插件作者唯一直接依赖的 API，按 feature 提供 `provider` / `storage`
  / `codemode` / `jit` / `wasmtime` / `vfs` / `command` / `dynamic`。
- 插件实现 crate 只能依赖 SDK，不得直接依赖 `tower-agent-plugin`、facade、CLI 或 VFS/command；
  命令能力经 SDK 的 `vfs` / `command` feature 获取。
- 静态插件贡献工具与三层扩展（agent layer / tool layer / event handler）；动态插件与 JIT 插件
  经宿主中介调用其他能力。

### 4.6 codemode / JIT

- monty 与 rquickjs 都实现 `CodemodeExecutor` 与 `JitRuntime`，共享 `ScriptLanguage`、
  `ScriptPermissions`、`CapabilitySurface`、`PromptBuilder`、`ScriptStore` 与 `JitHost`。
- 执行隔离由 wasmtime 提供；`exec` 命令层只有 `tower-agent-command` 一份实现，经 `Workspace`
  访问文件；`wasm/coreutils-wasm` 仅用于 WASI VFS 端到端测试。
- JIT 插件以 `PluginKind::Jit` 进入同一注册表；作者工具 `jit_write` / `jit_reload` / `jit_list`
  / `jit_remove` / `jit_persist` / `jit_discard` 由受保护的地基插件提供。
- 详见 [`codemode.md`](./codemode.md) 与 [`extension-limits.md`](./extension-limits.md)。

### 4.7 存储与 VFS

- `tower-agent-vfs` 是叶子 crate：`VfsPath` / `MountTable` / `Workspace` / `Backend`
  （StdFs、OpenDAL）/ 配额 / 审计 / 锁 / 执行根 / materializer。
- `tower-agent-storage` 提供通用命名空间 KV 与 config / provider / session / history / memory
  适配器；`StorageManager` 强制单活跃后端；`tower-agent-plugin-turso` 是默认后端。
- `tower-agent-sandbox` 在 VFS 之上提供 WASI filesystem、wasmtime 沙箱和命令宿主 `ToolHost`。

### 4.8 transcript 与无状态语义

transcript 是按顺序发给模型的全部消息（system + user + assistant + tool result）。当前实现：

- 有状态 `Agent` / CLI 会话持 transcript，`MessageStart/Update/End` 折入消息列表；
- `AgentService` 请求带完整 `messages`（或 `SessionStore` 中按 `session_id` 取）；
- CLI 将 transcript 持久化到 `SessionStore` / `HistoryStore`，按项目（`metadata.cwd`）过滤，
  支持 `--continue` / `--session` / `--no-session`；
- 压缩状态存于 `session.metadata.compaction`，续接时用 `Compactor::restore` 恢复。

## 5. 当前状态与后续

已完成：core/runtime/provider/plugin-sdk/tools/VFS/sandbox/storage/codemode（monty + rquickjs）/
UI-TUI 分离/MCP client/优雅停机/可选可观测性/CLI 会话与存储管理。

后续重点（详见 [`roadmap.md`](./roadmap.md)）：

- Runtime 事件面扩展（当前只有 10 个纯通知事件，脚本 Hook 仅 `tool_call` / `tool_result`）；
- 会话树 → `/resume` / `/fork` / 分支摘要；
- SDK 扩展点补齐（斜杠命令交互、UI 确认框、会话控制、资源发现、virtual model）；
- axum / tonic 宿主适配与 MCP server；
- 更多 provider、压测与 CI 增强。

## 6. 依赖方向与检查

```text
core ← runtime ← assembly/facade ← CLI/TUI
core ← provider ← runtime / plugin-providers
plugin ← plugin-sdk ← 插件实现
plugin + core ← plugin-host ← assembly/facade
vfs（独立叶子，不依赖 runtime/provider/plugin）
vfs/command ← sandbox
storage（独立，不依赖 plugin；StoragePlugin 留 SDK）
observability（可选横切，引擎 crate 只依赖 tracing）
frontends(cli/tui) ← facade/assembly
```

禁止：provider 依赖 runtime；vfs 依赖 plugin；插件实现直接依赖 facade/CLI/VFS/command；
plugin-sdk 依赖具体解释器。规则由 `cargo xtask check-deps` 在 CI 中检查
（依赖图无环、插件依赖方向、VFS 叶子、CLI 直接依赖白名单）。
