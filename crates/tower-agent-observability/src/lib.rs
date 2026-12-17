//! Optional observability for `tower-agent`.
//!
//! This crate is only compiled when a host enables the `observability` feature on
//! `tower-agent` (or depends on it directly). Engine crates emit `tracing` spans and
//! metric events; this crate turns them into local structured logs and/or OTLP
//! telemetry. Keeping the exporter here means a default build pays neither the
//! dependency nor the background-thread cost.
//!
//! # Quick start
//!
//! ```no_run
//! use tower_agent_observability::{init, ObservabilityConfig};
//!
//! let guard = init(ObservabilityConfig::default()).expect("observability init");
//! // ... run agents ...
//! drop(guard); // flushes spans/metrics/logs with a bounded timeout
//! ```
//!
//! # Performance notes
//!
//! - OTLP uses the SDK's batch exporter and periodic metric reader; the request path
//!   never writes or flushes telemetry synchronously.
//! - Oversized/stale telemetry is dropped by the bounded queues, not retried in-line.
//! - Content capture is opt-in via [`ObservabilityConfig::content_capture`].

mod config;
#[cfg(feature = "otlp")]
pub mod layers;
#[cfg(feature = "fmt")]
mod logging;
#[cfg(feature = "otlp")]
mod otel;
#[cfg(feature = "mcp")]
mod mcp;
pub mod semconv;

#[cfg(feature = "otlp")]
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt as _;

pub use config::{
    DEFAULT_LOG_FILTER, LogConfig, LogFormat, ObservabilityConfig, Protocol, Sampling,
};
#[cfg(feature = "otlp")]
pub use layers::TraceTransport;
#[cfg(feature = "mcp")]
pub use mcp::McpTraceTransport;

/// Errors returned while building the observability pipeline.
#[derive(Debug, thiserror::Error)]
pub enum ObservabilityError {
    /// The global `tracing` subscriber was already installed.
    #[error("tracing subscriber is already installed")]
    AlreadyInstalled,
    /// Invalid configuration (bad ratio, unsupported protocol, ...).
    #[error("invalid observability configuration: {0}")]
    Config(String),
    /// Could not build or install a local log writer.
    #[error("log setup failed: {0}")]
    Log(String),
    /// Could not build an OTLP exporter or SDK provider.
    #[error("OTLP setup failed: {0}")]
    Otlp(String),
}

/// Keeps the telemetry pipeline alive and flushes it on drop.
///
/// The guard must outlive the agent runtime. Dropping it performs a bounded
/// `force_flush`/`shutdown`; failures are logged and never panic.
pub struct ObservabilityGuard {
    #[cfg(feature = "otlp")]
    tracer_provider: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
    #[cfg(feature = "otlp")]
    meter_provider: Option<opentelemetry_sdk::metrics::SdkMeterProvider>,
    #[cfg(feature = "otlp-logs")]
    logger_provider: Option<opentelemetry_sdk::logs::SdkLoggerProvider>,
    #[cfg(feature = "fmt")]
    _log_guard: Option<tracing_appender::non_blocking::WorkerGuard>,
    _private: (),
}

impl std::fmt::Debug for ObservabilityGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObservabilityGuard").finish_non_exhaustive()
    }
}

impl ObservabilityGuard {
    /// Flush pending telemetry. Safe to call multiple times; drop runs it again.
    pub fn shutdown(&self) {
        #[cfg(feature = "otlp")]
        {
            if let Some(provider) = &self.tracer_provider
                && let Err(error) = provider.force_flush()
            {
                tracing::warn!(%error, "otel: trace force_flush failed");
            }
            if let Some(provider) = &self.meter_provider
                && let Err(error) = provider.force_flush()
            {
                tracing::warn!(%error, "otel: metric force_flush failed");
            }
        }
        #[cfg(feature = "otlp-logs")]
        if let Some(provider) = &self.logger_provider
            && let Err(error) = provider.force_flush()
        {
            tracing::warn!(%error, "otel: log force_flush failed");
        }
    }
}

impl Drop for ObservabilityGuard {
    fn drop(&mut self) {
        self.shutdown();
        #[cfg(feature = "otlp")]
        {
            if let Some(provider) = self.tracer_provider.take()
                && let Err(error) =
                    provider.shutdown_with_timeout(std::time::Duration::from_secs(5))
            {
                eprintln!("otel: tracer provider shutdown failed: {error}");
            }
            if let Some(provider) = self.meter_provider.take()
                && let Err(error) =
                    provider.shutdown_with_timeout(std::time::Duration::from_secs(5))
            {
                eprintln!("otel: meter provider shutdown failed: {error}");
            }
        }
        #[cfg(feature = "otlp-logs")]
        if let Some(provider) = self.logger_provider.take()
            && let Err(error) = provider.shutdown_with_timeout(std::time::Duration::from_secs(5))
        {
            eprintln!("otel: logger provider shutdown failed: {error}");
        }
    }
}

/// Install the observability pipeline.
///
/// This calls `tracing::subscriber::set_global_default`, so it can only be used once
/// per process. Library embedders that already installed a subscriber should compose
/// their own layers instead; this function is intended for CLI/server entry points.
pub fn init(config: ObservabilityConfig) -> Result<ObservabilityGuard, ObservabilityError> {
    config.validate()?;

    #[cfg(feature = "fmt")]
    let (fmt_layer, log_guard) = logging::fmt_layer(&config.log)?;
    #[cfg(not(feature = "fmt"))]
    #[allow(unused_variables)]
    let (fmt_layer, log_guard): (
        Option<Box<dyn tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync>>,
        Option<()>,
    ) = (None, None);

    tower_agent_core::observability::set_content_capture(config.content_capture);

    #[cfg(feature = "fmt")]
    if let Err(error) = tracing_log::LogTracer::init() {
        // A host may have installed a `log` logger already; keep going.
        tracing::debug!(%error, "tracing-log bridge was not installed");
    }

    let subscriber = tracing_subscriber::registry().with(fmt_layer);

    #[cfg(feature = "otlp")]
    let otel = otel::build(&config)?;

    #[cfg(feature = "otlp")]
    tower_agent_core::observability::set_trace_context_provider(|| {
        let mut headers = tower_agent_provider::http::HttpHeaders::new();
        layers::inject_current_context(&mut headers);
        let data = tower_agent_core::observability::TraceContextData {
            traceparent: headers.remove("traceparent"),
            tracestate: headers.remove("tracestate"),
            baggage: headers.remove("baggage"),
        };
        (!data.is_empty()).then_some(data)
    });

    #[cfg(feature = "otlp")]
    let subscriber = {
        let targets = tracing_subscriber::filter::Targets::new()
            .with_target("tower_agent", tracing::level_filters::LevelFilter::TRACE)
            .with_target(
                "tower_agent_observability",
                tracing::level_filters::LevelFilter::TRACE,
            );
        subscriber.with(
            tracing_opentelemetry::layer()
                .with_tracer(otel.tracer.clone())
                .with_filter(targets),
        )
    };
    #[cfg(feature = "otlp")]
    let subscriber = subscriber.with(tracing_opentelemetry::MetricsLayer::new(
        otel.meter_provider.clone(),
    ));

    #[cfg(all(feature = "otlp", feature = "otlp-logs"))]
    let subscriber = {
        let log_layer = otel.logger_provider.as_ref().map(|provider| {
            let targets = tracing_subscriber::filter::Targets::new()
                .with_target("tower_agent", tracing::level_filters::LevelFilter::INFO)
                .with_target(
                    "tower_agent_observability",
                    tracing::level_filters::LevelFilter::INFO,
                );
            opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(provider)
                .with_filter(targets)
        });
        subscriber.with(log_layer)
    };

    tracing::subscriber::set_global_default(subscriber).map_err(|error| {
        eprintln!("observability subscriber already installed: {error}");
        ObservabilityError::AlreadyInstalled
    })?;

    #[cfg(feature = "otlp")]
    let (tracer_provider, meter_provider) = (Some(otel.tracer_provider), Some(otel.meter_provider));
    #[cfg(feature = "otlp-logs")]
    let logger_provider = otel.logger_provider;

    Ok(ObservabilityGuard {
        #[cfg(feature = "otlp")]
        tracer_provider,
        #[cfg(feature = "otlp")]
        meter_provider,
        #[cfg(feature = "otlp-logs")]
        logger_provider,
        #[cfg(feature = "fmt")]
        _log_guard: log_guard,
        _private: (),
    })
}
