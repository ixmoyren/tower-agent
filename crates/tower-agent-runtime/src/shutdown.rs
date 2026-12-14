//! 与具体网络框架无关的优雅停机协调器。
//!
//! Web 宿主应先停止接收新的传输层任务，再等待正在执行的 agent 操作完成。
//! [`ShutdownCoordinator`] 管理以下生命周期：
//!
//! `Running → Draining →（按需强制取消）→ Stopped`。
//!
//! 本模块不依赖具体传输层。Axum 可以把
//! [`ShutdownCoordinator::wait_for_shutdown_start`] 交给
//! `with_graceful_shutdown`，同时由本 crate 统计在途 agent 请求并运行资源关闭 Hook。

use std::{
    fmt,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::future::BoxFuture;
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
use tower_agent_core::AgentError;

/// 当前停机阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownState {
    /// 接受新任务，并允许在途操作继续运行。
    Running,
    /// 拒绝新任务，等待活跃操作排空。
    Draining,
    /// 本轮停机流程已经结束。
    Stopped,
}

/// [`ShutdownCoordinator::shutdown_with`] 使用的等待时限。
///
/// 宿主应保证 `grace_period + cancellation_timeout + hook_timeout` 小于编排系统
/// 下发的硬性终止预算（例如 Kubernetes 的 `terminationGracePeriodSeconds`），
/// 否则进程会在协调器完成之前收到 `SIGKILL`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownOptions {
    /// 在途操作自行完成的最长等待时间。
    pub grace_period: Duration,
    /// 宽限期结束后，等待强制取消在途操作生效的最长时间。
    pub cancellation_timeout: Duration,
    /// 单个资源 Hook 的独立超时；某个 Hook 挂死不会吃掉其他 Hook 的预算。
    pub hook_timeout: Duration,
}

impl Default for ShutdownOptions {
    fn default() -> Self {
        Self {
            grace_period: Duration::from_secs(30),
            cancellation_timeout: Duration::from_secs(5),
            hook_timeout: Duration::from_secs(5),
        }
    }
}

impl ShutdownOptions {
    /// 快速失败模式：不等待在途操作，直接进入强制取消。
    ///
    /// 适用于节点缩容等「尽快释放资源」优先于「把在途请求做完」的场景。
    #[must_use]
    pub fn immediate() -> Self {
        Self {
            grace_period: Duration::ZERO,
            ..Self::default()
        }
    }
}

/// 一次停机流程的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownReport {
    /// 停机返回时是否已没有在途操作（宽限期耗尽后仍全部退出也算 `true`）。
    pub drained: bool,
    /// 是否触发了强制取消（宽限期耗尽，或宿主主动调用了
    /// [`ShutdownCoordinator::force_shutdown`]）。
    pub forced: bool,
    /// 停机返回时仍未结束的操作数。
    pub remaining_operations: usize,
    /// 资源 Hook 的失败信息或超时诊断。
    pub hook_errors: Vec<String>,
    /// 排空阶段（宽限期等待 + 强制取消等待）的实际耗时。
    pub drain_duration: Duration,
    /// 资源 Hook 阶段的实际耗时。
    pub hooks_duration: Duration,
}

/// agent 请求排空后需要关闭的资源。
pub trait ShutdownHook: Send + Sync + 'static {
    /// 在停机流程中运行一次关闭逻辑。
    fn shutdown(&self) -> BoxFuture<'static, Result<(), String>>;
}

enum Phase {
    Running,
    Draining,
    Stopped(ShutdownReport),
}

impl Phase {
    fn state(&self) -> ShutdownState {
        match self {
            Self::Running => ShutdownState::Running,
            Self::Draining => ShutdownState::Draining,
            Self::Stopped(_) => ShutdownState::Stopped,
        }
    }
}

struct HookEntry {
    name: String,
    /// 越小越先执行；同序按注册顺序。
    order: i64,
    hook: Arc<dyn ShutdownHook>,
}

struct Inner {
    phase: StdMutex<Phase>,
    inflight: AtomicUsize,
    zero: Notify,
    stopped: Notify,
    start_signal: CancellationToken,
    force_signal: CancellationToken,
    hooks: StdMutex<Vec<HookEntry>>,
    shutdown_lock: Mutex<()>,
}

/// 可克隆的停机协调器，由所有 agent 服务共享。
#[derive(Clone)]
pub struct ShutdownCoordinator {
    inner: Arc<Inner>,
}

impl fmt::Debug for ShutdownCoordinator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ShutdownCoordinator")
            .field("state", &self.state())
            .field("inflight", &self.inflight())
            .finish()
    }
}

impl Default for ShutdownCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl ShutdownCoordinator {
    /// 构造一个仍可接受新任务的协调器。
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                phase: StdMutex::new(Phase::Running),
                inflight: AtomicUsize::new(0),
                zero: Notify::new(),
                stopped: Notify::new(),
                start_signal: CancellationToken::new(),
                force_signal: CancellationToken::new(),
                hooks: StdMutex::new(Vec::new()),
                shutdown_lock: Mutex::new(()),
            }),
        }
    }

    /// 当前生命周期阶段。
    #[must_use]
    pub fn state(&self) -> ShutdownState {
        self.inner
            .phase
            .lock()
            .expect("shutdown phase poisoned")
            .state()
    }

    /// 当前仍在执行的受跟踪操作数。
    #[must_use]
    pub fn inflight(&self) -> usize {
        self.inner.inflight.load(Ordering::SeqCst)
    }

    /// 是否仍允许接收新任务。
    #[must_use]
    pub fn is_accepting(&self) -> bool {
        self.state() == ShutdownState::Running
    }

    /// 拒绝新任务，并发送传输层停机信号。
    ///
    /// 只有第一次调用返回 `true`。
    pub fn begin_shutdown(&self) -> bool {
        let mut phase = self.inner.phase.lock().expect("shutdown phase poisoned");
        if !matches!(*phase, Phase::Running) {
            return false;
        }
        *phase = Phase::Draining;
        drop(phase);
        self.inner.start_signal.cancel();
        tracing::info!(inflight = self.inflight(), "shutdown: draining started");
        true
    }

    /// 跳过剩余宽限期，立即强制取消在途操作。
    ///
    /// 适合作为「第二次 SIGINT / SIGTERM」的升级动作：第一次信号走正常排空，
    /// 第二次信号调用本方法后，[`ShutdownCoordinator::shutdown_with`] 会立刻结束
    /// 宽限期等待，只保留 `cancellation_timeout` 让取消生效。
    ///
    /// 返回是否真正触发了新的强制取消（已停止或已强制取消时返回 `false`）。
    pub fn force_shutdown(&self) -> bool {
        if self.state() == ShutdownState::Stopped {
            return false;
        }
        self.begin_shutdown();
        if self.inner.force_signal.is_cancelled() {
            return false;
        }
        self.inner.force_signal.cancel();
        tracing::warn!(inflight = self.inflight(), "shutdown: forced cancellation");
        true
    }

    /// 跟踪一个请求、工具任务或后台操作。
    pub fn track_operation(&self) -> Result<ShutdownGuard, AgentError> {
        let phase = self.inner.phase.lock().expect("shutdown phase poisoned");
        if !matches!(*phase, Phase::Running) {
            return Err(AgentError::ShuttingDown);
        }
        self.inner.inflight.fetch_add(1, Ordering::SeqCst);
        Ok(ShutdownGuard {
            inner: Arc::clone(&self.inner),
        })
    }

    /// 进入排空阶段时取消。Axum 可等待该信号并停止接收新连接。
    #[must_use]
    pub fn stop_signal(&self) -> CancellationToken {
        self.inner.start_signal.clone()
    }

    /// 仅在优雅排空超过宽限期时取消。
    #[must_use]
    pub fn force_signal(&self) -> CancellationToken {
        self.inner.force_signal.clone()
    }

    /// 可直接交给 `axum::serve(...).with_graceful_shutdown(...)` 的 Future。
    pub async fn wait_for_shutdown_start(&self) {
        self.inner.start_signal.cancelled().await;
    }

    /// 等待一次完整的停机结果。
    pub async fn wait_for_stopped(&self) -> ShutdownReport {
        loop {
            let stopped = self.inner.stopped.notified();
            if let Phase::Stopped(report) =
                &*self.inner.phase.lock().expect("shutdown phase poisoned")
            {
                return report.clone();
            }
            stopped.await;
        }
    }

    /// 在停机开始前注册资源关闭 Hook。
    pub fn register_hook(
        &self,
        name: impl Into<String>,
        hook: Arc<dyn ShutdownHook>,
    ) -> Result<(), AgentError> {
        self.register_hook_ordered(name, 0, hook)
    }

    /// 按 `order` 顺序注册资源关闭 Hook；数值越小越先执行，同序按注册顺序。
    ///
    /// Hook 在排空后**顺序**执行（每个 hook 仍有独立超时），因此不同资源可以
    /// 表达依赖顺序（例如先停插件、再 flush 存储）。
    pub fn register_hook_ordered(
        &self,
        name: impl Into<String>,
        order: i64,
        hook: Arc<dyn ShutdownHook>,
    ) -> Result<(), AgentError> {
        let phase = self.inner.phase.lock().expect("shutdown phase poisoned");
        if !matches!(*phase, Phase::Running) {
            return Err(AgentError::ShuttingDown);
        }
        self.inner
            .hooks
            .lock()
            .expect("shutdown hooks poisoned")
            .push(HookEntry {
                name: name.into(),
                order,
                hook,
            });
        Ok(())
    }

    /// 使用默认时限开始排空并等待完成。
    pub async fn shutdown(&self) -> ShutdownReport {
        self.shutdown_with(ShutdownOptions::default()).await
    }

    /// 开始排空；宽限期后按需强制取消，最后运行资源关闭 Hook。
    pub async fn shutdown_with(&self, options: ShutdownOptions) -> ShutdownReport {
        let _serial = self.inner.shutdown_lock.lock().await;
        if let Phase::Stopped(report) = &*self.inner.phase.lock().expect("shutdown phase poisoned")
        {
            return report.clone();
        }
        self.begin_shutdown();

        // 宿主可能在 `shutdown_with` 之前（或宽限期内）就通过第二次信号升级为强制取消。
        let drain_started = Instant::now();
        let mut forced = self.inner.force_signal.is_cancelled();
        let zero_reached = if forced {
            self.inflight() == 0
        } else {
            tokio::select! {
                reached = self.wait_until_zero(options.grace_period) => reached,
                _ = self.inner.force_signal.cancelled() => false,
            }
        };
        if !zero_reached {
            forced = true;
            self.inner.force_signal.cancel();
            let _ = self.wait_until_zero(options.cancellation_timeout).await;
        }
        let drain_duration = drain_started.elapsed();

        let mut hooks = self
            .inner
            .hooks
            .lock()
            .expect("shutdown hooks poisoned")
            .drain(..)
            .collect::<Vec<_>>();
        hooks.sort_by_key(|entry| entry.order);
        // 顺序执行以表达依赖；每个 Hook 仍有独立超时，一个挂死的 Hook 不会
        // 吞掉后续 Hook 的全部预算（但会贡献自己的 timeout）。
        let hooks_started = Instant::now();
        let mut hook_errors = Vec::new();
        for entry in hooks {
            let name = entry.name;
            match tokio::time::timeout(options.hook_timeout, entry.hook.shutdown()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    hook_errors.push(format!("shutdown hook `{name}` failed: {error}"));
                }
                Err(_) => {
                    hook_errors.push(format!(
                        "shutdown hook `{name}` timed out after {} ms",
                        options.hook_timeout.as_millis()
                    ));
                }
            }
        }
        let hooks_duration = hooks_started.elapsed();

        let remaining_operations = self.inflight();
        let report = ShutdownReport {
            drained: remaining_operations == 0,
            forced,
            remaining_operations,
            hook_errors,
            drain_duration,
            hooks_duration,
        };
        tracing::info!(
            drained = report.drained,
            forced = report.forced,
            remaining = report.remaining_operations,
            drain_ms = report.drain_duration.as_millis(),
            hooks_ms = report.hooks_duration.as_millis(),
            hook_errors = report.hook_errors.len(),
            "shutdown: completed"
        );
        tracing::event!(
                target: "tower_metrics",
                tracing::Level::INFO,
                {
                    histogram.agent_shutdown_duration = (report.drain_duration + report.hooks_duration).as_secs_f64(),
                    forced = report.forced,
                }
        );
        *self.inner.phase.lock().expect("shutdown phase poisoned") = Phase::Stopped(report.clone());
        self.inner.stopped.notify_waiters();
        report
    }

    async fn wait_until_zero(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, async {
            loop {
                if self.inflight() == 0 {
                    return;
                }
                let notified = self.inner.zero.notified();
                if self.inflight() == 0 {
                    return;
                }
                notified.await;
            }
        })
        .await
        .is_ok()
    }
}

/// 一个在途操作的 RAII 计数守卫。
pub struct ShutdownGuard {
    inner: Arc<Inner>,
}

impl fmt::Debug for ShutdownGuard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ShutdownGuard")
            .field("inflight", &self.inner.inflight.load(Ordering::SeqCst))
            .finish()
    }
}

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        if self.inner.inflight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.inner.zero.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CountingHook(Arc<AtomicUsize>);

    impl ShutdownHook for CountingHook {
        fn shutdown(&self) -> BoxFuture<'static, Result<(), String>> {
            let calls = Arc::clone(&self.0);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn begins_by_rejecting_new_work() {
        let coordinator = ShutdownCoordinator::new();
        assert!(coordinator.is_accepting());
        assert!(coordinator.begin_shutdown());
        assert!(!coordinator.begin_shutdown());
        assert_eq!(coordinator.state(), ShutdownState::Draining);
        assert!(matches!(
            coordinator.track_operation(),
            Err(AgentError::ShuttingDown)
        ));
    }

    #[tokio::test]
    async fn drain_waits_for_inflight_operation() {
        let coordinator = ShutdownCoordinator::new();
        let guard = coordinator.track_operation().expect("track");
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(guard);
        });
        let report = coordinator
            .shutdown_with(ShutdownOptions {
                grace_period: Duration::from_secs(1),
                cancellation_timeout: Duration::from_millis(100),
                ..ShutdownOptions::default()
            })
            .await;
        release.await.expect("release task");
        assert!(report.drained);
        assert!(!report.forced);
        assert_eq!(report.remaining_operations, 0);
    }

    #[tokio::test]
    async fn forces_cancellation_after_grace_period() {
        let coordinator = ShutdownCoordinator::new();
        let _guard = coordinator.track_operation().expect("track");
        let report = coordinator
            .shutdown_with(ShutdownOptions {
                grace_period: Duration::from_millis(10),
                cancellation_timeout: Duration::from_millis(10),
                ..ShutdownOptions::default()
            })
            .await;
        assert!(report.forced);
        assert!(!report.drained);
        assert_eq!(report.remaining_operations, 1);
        assert!(coordinator.force_signal().is_cancelled());
    }

    #[tokio::test]
    async fn force_shutdown_skips_the_remaining_grace_period() {
        let coordinator = ShutdownCoordinator::new();
        let _guard = coordinator.track_operation().expect("track");

        let escalation = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                coordinator.force_shutdown()
            })
        };
        let started = Instant::now();
        let report = coordinator
            .shutdown_with(ShutdownOptions {
                // 若不升级，这里会等满 10 秒。
                grace_period: Duration::from_secs(10),
                cancellation_timeout: Duration::from_millis(50),
                ..ShutdownOptions::default()
            })
            .await;
        assert!(escalation.await.expect("escalation task"));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(report.forced);
        assert_eq!(report.remaining_operations, 1);
        assert!(report.drain_duration < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn force_shutdown_before_drain_starts_immediately() {
        let coordinator = ShutdownCoordinator::new();
        assert!(coordinator.force_shutdown(), "first escalation wins");
        assert!(!coordinator.force_shutdown(), "escalation is idempotent");
        assert_eq!(coordinator.state(), ShutdownState::Draining);
        assert!(coordinator.force_signal().is_cancelled());

        let report = coordinator
            .shutdown_with(ShutdownOptions {
                grace_period: Duration::from_secs(10),
                ..ShutdownOptions::default()
            })
            .await;
        assert!(report.forced);
        assert!(report.drained, "nothing was in flight");
    }

    #[tokio::test]
    async fn hooks_run_in_order() {
        struct Ordered(&'static str, Arc<StdMutex<Vec<&'static str>>>);

        impl ShutdownHook for Ordered {
            fn shutdown(&self) -> BoxFuture<'static, Result<(), String>> {
                let label = self.0;
                let log = Arc::clone(&self.1);
                Box::pin(async move {
                    log.lock().unwrap().push(label);
                    Ok(())
                })
            }
        }

        let coordinator = ShutdownCoordinator::new();
        let log = Arc::new(StdMutex::new(Vec::new()));
        coordinator
            .register_hook_ordered("b", 20, Arc::new(Ordered("b", Arc::clone(&log))))
            .unwrap();
        coordinator
            .register_hook_ordered("a", 10, Arc::new(Ordered("a", Arc::clone(&log))))
            .unwrap();
        coordinator.shutdown().await;
        assert_eq!(*log.lock().unwrap(), vec!["a", "b"]);
    }

    #[tokio::test]
    async fn reports_hook_timeouts_per_hook() {
        struct Hung;

        impl ShutdownHook for Hung {
            fn shutdown(&self) -> BoxFuture<'static, Result<(), String>> {
                Box::pin(std::future::pending())
            }
        }

        let coordinator = ShutdownCoordinator::new();
        coordinator
            .register_hook("hung", Arc::new(Hung))
            .expect("register hook");
        coordinator
            .register_hook("ok", Arc::new(CountingHook(Arc::new(AtomicUsize::new(0)))))
            .expect("register hook");
        let report = coordinator
            .shutdown_with(ShutdownOptions {
                hook_timeout: Duration::from_millis(30),
                ..ShutdownOptions::default()
            })
            .await;
        assert_eq!(report.hook_errors.len(), 1);
        assert!(
            report.hook_errors[0].contains("`hung`"),
            "timeout must name the hook: {:?}",
            report.hook_errors
        );
        assert!(report.hooks_duration < Duration::from_secs(2));
        assert!(report.drained);
    }

    #[tokio::test]
    async fn runs_shutdown_hooks() {
        let coordinator = ShutdownCoordinator::new();
        let calls = Arc::new(AtomicUsize::new(0));
        coordinator
            .register_hook("plugin", Arc::new(CountingHook(Arc::clone(&calls))))
            .expect("register hook");
        let report = coordinator.shutdown().await;
        assert!(report.hook_errors.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
