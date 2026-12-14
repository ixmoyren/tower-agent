//! Tower/provider layers that turn service calls into spans and inject trace context.

use std::time::Instant;

use futures_util::future::BoxFuture;
use opentelemetry::propagation::{Extractor, Injector};
use tower_agent_provider::http::{
    HttpError, HttpHeaders, HttpRequest, HttpResponse, HttpTransport,
};
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

/// Wraps any [`HttpTransport`] with an `http.client` span and W3C propagation.
///
/// The span contains the method, a query-less URL, the provider/model context and
/// status code. Request bodies are never recorded, so credentials and prompts do not
/// leak into traces.
#[derive(Debug, Clone)]
pub struct TraceTransport<T> {
    inner: T,
}

impl<T> TraceTransport<T> {
    /// Wrap a transport.
    pub fn new(inner: T) -> Self {
        Self { inner }
    }

    /// Access the wrapped transport.
    pub fn inner(&self) -> &T {
        &self.inner
    }
}

impl<T: HttpTransport> HttpTransport for TraceTransport<T> {
    fn send(
        &self,
        mut request: HttpRequest,
    ) -> BoxFuture<'static, Result<HttpResponse, HttpError>> {
        let inner = self.inner.clone();
        let method = request.method.clone();
        let url = redact_url(&request.url);
        let provider = request
            .context
            .as_ref()
            .map(|context| context.provider.clone())
            .unwrap_or_default();
        let model = request
            .context
            .as_ref()
            .map(|context| context.model.clone())
            .unwrap_or_default();
        let span = tracing::info_span!(
            "http.client",
            "otel.kind" = "client",
            "http.request.method" = %method,
            "url.full" = %url,
            "gen_ai.provider.name" = %provider,
            "gen_ai.request.model" = %model,
            "http.response.status_code" = tracing::field::Empty,
            "error.type" = tracing::field::Empty,
            "otel.status_code" = tracing::field::Empty,
        );

        Box::pin(
            async move {
                inject_current_context(&mut request.headers);
                let started = Instant::now();
                let result = inner.send(request).await;
                match &result {
                    Ok(response) => {
                        tracing::Span::current()
                            .record("http.response.status_code", response.status);
                        if response.status >= 500 {
                            tracing::Span::current().record("error.type", "http_5xx");
                            tracing::Span::current().record("otel.status_code", "ERROR");
                        } else if response.status >= 400 {
                            tracing::Span::current().record("error.type", "http_4xx");
                            tracing::Span::current().record("otel.status_code", "ERROR");
                        }
                    }
                    Err(error) => {
                        tracing::Span::current().record("error.type", "transport");
                        tracing::Span::current().record("otel.status_code", "ERROR");
                        tracing::debug!(
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            retryable = error.retryable,
                            "provider http request failed"
                        );
                    }
                }
                result
            }
            .instrument(span),
        )
    }
}

/// Strip query strings (which may contain keys) before putting a URL in a span.
fn redact_url(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

/// Inject the current OpenTelemetry context into provider headers.
pub fn inject_current_context(headers: &mut HttpHeaders) {
    let context = tracing::Span::current().context();
    opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&context, &mut HeaderInjector(headers));
    });
}

/// Extract an upstream W3C context from HTTP headers.
#[must_use]
pub fn extract_context(headers: &HttpHeaders) -> opentelemetry::Context {
    opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.extract(&HeaderExtractor(headers))
    })
}

struct HeaderInjector<'a>(&'a mut HttpHeaders);

impl Injector for HeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        self.0.insert(key.to_owned(), value);
    }
}

struct HeaderExtractor<'a>(&'a HttpHeaders);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }
}
