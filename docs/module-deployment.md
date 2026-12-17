# 模块独立部署与进程间通信（规划）

> 状态：**规划中，暂缓实施**（2026-12）。当前实现仍全部是进程内调用；默认行为保持不变。
> 暂缓原因：axum / 云端宿主尚未实现，CLI 功能尚未完善，模块拆分、动态切换和状态迁移复杂度高。
> 等宿主层和 CLI 成熟后再分阶段落地。本文记录已经达成的设计决策，不代表当前已实现的能力。

关联：[`tower-agent-architecture.md`](./tower-agent-architecture.md)、[`architecture-division.md`](./architecture-division.md)、
[`graceful-shutdown.md`](./graceful-shutdown.md)、[`storage.md`](./storage.md)、[`vfs.md`](./vfs.md)、
[`roadmap.md`](./roadmap.md)。

---

## 1. 目标与非目标

### 目标

- **默认进程内访问**：不配置任何远程模块时，保持当前零序列化、零网络开销的行为。
- 允许把部分模块部署为独立进程/容器，通过进程间通信访问：
  - `local`：进程内实现（默认）；
  - `child`：本机子进程（UDS / stdio）；
  - `remote`：跨主机服务（tonic/gRPC + TLS）。
- 编译期按需引入远程能力，避免默认构建引入 tonic、xDS 等依赖。
- 启动期配置选择各模块模式。
- 在满足状态约束的前提下，运行期可在线切换模块 backend：先建新 backend、健康检查、排空旧调用、原子切换、失败回滚。
- 远程服务发现可选支持 xDS proxyless，但封装在 Resolver 之后，不作为唯一发现方式。

### 非目标

- 不要求把所有 crate 都拆成微服务；轻量库、契约 crate、单个工具不单独部署。
- 不透明迁移有状态模块：
  - Storage 不做请求级热切换，必须走快照/校验/迁移流程；
  - Workspace/VFS 不做打开句柄上的透明切换，按 workspace/session 亲和并排空；
  - 正在进行的 Provider/Agent 流不中途切 backend。
- 不为 `local`/`child` 使用 xDS；xDS 只服务 `remote` 模式的服务发现。
- 不兼容 pi 生态：`tower-agent-protocol` 已删除；未来内部 IPC 协议按 tower-agent 自身需求重新设计，不复用 pi 的 RPC envelope。
- 首期不实现动态插件跨进程 ABI；动态 `cdylib` 仍按受信进程内代码对待，后续再评估 worker 化。

---

## 2. 模块部署定义

这里区分“代码 crate”和“部署模块”：部署模块由业务能力、状态归属、伸缩与亲和方式决定，不等同于 crate 数量。

| 部署模块 | 对应 crate | 定义 | 状态归属 | 亲和 / 伸缩 |
|---|---|---|---|---|
| **Agent API Gateway**（未来宿主层，当前没有） | 未来 axum/tonic 宿主 | 云端入口：认证、租户、限流、幂等、协议转换、路由与流式转发 | 无业务状态；连接/限流/路由缓存 | 无状态横向扩展 |
| **Agent Runtime Service** | `tower-agent-runtime` | 执行一次 run / 会话编排：Agent loop、队列、事件订阅、压缩、取消、通知工具/Provider 调用 | 活跃 transcript、steer/follow-up 队列、事件订阅；持久数据在 Session Store | 按 `session_id` 亲和；可共享 Session Store 做副本扩展 |
| **Provider Service** | `tower-agent-provider` + `tower-agent-plugin-providers` | 模型调用网关：统一 `StreamRequest` → `AssistantEventStream`，处理厂商协议、认证、重试、模型目录 | 近无状态；可缓存模型目录/凭据解析结果 | 无状态横向扩展；支持 streaming |
| **Storage Service** | `tower-agent-storage` + `tower-agent-plugin-turso` | 命名空间 KV 存储服务：get/put/delete/list/search/snapshot/flush/migration，承载 config/session/history/memory/script 等命名空间 | 持久 DB、写队列、单活跃 backend/迁移状态 | 有状态单写者/leader 或按租户分片；不做普通 round-robin |
| **Workspace / VFS Service** | `tower-agent-vfs` | 工作区 VFS daemon：挂载表、读写、配额、审计、路径锁、CAS/modify、原子写、materialize | 挂载、配额、审计、路径锁、文件句柄、临时/物化目录 | 按 `workspace_id` / `tenant_id` 一致性哈希或固定实例；每工作区单写者优先 |
| **Tool Executor Service** | `tower-agent-plugin-tools` | 执行内置 Agent 工具（read/edit/write/grep/find/ls/command），JSON 参数 → `ToolResultStream` | 每 workspace 文件修改队列；依赖 Workspace 锁/配额 | 推荐与 Workspace 同进程或同机；独立时按 `workspace_id` 路由 |
| **Sandbox / Execution Service** | `tower-agent-sandbox` + `tower-agent-command` + `tower-agent-plugin-rquickjs` + `tower-agent-plugin-monty` | 执行不可信脚本与命令：wasmtime 引擎/实例池、codemode/JIT、命令集、超时/内存限制、CapabilitySurface 回调 | 引擎缓存、实例池、临时会话根；持久 codemode session 需亲和 | CPU/内存密集，任务级无状态优先，横向扩展；持久 session 做亲和 |
| **Shell Worker** | `tower-agent-plugin-shell` | 持久 bashkit shell 会话执行器；通过 `WorkspaceFs` 访问工作区 VFS | 每 session/workspace 的 shell 变量、别名、cwd 等会话状态 | session/workspace 亲和；可合并进 Sandbox/Execution Worker |
| **MCP Hub Service** | `tower-agent-plugin-mcp` | 聚合多个 MCP server 连接（stdio 子进程 / Streamable HTTP），发现并代理远端工具 | MCP 连接/子进程/session、工具目录缓存 | 按 server/session 亲和；可独立隔离子进程和网络 |
| **Plugin Control Plane / Extension Host** | `tower-agent-plugin` + `tower-agent-plugin-host` + `tower-agent-plugin-sdk` | 插件注册/解析/生命周期、权限、Hook、Host KV、UI 状态、VFS 作用域、动态插件加载 | 清单、解析/遮蔽记录、已加载库句柄、生命周期/in-flight、权限/Hook/Host KV | **建议留在 Agent Runtime 进程内作为控制面**；不按请求网络化 |
| **Dynamic Plugin Worker**（可选） | 动态 `cdylib` 插件 | 在独立 worker 内加载动态库并执行通用插件调用，通过 RPC 回调宿主 | 已加载插件实例及插件内部状态 | 受信代码；多租户下可按租户/插件隔离；首期不做 |
| **UI Session Service**（可选） | `tower-agent-plugin-ui` | 服务端 UI 会话后端：事件归约 `UiModel`、斜杠命令、快照、事件订阅 | 每会话 UiModel/输入/命令状态；transcript 在 Storage | 按 `session_id` 亲和；主要服务 Web/axum 客户端，不是主要减压点 |
| **Frontend** | `tower-agent-cli` + `tower-agent-tui` | CLI/TUI 本地客户端或 Web 客户端；负责输入、渲染和展示 | 本地 UI/编辑器状态 | 不作为远程服务；CLI/TUI 本地运行 |
| **Observability Collector** | 外部 OTel Collector；`tower-agent-observability` 为导出客户端 | 接收 OTLP trace/metrics/logs 并转发后端 | 由外部系统管理 | 标准 OTLP/HTTP 或 gRPC；各进程通过 W3C trace context 关联 |

### 2.1 不建议独立部署的 crate

以下保持 Library / 进程内：

- `tower-agent-core`：纯契约与类型；
- `tower-agent-provider`：Provider 协议库（Provider Service 才是部署单元）；
- `tower-agent-storage`：Storage 契约与适配器（Storage Service 包装后端）；
- `tower-agent-vfs`：VFS 实现库（Workspace Service 包装它）；
- `tower-agent-command`：命令实现库，供 Sandbox/Execution 或 Tool Executor 使用；
- `tower-agent-plugin-sdk`：插件作者 SDK，不是可运行服务；
- `tower-agent`：facade / 装配层；
- `tower-agent-observability`：埋点与导出库；
- `tower-agent-tui`：终端渲染库；
- 其他纯协议/工具库、单个轻量静态插件。

### 2.2 最小云端部署单元（建议）

首期不要把每个模块都拆开，建议部署单元保持如下粒度：

```text
[API Gateway]（未来宿主层）
      │
      ▼
[Agent Runtime + Plugin Host]   ← 控制面：Agent loop / Registry / Hook / 权限 / UI 状态
      │
      ├──▶ [Provider Service]       无状态横向扩展
      ├──▶ [Storage Service]        有状态 leader / shard
      ├──▶ [Workspace Service]      有状态 workspace/tenant 亲和
      ├──▶ [Sandbox Executor]       CPU/内存密集，横向扩展
      ├──▶ [MCP Hub]                按 server/session 亲和
      └──▶ [Shell / UI Session]     可选，按 session/workspace 亲和
```

默认进程内模式保持不变：Agent Runtime + Plugin Host + Tool Executor + Workspace + Shell/MCP 均在当前进程内。

---

## 3. 配置与切换模型

### 3.1 三层控制

| 层级 | 决定什么 | 机制 |
|---|---|---|
| **编译期** | 二进制中是否包含远程/协议实现 | Cargo feature |
| **启动期** | 本次部署各模块走 local / child / remote | 配置文件、环境变量、CLI 参数、worker role |
| **运行期** | 在线切换模块 backend、扩缩远程端点 | 配置热重载 / 管理 API / xDS endpoint 更新 + `Switchable` 排空切换 |

原则：

- 运行时不能启用二进制中未编译的实现；未编译远程能力时只能明确报错。
- 默认构建不开启 `ipc`，不引入 tonic/prost/xDS 依赖。
- 若运行期需要 `local ↔ remote` 切换，两套实现必须同时编入当前二进制。
- 业务代码只面向模块端口 trait，不写 `if local/remote`；由装配层注入实现。

### 3.2 Cargo feature 设计（草案）

```toml
[features]
default = ["local", "dynamic", "codemode", "jit", "mcp", "monty", "rquickjs", "storage-turso"]
local = []

ipc = ["dep:tower-agent-ipc"]
ipc-grpc = ["ipc", "dep:tonic", "dep:prost"]
ipc-server = ["ipc-grpc"]
ipc-xds = ["ipc-grpc", "dep:..."]
```

粒度原则：

- 先粗粒度：`ipc` / `ipc-grpc` / `ipc-server` / `ipc-xds`；
- 不一开始按每个模块拆十几个 feature；
- 需要极小 worker 镜像时，再增加 `remote-provider` / `remote-storage` 等裁剪 feature。

### 3.3 二进制形态

优先采用**单主二进制 + role 子命令**：

```sh
tower-agent serve --role gateway
tower-agent serve --role agent
tower-agent serve --role provider
tower-agent serve --role storage
tower-agent serve --role workspace
tower-agent serve --role sandbox
tower-agent serve --role mcp
```

后续需要更小镜像时，再拆成 `tower-agent-provider` 等独立 binary。`--role` 选择启动哪种 worker 服务端；模块客户端模式由配置决定。

### 3.4 启动期配置（草案，尚未实现）

```toml
# tower-agent.toml
[modules.provider]
mode = "remote"
endpoint = "http://provider:50051"
# 或者：
# discovery = "xds"
# cluster = "tower-agent-provider"

[modules.storage]
mode = "remote"
endpoint = "http://storage:50051"
routing = "leader"

[modules.workspace]
mode = "remote"
endpoint = "http://workspace:50051"
routing = "tenant_hash"

[modules.sandbox]
mode = "child"
socket = "/run/tower-agent/sandbox.sock"

[modules.mcp]
mode = "remote"
discovery = "xds"
cluster = "tower-agent-mcp"

[modules.ui]
mode = "local"
```

三种模式：

- `local`：进程内 `Arc<dyn Port>`；
- `child`：宿主拉起子进程，通过 UDS/stdio 通信，生命周期由 `ShutdownCoordinator` 管理；
- `remote`：连接常驻服务，地址可由静态配置/DNS/K8s/xDS 解析。

环境变量/CLI 覆盖（草案）：

```sh
TOWER_AGENT_PROVIDER_MODE=remote
TOWER_AGENT_PROVIDER_ENDPOINT=http://provider:50051
TOWER_AGENT_MODULES_CONFIG=/etc/tower-agent/modules.toml
tower-agent --module provider=remote
```

启动装配流程：

```text
读取配置
  ↓
对每个模块构造 Port：
  ├─ local  -> LocalImpl
  ├─ child  -> 启动子进程 + health + RemoteClient
  └─ remote -> Resolver/discovery + tonic client + health check
  ↓
写入 ModuleRouter / Switchable
  ↓
Agent Runtime 只依赖 Arc<dyn Port>
```

### 3.5 运行期切换

用 `ModuleRouter` / `Switchable<T>` 管理当前 backend：

```rust
struct ModuleRouter<T: ?Sized> {
    current: ArcSwap<Arc<T>>,
}

impl<T: ?Sized> ModuleRouter<T> {
    fn current(&self) -> Arc<T>;
    async fn switch(&self, target: ModuleTarget) -> Result<(), SwitchError>;
}
```

切换流程：

1. 解析目标 endpoint / 发现端点；
2. 建立连接、协议 handshake、版本校验；
3. 健康检查与预热；
4. 停止向旧 backend 发送新调用；
5. 等待旧 backend 的 in-flight 调用/流结束，超时后强制取消；
6. 原子替换 `current`；
7. 关闭旧 backend；
8. 失败保留旧 backend 并回滚配置。

调用绑定规则：

- 调用开始时 `let backend = router.current()`；整个请求/流都使用同一份 `Arc`；
- 新调用走新 backend，旧流自然完成或按 deadline 取消；
- in-flight 记账复用 `ShutdownCoordinator` / `ShutdownGuard` 的语义；
- 配置写回必须在切换成功后进行，失败不更新持久配置。

运行期切换入口（建议统一内部逻辑）：

- 管理 API：`POST /internal/modules/{module}/switch`
- CLI：`tower-agent admin module switch <module> ...`
- 配置热重载：`SIGHUP` / 文件 watch → 逐模块 drain + switch

#### 各模块在线切换约束

| 模块 | 在线切换规则 |
|---|---|
| Provider | 只能在 turn 边界切；正在流式输出的请求不切 |
| Sandbox / Command | 新任务用新 backend；旧任务完成后回收 |
| MCP Hub | 可重建连接；等当前 tool call 结束 |
| Storage | 不请求级热切；复用 `StorageManager` 快照迁移/校验/单活跃 backend 流程 |
| Workspace / VFS | 存在打开句柄/路径锁/挂起写入时不能切；按 workspace/session 固定绑定，drain 后切或迁移 |
| Shell | 按 session 固定；切换前结束/作废旧 shell 会话 |
| Agent Runtime | 会话级固定；不能切在途 turn，新请求可在会话边界切 |
| Plugin Registry / Extension Host | 属于控制面，不建议在线切到远程；动态插件执行 worker 可另行处理 |
| UI Session | 会话级固定；可按新会话切/迁移 |

---

## 4. IPC 传输与协议决策

### 4.1 tonic / gRPC

选择 tonic 作为远程模块 IPC 的候选实现，原因：

- HTTP/2 多路复用，支持 unary / server streaming / client streaming / bidirectional streaming；
- 基于 tower，可继续叠加 timeout / retry / concurrency limit / load shed / tracing；
- metadata 可透传 `traceparent`、tenant/session、deadline；
- 支持 TLS/mTLS、health checking、reflection；
- 与 xDS/gRPC 生态兼容。

映射关系：

| 模块 | RPC 形态 |
|---|---|
| Provider | Server Streaming（模型事件流） |
| Storage | unary 为主，批量为 unary/client streaming |
| MCP | unary + streaming，长连接可双向流 |
| Sandbox / Command | unary + server streaming（进度/输出）+ 取消 |
| Workspace/VFS | unary + streaming；大文件分块，避免小调用风暴 |
| Agent Event | server streaming / 双向流 |
| 沙箱回调 Host | 双向 stream（host ↔ worker） |

约定：

- 定义版本化 proto DTO，不把内部 Rust trait 类型直接暴露到线上；
- 错误映射成稳定错误码 + 结构化 detail；
- 流式调用要传播取消/deadline/背压；
- 大载荷分块，gRPC 单消息大小上限不能承载任意 VFS/工具结果；
- 本地模式不经过 proto/网络。

### 4.2 本地 IPC：UDS / stdio / TCP

- `child` 模式优先 Unix Domain Socket，避免端口冲突和本机 TCP 暴露；
- 可选 stdio（简单 sidecar，但多路复用/背压能力弱于 UDS/tonic）；
- `remote` 模式走 TCP + TLS/mTLS；
- tonic 可通过自定义 connector 接 UDS；平台不支持 UDS 时退化 localhost TCP；
- Windows 需单独评估命名管道或 localhost TCP。

### 4.3 xDS proxyless 服务发现

xDS proxyless 模式：每个客户端内嵌 xDS client，直接从控制面拉取 CDS/EDS/LDS/RDS（按需还包括 SDS），在客户端侧完成发现、LB、TLS 身份和故障摘除，不依赖 Envoy sidecar。

与 tower 的衔接：

- 抽象 `Resolver` / `Discovery` 接口；
- 静态地址、DNS、K8s headless service、Consul、xDS 都是 Resolver 实现；
- xDS 推送的端点集可转成 `tower::discover` + `balance` + `ready-cache`；
- 客户端继续叠加 timeout/retry/concurrency/load-shed/tracing layer；
- xDS 只用于 `remote` 模式，不影响 `local`/`child`。

需要先验证的问题：

- Rust/tonic 侧完整 xDS 客户端（ADS、CDS/EDS/LDS/RDS、SDS、outlier detection、LB policy、bootstrap）的成熟度和覆盖范围；
- 若覆盖不足，先落地静态/DNS/K8s resolver，xDS 作为后续可选实现；
- 没有控制面时不能把 xDS 作为唯一发现方式。

有状态路由约束：

- Provider / Sandbox / 无会话 MCP 可用无状态 LB；
- Storage 用 leader/单活跃或按命名空间分片；
- Workspace/VFS 按 `tenant_id`/`workspace_id` 一致性哈希或固定实例；
- MCP/Shell/UI 按 session/server 亲和；
- 不能用普通 round-robin 打散有状态模块。

xDS 端点更新与模块模式切换是两个维度：

- xDS 更新只改变 `remote` 模式的 endpoint 池；已建立流保持到结束，新请求走新端点；
- `local ↔ remote` 由配置/管理 API + `ModuleRouter` 控制；
- 二者不能互相替代。

---

## 5. 阶段计划（全部暂缓，后续再做）

### Phase 1：抽象与启动期切换

1. 定义模块端口 trait：`ProviderPort`、`StoragePort`、`WorkspacePort`、`CapabilitySurfacePort` 等；
2. 定义 `ModuleConfig` / `ModuleMode::{Local, Child, Remote}` / `ModuleRouter`；
3. 默认全部 `Local`，行为与当前一致；
4. 增加 `ipc` / `ipc-grpc` feature 和 role 启动入口；
5. 从 Provider / Sandbox / MCP 中选一个验证远程边界。

### Phase 2：child + UDS

6. 本机 child worker 使用 UDS（或 stdio）+ tonic；
7. 子进程健康检查、重启、`ShutdownCoordinator` 回收；
8. 验证流式、取消、deadline、trace context。

### Phase 3：remote + 服务发现

9. TCP + TLS/mTLS；
10. static/DNS/K8s resolver 先行，xDS resolver 按验证结果接入；
11. 客户端 LB、健康检查、retry/circuit breaker/outlier；
12. 多租户身份与凭据隔离；大载荷分块。

### Phase 4：运行期切换与状态迁移

13. 配置热重载/管理 API；
14. stateless 模块在线切换；
15. Storage 快照迁移；Workspace/Session 亲和 drain；
16. 切换审计、指标、回滚。

### 暂缓的前置原因

- axum / tonic 云端宿主尚未实现，没有真实的多请求/多租户入口；
- CLI 当前功能尚不完善，先把本地体验和内部契约稳定；
- 需要先抽稳定端口 trait（尤其 `Workspace` 还是具体类型）并定义内部 IPC 协议；
- 运行期切换、状态迁移、xDS 与多租户安全复杂度都很高，过早引入会拖慢核心功能。

---

## 6. 风险与待确认项

| 风险/问题 | 说明 |
|---|---|
| 状态一致性 | Storage/Workspace 不能透明热切；需要迁移/亲和/单写者策略 |
| 流式语义 | 取消、deadline、背压、流中途 drop 需全链路验证 |
| 性能 | gRPC/HTTP2 序列化与大载荷开销；同机高频小调用可能不如进程内或自定义 UDS |
| 大消息 | gRPC 单消息有大小限制；VFS/文件/工具结果必须分块 |
| 版本演进 | proto/服务版本兼容、滚动升级、canary、backend 版本不一致 |
| Rust xDS 成熟度 | tonic 提供 gRPC 栈，但完整 xDS client 覆盖需验证；Resolver 必须可替换 |
| 多租户安全 | mTLS/租户身份/凭据隔离/本地 UDS 权限，不能信任客户端自报 header |
| 动态插件 | `cdylib` ABI 不跨进程；rkyv 归档格式不是跨版本线协议，不能直接网络传输 |
| 运维复杂度 | 进程管理、健康检查、重启、排空、配置下发、故障回滚 |
| 当前未完成前置 | `tower-agent-protocol` 已删除；未来 IPC 协议需重新设计，不复用 pi 协议 |

---

## 7. 当前结论

- 当前实现保持**全部进程内调用**，不引入 tonic/xDS/模块拆分。
- 本文仅作为后续云端/axum 宿主成熟后的设计基线。
- 后续启动时先从 Phase 1 的端口抽象与默认 local 配置开始，不直接做全量微服务化。
