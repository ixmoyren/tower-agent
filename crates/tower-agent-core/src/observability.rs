//! Process-wide observability switches shared by engine crates.
//!
//! These switches are set once by the host's telemetry initializer. They are
//! deliberately simple atomics so hot paths can check them without allocating or
//! depending on the OpenTelemetry SDK.

use std::sync::atomic::{AtomicBool, Ordering};

static CONTENT_CAPTURE: AtomicBool = AtomicBool::new(false);

/// Enable/disable prompt/tool-content capture. Off by default.
pub fn set_content_capture(enabled: bool) {
    CONTENT_CAPTURE.store(enabled, Ordering::Relaxed);
}

/// Whether content capture is enabled.
#[must_use]
pub fn content_capture() -> bool {
    CONTENT_CAPTURE.load(Ordering::Relaxed)
}

/// W3C trace context captured at a host boundary and passed into a sandbox/guest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraceContextData {
    /// W3C `traceparent`.
    pub traceparent: Option<String>,
    /// W3C `tracestate`.
    pub tracestate: Option<String>,
    /// W3C `baggage`.
    pub baggage: Option<String>,
}

impl TraceContextData {
    /// Whether no propagation fields are present.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.traceparent.is_none() && self.tracestate.is_none() && self.baggage.is_none()
    }

    /// Environment variables for WASI guests.
    #[must_use]
    pub fn envs(&self) -> Vec<(String, String)> {
        let mut values = Vec::new();
        if let Some(value) = &self.traceparent {
            values.push(("TRACEPARENT".to_owned(), value.clone()));
        }
        if let Some(value) = &self.tracestate {
            values.push(("TRACESTATE".to_owned(), value.clone()));
        }
        if let Some(value) = &self.baggage {
            values.push(("BAGGAGE".to_owned(), value.clone()));
        }
        values
    }

    /// JSON object used by codemode guests.
    #[must_use]
    pub fn to_json(&self) -> Option<String> {
        let mut object = serde_json::Map::new();
        if let Some(value) = &self.traceparent {
            object.insert("traceparent".to_owned(), serde_json::Value::String(value.clone()));
        }
        if let Some(value) = &self.tracestate {
            object.insert("tracestate".to_owned(), serde_json::Value::String(value.clone()));
        }
        if let Some(value) = &self.baggage {
            object.insert("baggage".to_owned(), serde_json::Value::String(value.clone()));
        }
        (!object.is_empty()).then(|| serde_json::Value::Object(object).to_string())
    }
}

type TraceContextProvider = Box<dyn Fn() -> Option<TraceContextData> + Send + Sync>;

static TRACE_CONTEXT_PROVIDER: std::sync::OnceLock<TraceContextProvider> =
    std::sync::OnceLock::new();

/// Install the process-wide trace-context provider (called by the telemetry layer).
///
/// Returns `false` if a provider was already installed.
pub fn set_trace_context_provider(
    provider: impl Fn() -> Option<TraceContextData> + Send + Sync + 'static,
) -> bool {
    TRACE_CONTEXT_PROVIDER.set(Box::new(provider)).is_ok()
}

/// Capture the current trace context, if a provider is installed.
#[must_use]
pub fn trace_context() -> Option<TraceContextData> {
    TRACE_CONTEXT_PROVIDER
        .get()
        .and_then(|provider| provider())
        .filter(|context| !context.is_empty())
}

#[cfg(test)]
mod tests {
    use super::TraceContextData;

    #[test]
    fn trace_context_serializes_to_env_and_json() {
        let context = TraceContextData {
            traceparent: Some("00-abc-def-01".to_owned()),
            tracestate: Some("a=b".to_owned()),
            baggage: None,
        };
        assert_eq!(
            context.envs(),
            vec![
                ("TRACEPARENT".to_owned(), "00-abc-def-01".to_owned()),
                ("TRACESTATE".to_owned(), "a=b".to_owned()),
            ]
        );
        let json = context.to_json().expect("json");
        assert!(json.contains("traceparent"));
        assert!(!json.contains("baggage"));
        assert!(TraceContextData::default().is_empty());
    }
}
