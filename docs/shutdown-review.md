# 优雅停机实现审查

范围：`tower-agent-runtime`、`tower-agent-cli`、`tower-agent-plugin-host`、`tower-agent-plugin`、`tower-agent-plugin-sdk`、`tower-agent-plugin-mcp`、`tower-agent-plugin-shell`、`tower-agent-plugin-monty`、`tower-agent-storage`、`tower-agent-vfs`。

## 1. 总体模型

`ShutdownCoordinator` 定义了 `Running → Draining → Stopped` 三阶段：

- `begin_shutdown()`：拒绝新操作，并 cancel `stop_signal`（给 axum `with_graceful_shutdown` 用）；
- `shutdown_with(options)`：
  1. 等待 `inflight` 归零，最多 `grace_period`；
  2. 超时则 cancel `force_signal`，再等 `cancellation_timeout`；
  3. 并发运行所有 `ShutdownHook`，每个 hook 独立 `hook_timeout`；
  4. 产出 `ShutdownReport`（是否 drained、是否 forced、剩余操作、hook 错误）；
- `force_shutdown()`：第二次信号直接跳过宽限期；
- `track_operation()`：RAII 计数，新操作在 Draining 阶段返回 `AgentError::ShuttingDown`。

这个核心设计是合理的：传输层停止接新连接、编排层统计在途、业务层取消、资源层最后收尾，分层清晰。

## 2. 各模块现状

| 模块 | 实现 | 评价 |
|---|---|---|
| `runtime::ShutdownCoordinator` | 三阶段、inflight、force upgrade、per-hook timeout、测试覆盖完整 | ✅ 强 |
| `runtime::AgentService` | `run` 用 guard 覆盖整个请求；`run_stream` 把 guard 移入 spawned task | ✅ 基本正确，见 F6 |
| `runtime::AgentStreamService` | 通过内部 service 跟踪；`poll_ready` 拒绝新流 | ✅ |
| `runtime::AgentPool` | `poll_ready` 检查 shutdown、等待信号量；pending future 在 shutdown 时清空 | ✅ |
| `runtime::Agent` | `set_shutdown_signal` → `AgentOptions.shutdown_signal`，agent loop 用它取消 provider 流/turn | ✅ |
| `cli::run_with_cli_shutdown` | 首次 SIGINT/SIGTERM 进入 drain，第二次升级 force；operation 与 drain 竞速 | ✅ 较完整 |
| `cli::SessionShutdownHook` | `abort()` + 停 JIT/插件 + `store.flush()` | ✅，见 F2 |
| `cli` MCP hook | MCP 插件额外注册为 ShutdownHook，await MCP server 关闭 | ✅（仅 CLI 注册） |
| `plugin-host::Host::shutdown` | 同步：清 temp（spawn）、registry shutdown、清工具目录 | ⚠️ 见 F1/F3 |
| `plugin::PluginRegistry::shutdown` | 按依赖逆序 stop/unload，动态库按顺序 `dlclose` | ✅ |
| `plugin-shell` | worker 收到 `Shutdown` 后 `join()` | ⚠️ 无超时/无法取消运行中命令，见 F4 |
| `plugin-mcp` | 同步 shutdown spawn 异步关闭；ShutdownHook 才 await | ⚠️ 非 CLI 宿主需自行注册 hook |
| `plugin-monty` / `JIT host` | 关闭 mod、清 JIT 脚本；无显式在途脚本排空 | ⚠️ 见 F7 |
| `storage` | `Storage::flush` / `StorageManager::flush` 存在；CLI session hook 调用 | ✅ CLI；通用宿主需自己挂 hook |
| `vfs` | `TempRoot::cleanup` + Host 关闭时 spawn 清理 | ⚠️ Host 不 await，见 F1 |
| `sandbox` | wasmtime engine Drop 停 epoch ticker；命令有 timeout/取消 | ✅ 基本 |

## 3. 发现

### F1（高）`Host::shutdown` 不等待 VFS temp 清理

`Host::shutdown` 是同步函数：

- 取走 `vfs_temps` 后只 `tokio::spawn` 清理，立即返回；
- 未关闭/清空 `vfs_handles`；
- `SessionShutdownHook` 随后返回成功，coordinator 认为 hook 完成。

后果：进程在 temp 清理完成前退出会留下目录；`Host` 关闭后句柄仍存活。建议提供 `Host::shutdown_async()`（或让 `Host` 实现 `ShutdownHook`），在 hook 内 await 所有 `TempRoot::cleanup` 与句柄关闭。

### F2（高）异步插件关闭依赖“宿主额外注册 Hook”

`PluginRegistry::shutdown` 是同步接口，`Plugin::shutdown()` 不能 await。MCP 的做法是：

- `Plugin::shutdown` spawn 异步关闭；
- 同时实现 `ShutdownHook`，由 CLI 额外注册。

非 CLI 宿主（axum 服务）如果只调用 `Host::shutdown`，不会 await MCP/其他异步插件；关闭完成点不确定。建议 `Host` 统一实现 `ShutdownHook`，内部 await plugin registry 的异步关闭（或给 `StaticPlugin` 增加 async shutdown 变体）。

### F3（中）`Host::shutdown` 不清理 VFS 句柄

`Host::shutdown` 清理 temp，但不 drain `vfs_handles`；如果 Host 被保留（不是进程退出），read/write 句柄仍占用资源。`cleanup_plugin_vfs` 可以按插件清，但 shutdown 应做全量清理。

### F4（中）shell 插件 shutdown 无超时

`plugin-shell` 的 worker 收到 `Shutdown` 后 `thread.join()`：

- 若正在执行命令，join 会一直等；
- coordinator 的 hook timeout 只能让 hook 超时返回，不能终止该线程；
- 进程退出时可能留下正在执行的 bashkit/tokio 任务。

建议 worker 持 `CancellationToken`，shutdown 时 cancel 当前命令；join 带超时，超时后 detach。

### F5（中）Hook 并发且无顺序

`shutdown_with` 用 `join_all` 并发运行所有 hook，每个 hook 独立超时。这避免了一个挂死 hook 拖死全部，但：

- 没有声明依赖顺序（例如 session hook 与 MCP hook 可能同时关插件）；
- 两个 hook 都操作同一 registry 时，依赖各插件 shutdown 的幂等性。

目前 registry shutdown 是幂等的（`shutdown_started` 原子），所以没有数据竞争，但语义上不够清晰。建议支持 hook 分组/顺序，或文档化“hook 必须幂等且互不依赖”。

### F6（中）流式请求的消费者断开不会取消 agent

`AgentService::run_stream` 把 guard 放进 spawned task；如果客户端断开、丢弃 `AgentEventStream`：

- forwarder 因 `tx.send` 失败退出；
- agent task 仍继续跑完，guard 仍计数，shutdown 要等它结束。

不是停机正确性问题，但会拖长排空。建议在 stream drop 时 cancel 底层 agent（或至少停止 provider 流）。

### F7（中）JIT/monty 在途脚本没有排空点

`JitHost::shutdown` / `ModManager::shutdown_runtime` 清 loaded/mod 列表，但没有等待正在执行的脚本；脚本在 wasmtime Store 中，drop 才停。若 shutdown hook 在 `remaining_operations > 0` 时运行（forced 场景），可能和仍在跑的脚本并发。

建议给 JIT/monty 增加 in-flight 计数或把脚本执行纳入 `ShutdownCoordinator::track_operation`。

### F8（低）forced 时仍运行资源 Hook

`shutdown_with` 在 `remaining_operations > 0` 时也会运行 hook。此时 hook 可能关闭在途操作正在使用的资源（storage、插件、VFS temp）。这是“强制停机”的取舍，但应在文档和 hook 实现中明确：hook 必须容忍在途操作仍存在，或改成 drained 后才运行资源 hook、否则只做幂等清理。

### F9（低）Hook 只能在 Running 阶段注册

`register_hook` 在 Draining 时返回 `ShuttingDown`。动态插件在运行期发现需要注册清理 hook 时无法注册；目前插件主要走 registry shutdown，影响有限。

### F10（低）CLI 之外没有统一信号适配

`cli_shutdown_signal` 处理 SIGINT/SIGTERM；axum/tonic 宿主需要自己把 `stop_signal` 接到 `with_graceful_shutdown`，文档有说明但没有现成 adapter。建议提供 `tower-agent-axum` 层的 shutdown layer/示例。

## 4. 测试覆盖

- `runtime::shutdown`：拒绝新任务、排空、强制取消、二次升级、per-hook timeout、hook failure；
- `runtime/tests/service.rs`：AgentService / AgentStreamService / AgentPool 的 shutdown 集成；
- CLI：`run_with_cli_shutdown` 有 hook 调用测试；
- MCP：ShutdownHook 关闭 server；
- plugin registry：依赖逆序 shutdown 测试。

缺口：

- `Host::shutdown` 的 VFS temp/handle 清理没有测试；
- shell worker shutdown 超时没有测试；
- JIT/monty 在途脚本 + forced shutdown 没有测试；
- axum `with_graceful_shutdown` 没有端到端示例测试。

## 5. 建议优先级

**P1（本轮应修）**

1. `Host` 实现异步 `ShutdownHook`：await temp cleanup + 关闭所有 vfs 句柄，再 registry shutdown；
2. 让非 CLI 宿主也能获得异步插件关闭完成点（Host 统一 hook，避免依赖 CLI 单独注册 MCP）；
3. shell worker shutdown 增加 `CancellationToken` + join 超时。

**P2**

4. 流式请求 drop 时取消 agent；
5. JIT/monty 在途脚本计数或纳入 coordinator；
6. hook 顺序/分组，或明确文档“hook 必须幂等、互不依赖”。

**P3**

7. 提供 axum shutdown adapter 示例；
8. 停机指标（state、inflight、drain/hook 耗时、forced 次数）接入 tracing/metrics。

## 6. 整改进度（2026-11）

- **F1 已修**：新增 `Host::shutdown_async()`，await 关闭所有 VFS read/write 句柄并清理 `TempRoot`；`SessionShutdownHook` 改为调用 `Session::shutdown_plugins_async()`，CLI 停机 Hook 现在会等到 VFS 资源真正清理完。
- **F3 已修**：`Host::shutdown_async()` drain `vfs_handles`，逐个 `close().await`。
- **F4 已修**：shell worker 持 `CancellationToken`，shutdown 时 cancel 当前命令；join 放到独立线程并带 2s 超时，超时后 detach 而不是永久阻塞。
- **F2 部分缓解**：非 CLI 宿主现在可以 await `Host::shutdown_async()`；MCP 等异步插件仍建议由宿主注册 `ShutdownHook`（CLI 已注册）。
- 新增测试：`async_shutdown_awaits_temp_cleanup`（Host 异步关闭立即删除 temp）；shell 单元测试传入 cancellation token。

- **F6 已修**：`AgentService::run_stream` 返回的流由 `CancelOnDrop` 包装；消费者 drop 流时 cancel 底层 agent（同时联动 coordinator 的 `force_signal`）。
- **F7 部分修复**：monty 记录在途脚本（`begin_script`/`end_script`），`shutdown_runtime` 最多等待 2s；JIT 仍在同一脚本链路上。
- **F5 已修**：新增 `register_hook_ordered(name, order, hook)`；hook 按 order 顺序执行，每个仍有独立超时。
- **P3 部分完成**：`shutdown_with` 输出 tracing 指标（drained/forced/remaining/drain_ms/hooks_ms/hook_errors）；新增 [`shutdown-axum.md`](./shutdown-axum.md) 接入示例。

- **F2 已修**：插件可通过 `PluginContext::register_extension(Arc<dyn ShutdownHook>)` 贡献异步关闭逻辑；`Host::shutdown_async()` 会 await 这些 hook（5s 独立超时）再关闭 registry。MCP 已改为通过该扩展点注册，CLI 不再单独注册 MCP hook。
- **F5 预算说明**：hook 现在顺序执行；宿主应把各 hook 的超时和预期耗时计入 termination budget，不再假设并发。
- **剩余**：如果未来接入非 monty 的 JIT 运行时，需要在该运行时实现 `begin_script`/`end_script`（当前 JIT 脚本统一走 monty manager）。
