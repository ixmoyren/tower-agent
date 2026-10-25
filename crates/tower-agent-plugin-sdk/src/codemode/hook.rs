//! 两个 codemode 解释器共用的脚本 Hook 注册表。

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// 以 `tool_call` 或 `tool_result` 暴露给脚本的 Hook 事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptHookEvent {
    /// 在工具调用开始前运行。
    ToolCall,
    /// 对每个工具结果运行。
    ToolResult,
}

impl ScriptHookEvent {
    /// 脚本侧使用的稳定协议名称。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
        }
    }

    /// 解析脚本侧传入的事件名称。
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "tool_call" => Some(Self::ToolCall),
            "tool_result" => Some(Self::ToolResult),
            _ => None,
        }
    }
}

impl fmt::Display for ScriptHookEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 调用一个脚本函数的解释器适配器。
pub trait ScriptHookHandler: Send + Sync + 'static {
    /// 使用 JSON 载荷调用脚本处理器。
    fn invoke(
        &self,
        event: ScriptHookEvent,
        payload: Value,
    ) -> BoxFuture<'static, Result<Value, String>>;
}

/// 调用已注册脚本 Hook 时发生的失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScriptHookError {
    /// 处理器超过实际耗时预算。
    #[error("hook `{owner}` for `{event}` timed out after {timeout_ms} ms")]
    Timeout {
        /// 注册 Hook 的脚本所有者。
        owner: String,
        /// Hook 事件。
        event: ScriptHookEvent,
        /// 配置的超时时间。
        timeout_ms: u64,
    },
    /// 调用方取消了 Hook 执行。
    #[error("hook `{owner}` for `{event}` was cancelled")]
    Cancelled {
        /// 注册 Hook 的脚本所有者。
        owner: String,
        /// Hook 事件。
        event: ScriptHookEvent,
    },
    /// 解释器或脚本返回错误。
    #[error("hook `{owner}` for `{event}` failed: {message}")]
    Failed {
        /// 注册 Hook 的脚本所有者。
        owner: String,
        /// Hook 事件。
        event: ScriptHookEvent,
        /// 解释器错误文本。
        message: String,
    },
}

/// 一个 Hook 结果，并标记其注册所有者。
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptHookResult {
    /// 脚本所有者，通常是 `engine:name`。
    pub owner: String,
    /// 脚本返回的 JSON 值。
    pub value: Result<Value, ScriptHookError>,
}

#[derive(Clone)]
struct HookEntry {
    handler: Arc<dyn ScriptHookHandler>,
}

#[derive(Clone)]
struct RegistryInner {
    entries: BTreeMap<(String, ScriptHookEvent), HookEntry>,
}

/// monty 与 JavaScript 脚本共用、作用域为会话的注册表。
#[derive(Clone)]
pub struct ScriptHookRegistry {
    inner: Arc<Mutex<RegistryInner>>,
    timeout: Duration,
}

impl Default for ScriptHookRegistry {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(RegistryInner {
                entries: BTreeMap::new(),
            })),
            timeout: Duration::from_secs(5),
        }
    }
}

impl ScriptHookRegistry {
    /// 构造空注册表，每个 Hook 默认超时 5 秒。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 替换每个 Hook 的超时时间。
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// 为指定脚本所有者和事件注册或替换处理器。
    pub fn register(
        &self,
        owner: impl Into<String>,
        event: ScriptHookEvent,
        handler: Arc<dyn ScriptHookHandler>,
    ) {
        self.inner
            .lock()
            .expect("script hook registry poisoned")
            .entries
            .insert((owner.into(), event), HookEntry { handler });
    }

    /// 删除指定脚本拥有的全部 Hook，并返回删除数量。
    pub fn unregister_owner(&self, owner: &str) -> usize {
        let mut inner = self.inner.lock().expect("script hook registry poisoned");
        let before = inner.entries.len();
        inner
            .entries
            .retain(|(registered_owner, _), _| registered_owner != owner);
        before - inner.entries.len()
    }

    /// 已注册 Hook 的数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .expect("script hook registry poisoned")
            .entries
            .len()
    }

    /// 是否没有注册任何 Hook。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 按稳定所有者顺序调用 `event` 的全部 Hook。
    pub async fn invoke(
        &self,
        event: ScriptHookEvent,
        payload: Value,
        cancellation: Option<CancellationToken>,
    ) -> Vec<ScriptHookResult> {
        let entries = self
            .inner
            .lock()
            .expect("script hook registry poisoned")
            .entries
            .iter()
            .filter(|((_, registered_event), _)| *registered_event == event)
            .map(|((owner, _), entry)| (owner.clone(), Arc::clone(&entry.handler)))
            .collect::<Vec<_>>();
        let mut results = Vec::with_capacity(entries.len());
        for (owner, handler) in entries {
            let future = handler.invoke(event, payload.clone());
            let timeout = tokio::time::sleep(self.timeout);
            tokio::pin!(future, timeout);
            let value = match cancellation.as_ref() {
                Some(cancel) => {
                    tokio::select! {
                        _ = cancel.cancelled() => Err(ScriptHookError::Cancelled {
                            owner: owner.clone(),
                            event,
                        }),
                        _ = &mut timeout => Err(ScriptHookError::Timeout {
                            owner: owner.clone(),
                            event,
                            timeout_ms: self.timeout.as_millis() as u64,
                        }),
                        result = &mut future => result.map_err(|message| ScriptHookError::Failed {
                            owner: owner.clone(),
                            event,
                            message,
                        }),
                    }
                }
                None => {
                    tokio::select! {
                        _ = &mut timeout => Err(ScriptHookError::Timeout {
                            owner: owner.clone(),
                            event,
                            timeout_ms: self.timeout.as_millis() as u64,
                        }),
                        result = &mut future => result.map_err(|message| ScriptHookError::Failed {
                            owner: owner.clone(),
                            event,
                            message,
                        }),
                    }
                }
            };
            results.push(ScriptHookResult { owner, value });
        }
        results
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    struct Handler {
        value: Value,
        calls: Arc<AtomicUsize>,
    }

    impl ScriptHookHandler for Handler {
        fn invoke(
            &self,
            _event: ScriptHookEvent,
            _payload: Value,
        ) -> BoxFuture<'static, Result<Value, String>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let value = self.value.clone();
            Box::pin(async move { Ok(value) })
        }
    }

    #[tokio::test]
    async fn invokes_only_matching_events_and_unregisters_by_owner() {
        let calls = Arc::new(AtomicUsize::new(0));
        let registry = ScriptHookRegistry::new();
        registry.register(
            "monty:demo",
            ScriptHookEvent::ToolCall,
            Arc::new(Handler {
                value: serde_json::json!({ "ok": true }),
                calls: Arc::clone(&calls),
            }),
        );
        registry.register(
            "js:demo",
            ScriptHookEvent::ToolResult,
            Arc::new(Handler {
                value: serde_json::json!("result"),
                calls: Arc::clone(&calls),
            }),
        );

        let results = registry
            .invoke(ScriptHookEvent::ToolCall, serde_json::json!({}), None)
            .await;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].owner, "monty:demo");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        assert_eq!(registry.unregister_owner("monty:demo"), 1);
        assert_eq!(registry.len(), 1);
    }

    #[tokio::test]
    async fn timeout_and_cancellation_are_explicit() {
        struct Slow;
        impl ScriptHookHandler for Slow {
            fn invoke(
                &self,
                _event: ScriptHookEvent,
                _payload: Value,
            ) -> BoxFuture<'static, Result<Value, String>> {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok(Value::Null)
                })
            }
        }

        let registry = ScriptHookRegistry::new().with_timeout(Duration::from_millis(5));
        registry.register("slow", ScriptHookEvent::ToolCall, Arc::new(Slow));
        let timed = registry
            .invoke(ScriptHookEvent::ToolCall, Value::Null, None)
            .await;
        assert!(matches!(
            timed[0].value,
            Err(ScriptHookError::Timeout { .. })
        ));

        let cancel = CancellationToken::new();
        cancel.cancel();
        let cancelled = registry
            .invoke(ScriptHookEvent::ToolCall, Value::Null, Some(cancel))
            .await;
        assert!(matches!(
            cancelled[0].value,
            Err(ScriptHookError::Cancelled { .. })
        ));
    }
}
