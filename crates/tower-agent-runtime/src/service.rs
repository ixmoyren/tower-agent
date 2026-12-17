//! 无状态 / 流式 / 池化的 agent 服务（`docs/tower-agent-architecture.md` §4.2）。
//!
//! - [`AgentService`]：无状态形态——请求的 `messages` 就是完整上下文，每次调用用全新
//!   [`Agent`] 跑一轮，不保留任何会话状态；配置 [`SessionStore`] 后也可用 `session_id`
//!   让服务端代为存取 transcript。
//! - [`AgentStreamService`]：流式形态——`Response = AgentEventStream`，适合 SSE / TUI。
//! - [`AgentPool`]：池化形态——用信号量限制并发（背压），给 axum 这类多请求宿主用。

use std::{
    collections::HashMap,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};

use futures_core::Stream;
use futures_util::future::BoxFuture;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError, mpsc};
use tower::Service;
use tower_agent_core::{
    AgentError, AgentEvent, AgentEventStream, AgentMessage, AgentRequest, AgentResponse, AgentTool,
    SessionStore,
};
use tokio_util::sync::CancellationToken;
use tower_agent_provider::{BoxStreamService, Message, Model, StopReason};
use tracing::Instrument as _;

use crate::{
    Agent, AgentOptions, ShutdownCoordinator, ShutdownGuard,
    agent::{failure_message, summarize},
};

/// 无状态 agent 服务：每次请求携带完整上下文，不保留会话状态。
#[derive(Clone)]
pub struct AgentService {
    // `AgentOptions` 含 `BoxStreamService`（`Send` 但非 `Sync`），用 `Mutex` 包一层，
    // 让 `AgentService` 本身 `Send + Sync`（跨 await 持 `&self` 才安全）。
    template: Arc<Mutex<AgentOptions>>,
    sessions: Option<Arc<dyn SessionStore>>,
    shutdown: Option<ShutdownCoordinator>,
}

impl AgentService {
    /// 用 provider 流服务构造（其余取默认）。
    #[must_use]
    pub fn new(stream_fn: BoxStreamService) -> Self {
        Self {
            template: Arc::new(Mutex::new(AgentOptions::new(stream_fn))),
            sessions: None,
            shutdown: None,
        }
    }

    /// 用一份 [`AgentOptions`] 作为模板构造（每次请求会克隆它）。
    #[must_use]
    pub fn from_options(template: AgentOptions) -> Self {
        Self {
            template: Arc::new(Mutex::new(template)),
            sessions: None,
            shutdown: None,
        }
    }

    /// 配置可选会话存储（启用 `session_id` 模式）。
    #[must_use]
    pub fn with_sessions(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.sessions = Some(store);
        self
    }

    /// 接入宿主优雅停机。
    #[must_use]
    pub fn with_shutdown(mut self, shutdown: ShutdownCoordinator) -> Self {
        self.shutdown = Some(shutdown);
        self
    }

    /// 返回已配置的停机协调器。
    #[must_use]
    pub fn shutdown(&self) -> Option<&ShutdownCoordinator> {
        self.shutdown.as_ref()
    }

    /// 设置默认模型。
    #[must_use]
    pub fn with_model(self, model: Model) -> Self {
        self.template
            .lock()
            .expect("agent template poisoned")
            .initial
            .model = Some(model);
        self
    }

    /// 设置默认工具集。
    #[must_use]
    pub fn with_tools(self, tools: Vec<AgentTool>) -> Self {
        self.template
            .lock()
            .expect("agent template poisoned")
            .initial
            .tools = tools;
        self
    }

    /// 模板快照（用于诊断）。
    #[must_use]
    pub fn template(&self) -> AgentOptions {
        self.template
            .lock()
            .expect("agent template poisoned")
            .clone()
    }

    /// 为一次请求构造运行时（含 transcript 解析与覆盖项）。
    ///
    /// 用 owned `request`（而不是 `&request`）是为了让 future 保持 `Send`：
    /// `AgentRequest` 含 `AgentTool`（`Send` 但非 `Sync`），`&AgentRequest` 不能跨 await。
    async fn prepare(&self, request: AgentRequest) -> Agent {
        let AgentRequest {
            messages,
            session_id,
            model,
            tools,
            system_prompt,
            system_prompt_sections,
        } = request;

        let mut options = self.template();
        if let Some(model) = model {
            options.initial.model = Some(model);
        }
        if let Some(tools) = tools {
            options.initial.tools = tools;
        }
        if let Some(prompt) = system_prompt {
            options.initial.system_prompt = Some(prompt);
        }

        let transcript = match (self.sessions.as_ref(), session_id.as_deref()) {
            (Some(store), Some(session)) => {
                let mut transcript = store.load(session).await.unwrap_or_default();
                transcript.extend(messages);
                transcript
            }
            _ => messages,
        };
        options.initial.messages = transcript;
        if let Some(shutdown) = &self.shutdown {
            options.shutdown_signal = Some(shutdown.force_signal());
        }
        let agent = Agent::new(options);
        for (name, value) in &system_prompt_sections {
            agent.set_system_prompt_section(name, value.as_deref());
        }
        agent
    }

    /// 跑一次无状态 run，返回本次新增的消息与汇总。
    pub async fn run(&self, request: AgentRequest) -> Result<AgentResponse, AgentError> {
        let session_id = request.session_id.clone().unwrap_or_default();
        let model = self.template().initial.model.clone().unwrap_or_default();
        let span = tracing::info_span!(
            "agent.request",
            "gen_ai.operation.name" = "invoke_agent",
            "agent.name" = "tower-agent",
            "agent.session_id" = %session_id,
            "agent.input.messages" = request.messages.len(),
            "agent.tools.count" = request.tools.as_ref().map_or(0, Vec::len),
            "gen_ai.request.model" = %model.id,
            "gen_ai.provider.name" = %model.provider,
        );
        async move { self.run_inner(request).await }
            .instrument(span)
            .await
    }

    async fn run_inner(&self, request: AgentRequest) -> Result<AgentResponse, AgentError> {
        let _guard = self.track_operation()?;
        let session = request.session_id.clone();
        let agent = self.prepare(request).await;
        let before = agent.state().messages.len();
        agent.continue_run().await?;

        let messages = agent.state().messages;
        let produced = messages
            .get(before.min(messages.len())..)
            .unwrap_or(&[])
            .to_vec();
        if let (Some(store), Some(session)) = (self.sessions.as_ref(), session.as_ref()) {
            store.save(session.clone(), messages).await;
        }
        let (text, usage, stop_reason) = summarize(&produced);
        Ok(AgentResponse {
            messages: produced,
            text,
            usage,
            stop_reason,
        })
    }

    /// 跑一次流式 run，返回事件流（`AgentEventStream`）。
    pub fn run_stream(&self, request: AgentRequest) -> AgentEventStream {
        let model = self.template().initial.model.clone().unwrap_or_default();
        let span = tracing::info_span!(
            "agent.request",
            "gen_ai.operation.name" = "invoke_agent",
            "agent.name" = "tower-agent",
            "agent.stream" = true,
            "agent.session_id" = %request.session_id.clone().unwrap_or_default(),
            "agent.input.messages" = request.messages.len(),
            "agent.tools.count" = request.tools.as_ref().map_or(0, Vec::len),
            "gen_ai.request.model" = %model.id,
            "gen_ai.provider.name" = %model.provider,
        );
        let guard = match self.track_operation() {
            Ok(guard) => guard,
            Err(error) => return failed_stream(&model, &error),
        };
        let (tx, rx) = mpsc::unbounded_channel::<AgentEvent>();
        // 消费者提前 drop 流时，取消底层 agent；父级 force_signal 也会联动取消。
        let local_cancel = CancellationToken::new();
        let agent_signal = CancellationToken::new();
        let watcher = {
            let local = local_cancel.clone();
            let signal = agent_signal.clone();
            let parent = self
                .shutdown
                .as_ref()
                .map(ShutdownCoordinator::force_signal);
            tokio::spawn(async move {
                match parent {
                    Some(parent) => {
                        tokio::select! {
                            () = parent.cancelled() => {}
                            () = local.cancelled() => {}
                        }
                    }
                    None => local.cancelled().await,
                }
                signal.cancel();
            })
        };
        let service = self.clone();
        tokio::spawn(async move {
            let _guard = guard;
            let session = request.session_id.clone();
            let model = service.template().initial.model.clone().unwrap_or_default();
            let agent = service.prepare(request).await;
            agent.set_shutdown_signal(Some(agent_signal));
            let mut subscription = agent.subscribe();

            let emitted = Arc::new(AtomicUsize::new(0));
            let forwarder = {
                let tx = tx.clone();
                let emitted = Arc::clone(&emitted);
                tokio::spawn(async move {
                    while let Some(event) = subscription.recv().await {
                        emitted.fetch_add(1, Ordering::SeqCst);
                        if tx.send(event).is_err() {
                            break;
                        }
                    }
                })
            };

            let result = agent.continue_run().await;
            let messages = agent.state().messages;
            if let (Some(store), Some(session)) = (service.sessions.as_ref(), session.as_ref()) {
                store.save(session.clone(), messages).await;
            }

            watcher.abort();
            let _ = watcher.await;
            // run 返回时所有事件都已 emit 并送达；停掉转发任务并关闭通道即可结束流。
            forwarder.abort();
            let _ = forwarder.await;
            if let Err(error) = result
                && emitted.load(Ordering::SeqCst) == 0
            {
                emit_failure(&tx, &model, &error);
            }
            drop(tx);
        }.instrument(span));
        Box::pin(CancelOnDrop {
            inner: Box::pin(ReceiverStream { rx }),
            cancel: local_cancel,
        })
    }

    fn track_operation(&self) -> Result<Option<ShutdownGuard>, AgentError> {
        self.shutdown
            .as_ref()
            .map(ShutdownCoordinator::track_operation)
            .transpose()
    }
}

impl Service<AgentRequest> for AgentService {
    type Response = AgentResponse;
    type Error = AgentError;
    type Future = BoxFuture<'static, Result<AgentResponse, AgentError>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self
            .shutdown
            .as_ref()
            .is_some_and(|shutdown| !shutdown.is_accepting())
        {
            return Poll::Ready(Err(AgentError::ShuttingDown));
        }
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: AgentRequest) -> Self::Future {
        let service = self.clone();
        Box::pin(async move { service.run(request).await })
    }
}

/// 流式 agent 服务：`Response = AgentEventStream`。
#[derive(Clone)]
pub struct AgentStreamService {
    inner: AgentService,
}

impl AgentStreamService {
    /// 用无状态服务构造。
    #[must_use]
    pub fn new(inner: AgentService) -> Self {
        Self { inner }
    }

    /// 通过内部服务接入宿主优雅停机。
    #[must_use]
    pub fn with_shutdown(mut self, shutdown: ShutdownCoordinator) -> Self {
        self.inner = self.inner.with_shutdown(shutdown);
        self
    }

    /// 无状态服务。
    #[must_use]
    pub fn inner(&self) -> &AgentService {
        &self.inner
    }
}

impl Service<AgentRequest> for AgentStreamService {
    type Response = AgentEventStream;
    type Error = AgentError;
    type Future = BoxFuture<'static, Result<AgentEventStream, AgentError>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: AgentRequest) -> Self::Future {
        if self
            .inner
            .shutdown()
            .is_some_and(|shutdown| !shutdown.is_accepting())
        {
            return Box::pin(async { Err(AgentError::ShuttingDown) });
        }
        let stream = self.inner.run_stream(request);
        Box::pin(async move { Ok(stream) })
    }
}

/// 池化 agent 服务：用信号量限制并发，`poll_ready` 负责取用配额（背压）。
pub struct AgentPool {
    service: AgentService,
    permits: Arc<Semaphore>,
    max: usize,
    permit: Option<OwnedSemaphorePermit>,
    pending: Option<BoxFuture<'static, Result<Option<OwnedSemaphorePermit>, AgentError>>>,
}

impl AgentPool {
    /// 用无状态服务与最大并发构造。
    #[must_use]
    pub fn new(service: AgentService, max_concurrency: usize) -> Self {
        let max = max_concurrency.max(1);
        Self {
            service,
            permits: Arc::new(Semaphore::new(max)),
            max,
            permit: None,
            pending: None,
        }
    }

    /// 通过内部服务接入宿主优雅停机。
    #[must_use]
    pub fn with_shutdown(mut self, shutdown: ShutdownCoordinator) -> Self {
        self.service = self.service.with_shutdown(shutdown);
        self
    }

    /// 最大并发。
    #[must_use]
    pub fn max_concurrency(&self) -> usize {
        self.max
    }

    /// 当前可用配额。
    #[must_use]
    pub fn available(&self) -> usize {
        self.permits.available_permits()
    }
}

impl Clone for AgentPool {
    fn clone(&self) -> Self {
        Self {
            service: self.service.clone(),
            permits: Arc::clone(&self.permits),
            max: self.max,
            permit: None,
            pending: None,
        }
    }
}

impl Service<AgentRequest> for AgentPool {
    type Response = AgentResponse;
    type Error = AgentError;
    type Future = BoxFuture<'static, Result<AgentResponse, AgentError>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self
            .service
            .shutdown()
            .is_some_and(|shutdown| !shutdown.is_accepting())
        {
            self.pending = None;
            return Poll::Ready(Err(AgentError::ShuttingDown));
        }
        if self.permit.is_some() {
            return Poll::Ready(Ok(()));
        }
        loop {
            if let Some(pending) = self.pending.as_mut() {
                match pending.as_mut().poll(cx) {
                    Poll::Ready(Ok(permit)) => {
                        self.permit = permit;
                        self.pending = None;
                        tracing::event!(
                                target: "tower_metrics",
                                tracing::Level::INFO,
                                { counter.agent_pool_queued = -1_i64 }
                        );
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Ready(Err(error)) => {
                        self.pending = None;
                        return Poll::Ready(Err(error));
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }
            match Arc::clone(&self.permits).try_acquire_owned() {
                Ok(permit) => {
                    self.permit = Some(permit);
                    return Poll::Ready(Ok(()));
                }
                Err(TryAcquireError::NoPermits) => {
                    tracing::event!(
                            target: "tower_metrics",
                            tracing::Level::INFO,
                            { counter.agent_pool_queued = 1_i64 }
                    );
                    let permits = Arc::clone(&self.permits);
                    let shutdown = self.service.shutdown().cloned();
                    self.pending = Some(Box::pin(async move {
                        match shutdown {
                            Some(shutdown) => {
                                let stop = shutdown.stop_signal();
                                tokio::select! {
                                    permit = permits.acquire_owned() => {
                                        permit.map(Some).map_err(|_| pool_closed())
                                    }
                                    _ = stop.cancelled() => {
                                        Err(AgentError::ShuttingDown)
                                    }
                                }
                            }
                            None => permits
                                .acquire_owned()
                                .await
                                .map(Some)
                                .map_err(|_| pool_closed()),
                        }
                    }));
                }
                Err(TryAcquireError::Closed) => return Poll::Ready(Err(pool_closed())),
            }
        }
    }

    fn call(&mut self, request: AgentRequest) -> Self::Future {
        let service = self.service.clone();
        let permit = self.permit.take();
        Box::pin(async move {
            let _permit = permit;
            tracing::event!(
                    target: "tower_metrics",
                    tracing::Level::INFO,
                    { counter.agent_pool_inflight = 1_i64 }
            );
            let result = service.run(request).await;
            tracing::event!(
                    target: "tower_metrics",
                    tracing::Level::INFO,
                    { counter.agent_pool_inflight = -1_i64 }
            );
            result
        })
    }
}

fn pool_closed() -> AgentError {
    AgentError::Loop("agent pool is closed".into())
}

/// 内存会话存储（进程内 `HashMap`）。
#[derive(Default)]
pub struct MemorySessionStore {
    sessions: Mutex<HashMap<String, Vec<AgentMessage>>>,
}

impl MemorySessionStore {
    /// 新建空存储。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前会话数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.sessions.lock().expect("session store poisoned").len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl SessionStore for MemorySessionStore {
    fn load(&self, session: &str) -> BoxFuture<'static, Option<Vec<AgentMessage>>> {
        let loaded = self
            .sessions
            .lock()
            .expect("session store poisoned")
            .get(session)
            .cloned();
        Box::pin(async move { loaded })
    }

    fn save(&self, session: String, messages: Vec<AgentMessage>) -> BoxFuture<'static, ()> {
        self.sessions
            .lock()
            .expect("session store poisoned")
            .insert(session, messages);
        Box::pin(async {})
    }
}

/// 消费者 drop 时取消底层 agent 的流包装。
struct CancelOnDrop {
    inner: AgentEventStream,
    cancel: CancellationToken,
}

impl Stream for CancelOnDrop {
    type Item = AgentEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().inner.as_mut().poll_next(cx)
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// `mpsc` 接收端的 [`Stream`] 包装。
struct ReceiverStream {
    rx: mpsc::UnboundedReceiver<AgentEvent>,
}

impl Stream for ReceiverStream {
    type Item = AgentEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().rx.poll_recv(cx)
    }
}

/// run 未产出任何事件就失败时，补一条失败 turn，保证流里有可观察结果。
fn emit_failure(tx: &mpsc::UnboundedSender<AgentEvent>, model: &Model, error: &AgentError) {
    let message = failure_message(model, &error.to_string(), StopReason::Error);
    let agent_message = AgentMessage::Message(Message::Assistant(Box::new(message)));
    let _ = tx.send(AgentEvent::AgentStart);
    let _ = tx.send(AgentEvent::MessageStart {
        message: agent_message.clone(),
    });
    let _ = tx.send(AgentEvent::MessageEnd {
        message: agent_message.clone(),
    });
    let _ = tx.send(AgentEvent::TurnEnd {
        message: agent_message.clone(),
        tool_results: Vec::new(),
    });
    let _ = tx.send(AgentEvent::AgentEnd {
        messages: vec![agent_message],
    });
}

fn failed_stream(model: &Model, error: &AgentError) -> AgentEventStream {
    let (tx, rx) = mpsc::unbounded_channel();
    emit_failure(&tx, model, error);
    Box::pin(ReceiverStream { rx })
}

#[cfg(test)]
mod cancel_on_drop_tests {
    use super::*;

    #[test]
    fn dropping_stream_cancels_token() {
        let cancel = CancellationToken::new();
        let stream = CancelOnDrop {
            inner: Box::pin(futures_util::stream::empty::<AgentEvent>()),
            cancel: cancel.clone(),
        };
        drop(stream);
        assert!(cancel.is_cancelled());
    }
}
