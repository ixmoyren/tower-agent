//! Observability integration smoke test.

use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use tower_agent_observability::{
    LogConfig, LogFormat, ObservabilityConfig, Protocol, Sampling, TraceTransport, init,
};
use tower_agent_provider::http::{
    HttpError, HttpHeaders, HttpRequest, HttpResponse, HttpTransport,
};
use tracing::Instrument as _;

#[derive(Clone, Default)]
struct FakeTransport {
    seen: Arc<Mutex<Option<HttpHeaders>>>,
}

impl HttpTransport for FakeTransport {
    fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpResponse, HttpError>> {
        let seen = Arc::clone(&self.seen);
        Box::pin(async move {
            *seen.lock().expect("seen") = Some(request.headers);
            Ok(HttpResponse {
                status: 200,
                headers: HttpHeaders::new(),
                body: Box::pin(futures_util::stream::empty()),
            })
        })
    }
}

#[test]
fn local_logging_and_http_trace_propagation_work() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log_path = dir.path().join("tower-agent.log");
    let config = ObservabilityConfig {
        service_name: "tower-agent-test".to_owned(),
        otlp_enabled: false,
        protocol: Protocol::HttpProtobuf,
        sampling: Sampling::AlwaysOn,
        log: LogConfig {
            filter: "info,tower_agent=debug".to_owned(),
            format: LogFormat::Text,
            file: Some(log_path.clone()),
            otlp: false,
            max_files: Some(2),
        },
        ..ObservabilityConfig::default()
    };
    let guard = init(config).expect("observability init");
    tracing::info!(target: "tower_agent::test", "hello observability");

    let fake = FakeTransport::default();
    let transport = TraceTransport::new(fake.clone());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let span = tracing::info_span!("agent.run");
        let request = HttpRequest {
            method: "POST".to_owned(),
            url: "https://example.test/v1/messages?key=secret".to_owned(),
            headers: HttpHeaders::new(),
            body: b"{}".to_vec(),
            context: None,
        };
        async { transport.send(request).await }
            .instrument(span)
            .await
            .expect("send");
    });

    let sandbox_context = runtime.block_on(async {
        let span = tracing::info_span!(target: "tower_agent::test", "sandbox.exec");
        async { tower_agent_core::observability::trace_context() }
            .instrument(span)
            .await
    });
    let sandbox_context = sandbox_context.expect("sandbox trace context");
    assert!(
        sandbox_context
            .traceparent
            .as_deref()
            .is_some_and(|value| value.starts_with("00-")),
        "context: {sandbox_context:?}"
    );
    assert!(
        sandbox_context
            .to_json()
            .is_some_and(|json| json.contains("traceparent"))
    );

    let headers = fake.seen.lock().expect("seen").clone().expect("headers");
    assert!(
        headers.contains_key("traceparent"),
        "expected W3C traceparent, got {headers:?}"
    );
    assert!(
        !headers
            .get("traceparent")
            .is_some_and(|value| value.contains("secret")),
        "traceparent must not contain secrets"
    );
    drop(guard);
    let logs = std::fs::read_dir(dir.path())
        .expect("log dir")
        .filter_map(Result::ok)
        .map(|entry| std::fs::read_to_string(entry.path()).unwrap_or_default())
        .collect::<String>();
    assert!(logs.contains("hello observability"), "logs: {logs}");
}
