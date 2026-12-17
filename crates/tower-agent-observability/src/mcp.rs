//! MCP client transport wrapper that propagates W3C trace context.
//!
//! MCP carries trace context in request `params._meta` (`traceparent`, `tracestate`,
//! `baggage`), which works for both stdio and Streamable HTTP transports. The
//! wrapper also creates an `mcp.rpc` span around each outgoing message.

use async_trait::async_trait;
use serde_json::{Map, Value};
use tower_mcp::client::ClientTransport;
use tower_mcp::error::Result;
use tower_mcp::protocol::RequestId;
use tracing::Instrument as _;

/// Wraps a [`ClientTransport`] and injects the current W3C trace context.
#[derive(Debug, Clone)]
pub struct McpTraceTransport<T> {
    inner: T,
}

impl<T> McpTraceTransport<T> {
    /// Wrap a transport.
    pub fn new(inner: T) -> Self {
        Self { inner }
    }

    /// Access the wrapped transport.
    pub fn inner(&self) -> &T {
        &self.inner
    }
}

#[async_trait]
impl<T: ClientTransport> ClientTransport for McpTraceTransport<T> {
    async fn send(&mut self, message: &str) -> Result<()> {
        match peek_method(message) {
            Some(method) => {
                let span = tracing::info_span!("mcp.rpc", "mcp.method" = %method);
                async {
                    let message = inject_trace_meta(message);
                    self.inner.send(&message).await
                }
                .instrument(span)
                .await
            }
            None => self.inner.send(message).await,
        }
    }

    async fn recv(&mut self) -> Result<Option<String>> {
        self.inner.recv().await
    }

    fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }

    async fn close(&mut self) -> Result<()> {
        self.inner.close().await
    }

    async fn reset_session(&mut self) {
        self.inner.reset_session().await;
    }

    async fn end_session(&mut self) {
        self.inner.end_session().await;
    }

    async fn cancel_request(&mut self, request_id: &RequestId) -> Result<()> {
        self.inner.cancel_request(request_id).await
    }

    fn supports_session_recovery(&self) -> bool {
        self.inner.supports_session_recovery()
    }
}

fn peek_method(message: &str) -> Option<String> {
    serde_json::from_str::<Value>(message)
        .ok()
        .and_then(|value| value.get("method").and_then(Value::as_str).map(str::to_owned))
}

/// Inject trace fields into `params._meta`; returns the original message on failure.
fn inject_trace_meta(message: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(message) else {
        return message.to_owned();
    };
    let Some(params) = value.get_mut("params").and_then(Value::as_object_mut) else {
        return message.to_owned();
    };
    let meta = params
        .entry("_meta")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(meta) = meta.as_object_mut() else {
        return message.to_owned();
    };

    for (key, value) in current_trace_meta() {
        meta.insert(key, Value::String(value));
    }

    serde_json::to_string(&value).unwrap_or_else(|_| message.to_owned())
}

fn current_trace_meta() -> Vec<(String, String)> {
    let mut headers = tower_agent_provider::http::HttpHeaders::new();
    crate::layers::inject_current_context(&mut headers);
    headers
        .into_iter()
        .filter(|(key, _)| matches!(key.as_str(), "traceparent" | "tracestate" | "baggage"))
        .collect()
}
