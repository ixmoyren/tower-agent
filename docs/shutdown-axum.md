# Axum 优雅停机接入示例

`ShutdownCoordinator` 不依赖 axum；宿主负责把 `stop_signal` 接到
`with_graceful_shutdown`，并在停机后 await `shutdown()`。

```rust
use std::sync::Arc;
use std::time::Duration;
use axum::{Router, routing::post};
use tower_agent_runtime::{ShutdownCoordinator, ShutdownHook, ShutdownOptions};

// 1. 共享 coordinator
let shutdown = ShutdownCoordinator::new();

// 2. 注册资源 hook（按 order 顺序执行；数值越小越先）
shutdown
    .register_hook_ordered("plugins", 10, plugin_hook)
    .unwrap();
shutdown
    .register_hook_ordered("storage", 20, storage_hook)
    .unwrap();

// 3. AgentService / AgentStreamService / AgentPool 接入 shutdown
let service = AgentStreamService::new(inner).with_shutdown(shutdown.clone());

// 4. axum 停止接新连接
let app = Router::new().route("/agent", post(handler));
axum::serve(listener, app)
    .with_graceful_shutdown(shutdown.wait_for_shutdown_start())
    .await?;

// 5. 排空在途请求，然后关闭资源
let report = shutdown
    .shutdown_with(ShutdownOptions {
        grace_period: Duration::from_secs(30),
        cancellation_timeout: Duration::from_secs(5),
        hook_timeout: Duration::from_secs(5),
    })
    .await;
tracing::info!(?report, "server shutdown complete");
```

## Host 作为资源 Hook

```rust
struct HostHook(Arc<Host>);

impl ShutdownHook for HostHook {
    fn shutdown(&self) -> BoxFuture<'static, Result<(), String>> {
        let host = Arc::clone(&self.0);
        Box::pin(async move {
            let failures = host.shutdown_async().await;
            if failures.is_empty() {
                Ok(())
            } else {
                Err(failures
                    .into_iter()
                    .map(|f| format!("{}: {}", f.plugin, f.message))
                    .collect::<Vec<_>>()
                    .join("; "))
            }
        })
    }
}
```

`Host::shutdown_async` 会 await VFS 句柄关闭与 temp 清理；异步插件（如 MCP）
仍应由宿主注册自己的 `ShutdownHook`（CLI 已注册）。

## 信号

```rust
let coordinator = shutdown.clone();
tokio::spawn(async move {
    tokio::signal::ctrl_c().await.ok();
    coordinator.begin_shutdown(); // 第一次：排空
    tokio::signal::ctrl_c().await.ok();
    coordinator.force_shutdown(); // 第二次：强制取消
});
```

Transport 层应先停止接收新请求；`ShutdownCoordinator::begin_shutdown()` 只负责
拒绝新 agent 操作，不负责关闭 listener。
