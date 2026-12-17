# 优雅停机

`tower-agent` 提供与传输层无关的停机协调器，可用于 Axum、Tonic、CLI 以及其他长期
运行的宿主。

```rust
use std::time::Duration;
use tower_agent::{AgentService, ShutdownCoordinator, ShutdownOptions};

let shutdown = ShutdownCoordinator::new();
let agent = AgentService::new(stream_fn)
    .with_shutdown(shutdown.clone());
```

停机生命周期如下：

```text
运行中 -> 排空中 ->（按需强制取消）-> 已停止
```

## Axum

```rust
let shutdown = ShutdownCoordinator::new();
let agent = AgentService::new(stream_fn)
    .with_shutdown(shutdown.clone());

// 用 `agent` 构造 Router 的 state。
let app = router.with_state(agent);

let signal = shutdown.clone();
tokio::spawn(async move {
    shutdown_signal().await;
    signal.begin_shutdown();
});

let drain = shutdown.clone();
let drain_task = tokio::spawn(async move {
    drain.wait_for_shutdown_start().await;
    drain
        .shutdown_with(ShutdownOptions {
            grace_period: Duration::from_secs(30),
            cancellation_timeout: Duration::from_secs(5),
            hook_timeout: Duration::from_secs(5),
        })
        .await
});

let serve = shutdown.clone();
axum::serve(listener, app)
    .with_graceful_shutdown(async move {
        serve.wait_for_shutdown_start().await;
    })
    .await?;

let report = drain_task.await?;
```

`with_graceful_shutdown` 会停止接收新的 HTTP 连接。进入排空阶段后，
`AgentService`、`AgentStreamService` 和 `AgentPool` 会拒绝新请求，并让在途请求继续
持有计数守卫，直到 agent run、transcript 保存和流式后台任务全部结束。

宽限期结束后，协调器会取消与本次停机关联的所有 agent run。provider 流、工具调用和
事件监听器都会观察到同一个取消令牌。取消等待是停机流程中排空阶段的硬上限。

## 第二次信号与快速失败

一次停机可能在两种情况下卡住：某个 turn 长时间不返回，或某个停机 Hook 挂死。
只监听第一次信号会让进程只能等 `SIGKILL`。因此协调器把「升级」暴露成显式动作：

```rust
let escalation = shutdown.clone();
tokio::spawn(async move {
    shutdown_signal().await;          // 第二次 SIGINT / SIGTERM
    escalation.force_shutdown();
});
```

`force_shutdown()` 幂等，语义是：

- 若尚未开始排空，先调用 `begin_shutdown()` 停止接收新任务；
- 取消 `force_signal()`，让所有 agent run 立即观察到取消；
- `shutdown_with` 不再等满 `grace_period`，只保留 `cancellation_timeout`
  等待取消生效。

需要在收到第一个信号时就取消在途操作（例如节点缩容），可以：

- 直接调用 `force_shutdown()`，或
- 用 `ShutdownOptions::immediate()`（`grace_period == 0`）。

## 超时预算

`ShutdownOptions` 有三个彼此独立的时限：

| 字段 | 默认 | 作用 |
|---|---|---|
| `grace_period` | 30s | 等待在途操作自行完成 |
| `cancellation_timeout` | 5s | 强制取消后等待在途操作退出 |
| `hook_timeout` | 5s | **每个**资源 Hook 的独立超时 |

三者之和必须小于编排系统的硬终止预算。例如 Kubernetes 的
`terminationGracePeriodSeconds` 应至少留出
`grace_period + cancellation_timeout + hook_timeout + 缓冲`：默认值合计 40s，
因此 `terminationGracePeriodSeconds` 至少应设为 45–50s。

Hook 在排空后**顺序执行**：`register_hook_ordered(name, order, hook)` 按 `order` 升序运行（数值越小
越先），同序按注册顺序；`register_hook` 等价于 `order = 0`。每个 Hook 仍有独立的 `hook_timeout`，
一个挂死的 Hook 只会记录自己的超时，不会吃掉其他 Hook 的超时预算（但会串行累加实际耗时）。

## 就绪探针

`begin_shutdown()` 返回后，`is_accepting()` 立刻变为 `false`，`state()` 变为
`Draining`。HTTP 宿主应把就绪探针接到这个状态上，让负载均衡器**先摘流量**再排空：

```rust
async fn ready(State(shutdown): State<ShutdownCoordinator>) -> StatusCode {
    if shutdown.is_accepting() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}
```

`stop_signal()` / `wait_for_shutdown_start()` 提供了同一事件的 Future 形态，方便直接
交给传输层。

## 插件与资源

需要在请求排空后关闭的资源可以注册为停机 Hook：

```rust
struct PluginShutdown(/* 插件管理器句柄 */);

impl tower_agent::ShutdownHook for PluginShutdown {
    fn shutdown(
        &self,
    ) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
        Box::pin(async move {
            // 在这里停止或卸载动态插件与 JIT 插件。
            Ok(())
        })
    }
}

shutdown
    .register_hook_ordered("plugins", 10, Arc::new(PluginShutdown(/* ... */)))
    .expect("停机流程尚未开始");
shutdown
    .register_hook_ordered("storage", 20, Arc::new(StorageShutdown(/* ... */)))
    .expect("停机流程尚未开始");
```

`Host` 可以封装为异步资源 Hook 关闭 VFS 句柄/temp 与插件注册表：

```rust
struct HostHook(Arc<Host>);

impl tower_agent::ShutdownHook for HostHook {
    fn shutdown(&self) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
        let host = Arc::clone(&self.0);
        Box::pin(async move {
            let failures = host.shutdown_async().await;
            if failures.is_empty() {
                Ok(())
            } else {
                Err(failures
                    .into_iter()
                    .map(|failure| format!("{}: {}", failure.plugin, failure.message))
                    .collect::<Vec<_>>()
                    .join("; "))
            }
        })
    }
}
```

`Host::shutdown_async` 会 await VFS 句柄关闭、temp 清理与插件扩展注册的异步关闭 Hook；插件
registry 自身的同步关闭由 `Host` 一并完成。

请求排空和必要的强制取消完成后，Hook 按 `order` 顺序执行（即使因超时进入 forced，也仍会执行资源
清理 Hook，因此 Hook 必须能容忍在途操作仍存在，或只做幂等清理）。每个 Hook 受 `hook_timeout`
约束；单个 Hook 失败或超时会记录到 `ShutdownReport::hook_errors`，不会中止其余停机步骤。

`PluginRegistry::shutdown()` 按**初始化顺序的逆序**关闭插件：依赖方先停、被依赖方
后停，被遮蔽的插件也会被关闭。每个载荷在关闭后立即释放，因此动态插件的 `dlclose`
顺序与停机顺序一致。宿主中心的 `Host::shutdown()` 会同时清空工具表与工具目录；CLI /
axum 在停机 Hook 里调用它即可（monty 运行时再额外关闭自己的 JIT 脚本）。

注意：`StaticPlugin::shutdown` 与动态 ABI 的 `shutdown` 都是同步接口，也没有单独的
`drain` 阶段。需要排空内部任务的插件应自己持有宿主注入的取消令牌（CLI 会把
`force_signal()` 注入会话与 shell/MCP 插件），让后台任务在 `shutdown` 返回前结束；
不要在 `shutdown` 里做无界阻塞，否则只能等 `hook_timeout` 把它记为超时。

## CLI

CLI 会自动注册会话停机 Hook，并使用 30s 宽限期、5s 取消等待、5s 单 Hook 超时：

- 收到第一次 Ctrl-C / SIGTERM：停止接收新的 agent 工作、恢复终端、等待当前 turn
  结束、关闭 JIT 与动态插件、卸载插件注册表并刷新存储；
- 排空期间收到第二次信号：调用 `force_shutdown()` 跳过剩余宽限期；
- 结束时向 stderr 输出排空与 Hook 的阶段耗时，便于定位卡点；
- 正常跑完（没有信号）时保持安静，只在出现强制取消或 Hook 失败时输出诊断。

## 宿主自定义后台任务

宿主可以用 `ShutdownGuard` 跟踪其他后台任务：

```rust
let guard = shutdown.track_operation()?;
tokio::spawn(async move {
    let _guard = guard;
    background_task().await;
});
```

进入排空阶段后，新的操作守卫会以 `AgentError::ShuttingDown` 被拒绝。

## 停机结果

`shutdown_with` 返回 `ShutdownReport`：

| 字段 | 含义 |
|---|---|
| `drained` | 返回时是否已没有在途操作 |
| `forced` | 是否触发了强制取消（宽限期耗尽或主动升级） |
| `remaining_operations` | 返回时仍未结束的操作数 |
| `hook_errors` | Hook 失败 / 超时诊断（含 Hook 名） |
| `drain_duration` | 排空阶段实际耗时 |
| `hooks_duration` | Hook 阶段实际耗时 |

`wait_for_stopped()` 可以让没有参与停机的任务在流程结束后拿到同一份报告。

## 设计取舍

- **不引入异步 `drain` / `shutdown` 双阶段**：`StaticPlugin::shutdown` 与动态插件的
  ABI `shutdown` 都是同步的，插件侧也没有运行期 `PluginContext` 句柄。拆分阶段需要改
  插件 ABI，兼容成本高于收益；需要排空的插件应通过宿主注入的取消令牌自行结束后台任务。
- **不新增 `AgentEvent` 停机变体**：强制取消已经沿现有失败路径发出一条
  `StopReason::Aborted` 的终态消息，流式客户端因此能拿到明确的结束原因；新增事件变体
  会扩散到协议、TUI 与 UI 模型的所有穷尽匹配。
- **在途追踪沿用计数守卫而不是再包一层 `tower::Layer`**：`AgentService` /
  `AgentStreamService` 已经用 `ShutdownGuard` 覆盖 agent run、transcript 保存和流式
  转发任务；插件侧由 `Lifecycle::begin_call` 记账，重复包层只会增加中间件深度。
