//! Observability configuration and environment-variable parsing.

use std::{path::PathBuf, time::Duration};

/// Default local log filter: lifecycle at `info`, tower-agent internals at `debug`.
pub const DEFAULT_LOG_FILTER: &str = "info,tower_agent=debug";

/// OTLP transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// OTLP/HTTP with protobuf encoding (default; works without a Tokio runtime).
    HttpProtobuf,
    /// OTLP/gRPC over tonic (requires the `otlp-grpc` feature and a Tokio runtime).
    Grpc,
}

impl Protocol {
    /// Parse `OTEL_EXPORTER_OTLP_PROTOCOL` values.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "http/protobuf" | "http-proto" | "http" => Some(Self::HttpProtobuf),
            "grpc" => Some(Self::Grpc),
            _ => None,
        }
    }

    /// Stable config string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HttpProtobuf => "http/protobuf",
            Self::Grpc => "grpc",
        }
    }
}

/// Trace sampling strategy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sampling {
    /// Follow the upstream decision, or apply a trace-id ratio at the root.
    ParentBased(f64),
    /// Sample every trace.
    AlwaysOn,
    /// Drop every trace.
    AlwaysOff,
}

impl Sampling {
    fn validate(self) -> Result<(), String> {
        match self {
            Self::ParentBased(ratio) if !(0.0..=1.0).contains(&ratio) || !ratio.is_finite() => {
                Err(format!("sampling ratio must be in [0, 1], got {ratio}"))
            }
            _ => Ok(()),
        }
    }

    #[cfg(feature = "otlp")]
    pub(crate) fn to_sdk(self) -> opentelemetry_sdk::trace::Sampler {
        use opentelemetry_sdk::trace::Sampler;
        match self {
            Self::ParentBased(ratio) => {
                Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(ratio)))
            }
            Self::AlwaysOn => Sampler::AlwaysOn,
            Self::AlwaysOff => Sampler::AlwaysOff,
        }
    }
}

impl Default for Sampling {
    fn default() -> Self {
        Self::ParentBased(0.1)
    }
}

/// Log output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    /// Human-readable single-line text.
    Text,
    /// Newline-delimited JSON.
    Json,
}

impl LogFormat {
    /// Parse `text` / `json`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "text" | "pretty" | "plain" => Some(Self::Text),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

/// Local log configuration.
#[derive(Debug, Clone)]
pub struct LogConfig {
    /// `EnvFilter` expression. Defaults to [`DEFAULT_LOG_FILTER`].
    pub filter: String,
    /// Text or JSON.
    pub format: LogFormat,
    /// Rolling file target. `None` writes to stderr (TUI hosts should always set a
    /// file so diagnostics do not corrupt the terminal).
    pub file: Option<PathBuf>,
    /// Also export logs over OTLP (requires the `otlp-logs` feature).
    pub otlp: bool,
    /// Keep at most this many daily files. `None` keeps all files.
    pub max_files: Option<usize>,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            filter: std::env::var("RUST_LOG").unwrap_or_else(|_| DEFAULT_LOG_FILTER.to_owned()),
            format: LogFormat::Text,
            file: None,
            otlp: false,
            max_files: None,
        }
    }
}

/// Full observability configuration.
#[derive(Debug, Clone)]
pub struct ObservabilityConfig {
    /// `service.name` resource attribute.
    pub service_name: String,
    /// `service.version` resource attribute.
    pub service_version: String,
    /// Optional `deployment.environment.name`.
    pub environment: Option<String>,
    /// OTLP endpoint. `None` lets the OTLP SDK read its standard environment vars.
    pub endpoint: Option<String>,
    /// Build OTLP exporters. `false` keeps local logging but avoids network export.
    pub otlp_enabled: bool,
    /// OTLP transport.
    pub protocol: Protocol,
    /// Trace sampler.
    pub sampling: Sampling,
    /// Export / flush timeout hint.
    pub export_timeout: Duration,
    /// Span attribute limits.
    pub max_attributes_per_span: u32,
    /// Span event limits.
    pub max_events_per_span: u32,
    /// Local logs.
    pub log: LogConfig,
    /// Capture prompts and tool arguments/results in span attributes.
    pub content_capture: bool,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        let protocol = std::env::var("OTEL_EXPORTER_OTLP_PROTOCOL")
            .ok()
            .and_then(|value| Protocol::parse(&value))
            .unwrap_or(Protocol::HttpProtobuf);
        let sampling = parse_sampler_env();
        Self {
            service_name: std::env::var("OTEL_SERVICE_NAME")
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "tower-agent".to_owned()),
            service_version: env!("CARGO_PKG_VERSION").to_owned(),
            environment: std::env::var("OTEL_RESOURCE_ATTRIBUTES")
                .ok()
                .and_then(|attributes| {
                    resource_attribute(&attributes, "deployment.environment.name")
                })
                .or_else(|| std::env::var("TOWER_AGENT_ENV").ok())
                .filter(|value| !value.is_empty()),
            endpoint: std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
                .ok()
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    std::env::var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
                        .ok()
                        .filter(|value| !value.is_empty())
                }),
            otlp_enabled: true,
            protocol,
            sampling,
            export_timeout: Duration::from_secs(5),
            max_attributes_per_span: 128,
            max_events_per_span: 32,
            log: LogConfig::default(),
            content_capture: env_flag("TOWER_AGENT_OTEL_CONTENT"),
        }
    }
}

impl ObservabilityConfig {
    /// Validate config before building any exporter.
    pub fn validate(&self) -> Result<(), crate::ObservabilityError> {
        if self.service_name.trim().is_empty() {
            return Err(crate::ObservabilityError::Config(
                "service_name must not be empty".to_owned(),
            ));
        }
        self.sampling
            .validate()
            .map_err(crate::ObservabilityError::Config)?;
        if self.protocol == Protocol::Grpc && !cfg!(feature = "otlp-grpc") {
            return Err(crate::ObservabilityError::Config(
                "OTLP/gRPC requires the `otlp-grpc` feature".to_owned(),
            ));
        }
        Ok(())
    }

    /// Apply common CLI options without duplicating environment parsing in the host.
    #[must_use]
    pub fn with_log_file(mut self, file: Option<PathBuf>) -> Self {
        self.log.file = file;
        self
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|value| matches!(value.trim(), "1" | "true" | "TRUE" | "yes" | "on"))
}

fn resource_attribute(attributes: &str, key: &str) -> Option<String> {
    attributes.split(',').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name.trim() == key).then(|| value.trim().to_owned())
    })
}

fn parse_sampler_env() -> Sampling {
    let sampler = std::env::var("OTEL_TRACES_SAMPLER")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let ratio = std::env::var("OTEL_TRACES_SAMPLER_ARG")
        .ok()
        .and_then(|value| value.parse::<f64>().ok());
    match sampler.as_str() {
        "always_on" => Sampling::AlwaysOn,
        "always_off" => Sampling::AlwaysOff,
        "traceidratio" => Sampling::ParentBased(ratio.unwrap_or(1.0)),
        "parentbased_traceidratio" => Sampling::ParentBased(ratio.unwrap_or(0.1)),
        "parentbased_always_on" | "" => Sampling::ParentBased(ratio.unwrap_or(0.1)),
        "parentbased_always_off" => Sampling::AlwaysOff,
        _ => Sampling::ParentBased(ratio.unwrap_or(0.1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_protocol_and_log_format() {
        assert_eq!(
            Protocol::parse("http/protobuf"),
            Some(Protocol::HttpProtobuf)
        );
        assert_eq!(Protocol::parse("GRPC"), Some(Protocol::Grpc));
        assert_eq!(Protocol::parse("nope"), None);
        assert_eq!(LogFormat::parse("json"), Some(LogFormat::Json));
        assert_eq!(LogFormat::parse("text"), Some(LogFormat::Text));
    }

    #[test]
    fn validates_sampling_ratio() {
        assert!(Sampling::ParentBased(0.0).validate().is_ok());
        assert!(Sampling::ParentBased(1.0).validate().is_ok());
        assert!(Sampling::ParentBased(1.5).validate().is_err());
        assert!(Sampling::ParentBased(f64::NAN).validate().is_err());
    }

    #[test]
    fn parses_resource_attributes() {
        assert_eq!(
            resource_attribute(
                "service.name=x,deployment.environment.name=prod",
                "deployment.environment.name"
            ),
            Some("prod".to_owned())
        );
        assert_eq!(resource_attribute("a=b", "missing"), None);
    }
}
