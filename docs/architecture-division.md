# tower-agent 职能划分（库 / 本地 agent / 服务器 agent）

状态：现状梳理 + 服务端补齐建议。目标是把 tower-agent 作为 **Rust 库**嵌入 axum / tower 生态，同时支撑本地与多租户服务器两种形态。

## 1. 定位与原则

- **库优先**：核心能力都以 crate 形式提供，`tower-agent` 只是门面与组装层；宿主可以只用 `core + runtime + provider`，也可以只用
  `vfs`。
- **tower-native**：`Agent`/`AgentService`/`AgentPool` 实现 `tower::Service`，用 Layer 组合鉴权、限流、超时、tracing；axum 侧只做
  HTTP/WS 适配。
- **本地与服务器同构**：本地是“单租户 + 宿主目录”，服务器是“多租户 + 受管工作区”；差异应落在资源与隔离层，而不是复制一套
  agent 逻辑。
- **资源是一等公民**：租户、工作区、会话、插件都要能配额、计量、取消、回收。

## 2. 当前分层

```
契约层      tower-agent-core        tower-agent-protocol
运行时      tower-agent-runtime     tower-agent-provider
存储/工作区  tower-agent-sandbox
扩展核心    tower-agent-plugin      tower-agent-plugin-host     tower-agent-plugin-sdk
扩展实现    command / providers / ui / mcp / turso / shell / monty / rquickjs
组装        tower-agent (facade + assembly)
前端/应用   tower-agent-cli         tower-agent-tui
```

## 3. 各 crate 职责（现状）

| crate                          | 职责                                                                                                                                                                 | 关键边界                                             |
|--------------------------------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------|------------------------------------------------------|
| `tower-agent-core`             | 契约与类型：`AgentRequest/Response`、事件流、消息、工具边界、`before/afterToolCall` 层、typed 注册、取消、UI 贡献类型                                                | 不放编排与状态                                       |
| `tower-agent-runtime`          | 有状态运行时：`Agent` 编排循环、事件总线、工具路由、`AgentService`/`AgentStreamService`/`AgentPool`（信号量并发）、`SessionStore`、压缩、`ShutdownCoordinator`、钩子 | 管的是**一次会话/一次 run**，不管工作区与插件安装    |
| `tower-agent-provider`         | 大模型抽象：Provider `Service`、`Model`、消息/内容块、流式事件、usage、HTTP/SSE 工具、错误                                                                           | 具体厂商在 `plugin-providers`                        |
| `tower-agent-protocol`         | 线协议：4 字节长度帧、严格 CBOR 子集、RPC 信封（hello/request/cancel/response/event）、版本握手                                                                      | 服务器/客户端通信的编码层，不含路由                  |
| `tower-agent-plugin`           | 插件体系核心：清单/能力、注册表、覆盖规则（静态<动态<JIT）、版本收敛、依赖图与环检测、生命周期/in-flight、`HostApi`/`PluginAccess`/权限策略、动态库 ABI 与加载       | “上传/分发”是服务层的事；动态库在进程内即受信代码    |
| `tower-agent-plugin-host`      | 宿主侧聚合：`Host`（注册表、工具目录、UI、exec 路由、权限、Hook、KV、`workspace_root`）、动态插件桥、按依赖逆序 shutdown                                             | CLI/axum 共用的唯一装配点                            |
| `tower-agent-plugin-sdk`       | 插件作者 SDK：声明宏、宿主句柄、工具注册；feature 化能力面 `provider`/`storage`/`codemode`/`jit`/`wasmtime`/`hook`/`vfs`/`command`（`command` 隐含 `vfs`）                                                   | 定义扩展点，不实现宿主策略                           |
| `tower-agent-plugin-tools`     | **agent 工具面**：七个 `AgentTool`（read/write/edit/grep/find/ls）与静态插件声明；编辑队列、diff、路径工具                                                     | 只依赖 `plugin-sdk`（vfs）/ runtime / provider       |
| `tower-agent-plugin-providers` | Anthropic/OpenAI/Google/DeepSeek/OpenAI 兼容/JSONL sidecar 等具体 Provider 插件                                                                                      | 凭据由宿主注入                                       |
| `tower-agent-plugin-ui`        | 前端无关的 UI 归约与斜杠命令（`AgentUi`/`UiModel`/`CommandHost`）                                                                                                    | 不依赖渲染库                                         |
| `tower-agent-plugin-mcp`       | MCP client 插件：远端工具 → 本地 `AgentTool`                                                                                                                         | 受权限与能力面约束                                   |
| `tower-agent-plugin-turso`     | 内嵌 Turso 存储后端：配置/凭据/会话/历史/记忆                                                                                                                        | 是 `storage` 能力面的实现                            |
| `tower-agent-plugin-shell`     | 动态 bashkit shell 工具，持久会话，内置 `WorkspaceFs` 把 bashkit 接到工作区 VFS                                                                                      | 纯 Rust 虚拟 shell，不启动宿主进程；外部工具链不可用 |
| `tower-agent-plugin-monty`     | Python 解释器（monty）插件，WASM 组件 + 宿主 OS 调用桥；codemode/JIT                                                                                                 | OS 调用目前直连执行根宿主路径                        |
| `tower-agent-command`          | **沙箱命令面**：`cat`/`grep`/`sed`/`find`/`ls`/`cp`/`mv`/…；`Command` trait + `Registry` + `Toolbox`（argv → 字节流 + 退出码）                                     | 只依赖 `tower-agent-vfs`；不认识 agent 栈            |
| `tower-agent-plugin-rquickjs`  | JavaScript codemode 解释器；`exec` 转发到 `tower-agent-sandbox::tools`（命令在宿主、走 VFS）；`fs.*` 限会话根                                                          | 不再内嵌命令组件；preopen 带 `DirPerms/FilePerms`    |
| `tower-agent-vfs`              | 工作区 VFS：挂载表 / `StdFsBackend` / `OpenDalBackend` / 配额 / 审计 / 锁 / 执行根 / materializer                                                                    | **不是**租户/项目业务层；不依赖 sandbox/plugin       |
| `tower-agent-sandbox`          | wasm 执行沙箱：WASI 文件系统（`wasi` feature）、工具宿主（`tools`：把 `tower-agent-command` 的命令注册成宿主能力）、wasmtime 引擎与实例池（`wasmtime` feature）；`tools` 只做「注册 + 分发」 | 依赖 `tower-agent-vfs` / `tower-agent-command`；不反向 |
| `tower-agent-storage`          | 命名空间 KV 核心：`Storage`/`Namespace`、config/history/memory/provider/session 适配器、`StorageManager`                                                             | 不依赖 plugin；`StoragePlugin` 留在 SDK              |
| `tower-agent-tui`              | 终端渲染与事件循环                                                                                                                                                   | 只依赖 `plugin-ui`，不碰 agent 逻辑                  |
| `tower-agent-cli`              | 本地应用装配：参数、会话、provider 栈、存储管理、动态插件、codemode、TUI 入口                                                                                        | 本地单租户形态的参考实现                             |
| `tower-agent`                  | 门面 + `assembly::HostPlugins` 组装器（工具/Provider/codemode/JIT/执行根注入）                                                                                       | 服务器应复用 assembly，而不是重写组装                |

## 4. 对草稿的修正

1. **`tower-agent-provider`** 不只是“接大模型”，它还定义 `Model`、消息/内容块、流式事件、usage 与 HTTP/SSE 基础设施；厂商实现在
   `plugin-providers`。
2. **`tower-agent-sandbox`** 负责“挂载 + 文件语义”，但**不负责租户/工作区/项目的业务生命周期**。申请租户、创建工作区、项目
   CRUD、上传/导出属于服务层（建议新增 `tower-agent-server` / `tower-agent-tenant`），vfs 只提供 `Workspace`、配额、审计、
   `materialize` 导出等原语。
3. **`tower-agent-plugin`** 负责注册/解析/加载/卸载/依赖/ABI；**插件上传、签名、信任策略、按租户分发**是服务层职责；动态插件是
   `dlopen` 进宿主进程的受信代码，不能直接暴露给不可信租户。
4. **`tower-agent-runtime`** 负责**会话与 agent run**（`Agent`、`AgentPool`、`SessionStore`、压缩、shutdown、钩子），不负责工作区/项目；
   **权限与插件安装**在 `tower-agent-plugin` / `plugin-host` / `assembly`。
5. 草稿漏掉的 crate：`core`（契约）、`protocol`（线协议）、`plugin-host`（宿主聚合）、`command`/`providers`/`ui`/`mcp`/
   `turso`/`shell`/`monty`/`rquickjs`（扩展实现）、`tui`/`cli`（前端与应用）、`tower-agent`（门面与 assembly）。
6. **服务端层整体缺失**：没有 tenant/RBAC/配额/调度/工件/可观测/密钥这些 crate。

## 5. 服务端需要补齐的 crate（建议）

| 新 crate                     | 职责                                                                                                              | 关键点                                                                                                                     |
|------------------------------|-------------------------------------------------------------------------------------------------------------------|----------------------------------------------------------------------------------------------------------------------------|
| `tower-agent-server`         | axum Router + tower Layer：REST/WS/SSE、extractor（`TenantId`/`WorkspaceId`/`SessionId`）、请求上下文、幂等、取消 | 只做 HTTP/并发适配，复用 `AgentPool` 与 `assembly`                                                                         |
| `tower-agent-tenant`         | 租户/成员/项目元数据、RBAC、生命周期、配额策略                                                                    | 元数据存 `storage` 后端（Turso/Postgres），不塞进 vfs                                                                      |
| `tower-agent-resource`       | 资源模型与计量：token、并发、磁盘字节/文件数、wasm 内存秒、插件槽位；预留 + 结算                                  | 与 vfs 配额、provider usage、AgentPool 信号量对接                                                                          |
| `tower-agent-scheduler`      | 准入控制、排队、放置、租约、排空、公平性                                                                          | 防止单租户打满；与 `ShutdownCoordinator` 协作                                                                              |
| `tower-agent-artifacts`      | 上传/下载/导入/导出（工作区、项目、文件），OpenDAL 对象存储、签名 URL                                             | 复用 vfs `materialize`/`flush_back` 与打包格式                                                                             |
| 服务器执行隔离（规划）       | shell 的进程/容器/namespace、网络策略、按租户的 wasm 池                                                           | wasmtime/WASI 能力已在 `tower-agent-sandbox`；shell 的容器/解释器选型见 [`shell-vfs-analysis.md`](./shell-vfs-analysis.md) |
| `tower-agent-secrets`        | 按租户的 provider 凭据、密钥轮换、secret scrubbing                                                                | 参考 eryx 的 scrubbing，避免写文件泄漏                                                                                     |
| `tower-agent-observability`  | 按租户/会话的 tracing span、审计聚合、指标、成本                                                                  | vfs 已有 per-workspace audit，需要向上聚合                                                                                 |
| `tower-agent-worker`（可选） | 宿主进程外执行 shell/动态插件，按租户隔离                                                                         | 动态插件 `dlopen` 在多租户下不可接受                                                                                       |

## 6. 多租户资源模型

```
Tenant
 ├─ Workspace（vfs 挂载命名空间 + 配额 + 审计 + 租户级配额汇总）
 │   ├─ Project（目录 + 元数据：名称、模板、可见性）
 │   │   └─ Files（vfs）
 │   └─ Session（Agent + Host + 工具集 + 插件集 + Provider 凭据 + UI 状态）
 └─ Quota/Policy（token、并发、磁盘、网络、插件数量）
```

资源维度：

- **token/成本**：Provider usage → `tower-agent-resource` 记账；
- **并发**：每租户 `AgentPool` 信号量 + 全局准入；
- **CPU/内存**：wasm memory/fuel/timeout（已有）；shell 需要 cgroup/rlimit 或容器；
- **磁盘**：vfs `WorkspaceQuota`（建议加文件数、名字长度）；租户级汇总；
- **网络**：域 allowlist/egress 代理（bashkit 式）；
- **插件**：每租户允许的插件集合、动态插件信任级别。

## 7. 并发与隔离的关键设计点

1. **会话语义**：每个 Session 一个 `Agent` + `Host` + `Workspace`；`AgentPool` 限制每租户并发 run；取消走 `AgentControl`/
   `CancellationToken`。
2. **工作区并发**：vfs 已有进程级路径锁 + `flock` + 弱 ETag；多租户下还要**租户级配额**（当前 `used_bytes` 是 per-
   `Workspace`）。
3. **插件隔离**：静态插件可信；动态插件 `dlopen` 在宿主进程内有任意代码能力 → 多租户下要么禁用上传、要么隔离到 worker
   进程/WASM。
4. **执行隔离**：codemode/monty 在 wasm 内（好）；shell 是宿主进程（需容器/namespace）；monty 的 OS 调用目前直连宿主路径（需收口到
   vfs）。
5. **数据隔离**：vfs 按租户挂载，禁止跨租户 mount；导出/上传走 `artifacts` 并做病毒/大小检查。
6. **公平性**：按租户加权队列、每租户并发上限、单请求超时与输出上限。

## 8. 依赖方向（应保持）

```
core ← runtime ← server/assembly
core ← provider ← runtime/plugin-providers
plugin ← plugin-sdk ← 插件实现
plugin + core ← plugin-host ← assembly/server
vfs（独立，不依赖 runtime/provider）
frontends(cli/tui) ← facade/assembly
```

禁止：provider 依赖 runtime；vfs 依赖 plugin；plugin-sdk 依赖具体解释器。

## 9. 落地路线

**P0（多租户最小闭环）**

1. `tower-agent-tenant` + `tower-agent-server`：租户/工作区/项目/会话元数据 + axum 路由 + 鉴权；
2. 每租户配额（token、并发、磁盘）与 `AgentPool` 接入；
3. 动态插件上传默认关闭 + 信任策略；shell 隔离方案定稿。

**P1（可用性）**

4. `artifacts` 上传/下载/导出；`observability` 审计聚合；`secrets` 按租户凭据；
5. 调度与公平队列；会话快照/恢复。

**P2（规模化）**

6. worker 进程隔离动态插件与 shell；多节点放置；成本计费；插件市场/签名。
