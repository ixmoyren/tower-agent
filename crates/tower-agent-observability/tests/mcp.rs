//! MCP trace-context injection smoke test.

#![cfg(feature = "mcp")]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tower_agent_observability::{McpTraceTransport, ObservabilityConfig, Protocol, init};
use tower_mcp::client::ClientTransport;
use tower_mcp::error::Result;
use tower_mcp::protocol::RequestId;
use tracing::Instrument as _;

#[derive(Clone, Default)]
struct FakeTransport {
    sent: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl ClientTransport for FakeTransport {
    async fn send(&mut self, message: &str) -> Result<()> {
        self.sent.lock().expect("sent").push(message.to_owned());
        Ok(())
    }

    async fn recv(&mut self) -> Result<Option<String>> {
        Ok(None)
    }

    fn is_connected(&self) -> bool {
        true
    }

    async fn close(&mut self) -> Result<()> {
        Ok(())
    }

    async fn cancel_request(&mut self, _request_id: &RequestId) -> Result<()> {
        Ok(())
    }
}

#[test]
fn injects_traceparent_into_mcp_params_meta() {
    let config = ObservabilityConfig {
        otlp_enabled: false,
        endpoint: None,
        protocol: Protocol::HttpProtobuf,
        ..ObservabilityConfig::default()
    };
    let guard = init(config).expect("observability init");
    let fake = FakeTransport::default();
    let mut transport = McpTraceTransport::new(fake.clone());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let span = tracing::info_span!("agent.run");
        async {
            transport
                .send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo"}}"#)
                .await
                .expect("send");
        }
        .instrument(span)
        .await;
    });

    let sent = fake.sent.lock().expect("sent");
    let value: serde_json::Value = serde_json::from_str(&sent[0]).expect("json");
    let traceparent = value
        .pointer("/params/_meta/traceparent")
        .and_then(serde_json::Value::as_str);
    assert!(
        traceparent.is_some_and(|value| value.starts_with("00-")),
        "message: {}",
        sent[0]
    );
    assert_eq!(
        value.pointer("/params/name").and_then(serde_json::Value::as_str),
        Some("echo")
    );
    drop(guard);
}
