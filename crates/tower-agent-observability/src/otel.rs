//! OTel SDK pipeline construction.
//!
//! The layer types are intentionally built by the caller (`lib.rs`) so that
//! `tracing-opentelemetry` can infer the final layered subscriber type. This module
//! only owns providers/exporters and resource/sampler configuration.

use std::time::Duration;

use opentelemetry::KeyValue;
use opentelemetry_sdk::{
    Resource,
    metrics::SdkMeterProvider,
    trace::{SdkTracerProvider, SpanLimits},
};

use crate::{
    ObservabilityError,
    config::{ObservabilityConfig, Protocol},
};

pub(crate) struct OtelProviders {
    pub tracer_provider: SdkTracerProvider,
    pub tracer: opentelemetry_sdk::trace::Tracer,
    pub meter_provider: SdkMeterProvider,
    #[cfg(feature = "otlp-logs")]
    pub logger_provider: Option<opentelemetry_sdk::logs::SdkLoggerProvider>,
}

fn resource(config: &ObservabilityConfig) -> Resource {
    let mut attributes = Vec::new();
    if let Some(environment) = &config.environment {
        attributes.push(KeyValue::new(
            "deployment.environment.name",
            environment.clone(),
        ));
    }
    Resource::builder()
        .with_service_name(config.service_name.clone())
        .with_attributes(
            std::iter::once(KeyValue::new(
                "service.version",
                config.service_version.clone(),
            ))
            .chain(attributes),
        )
        .build()
}

fn span_limits(config: &ObservabilityConfig) -> SpanLimits {
    SpanLimits {
        max_attributes_per_span: config.max_attributes_per_span,
        max_events_per_span: config.max_events_per_span,
        ..SpanLimits::default()
    }
}

fn span_exporter(
    config: &ObservabilityConfig,
    endpoint: Option<&str>,
) -> Result<opentelemetry_otlp::SpanExporter, ObservabilityError> {
    use opentelemetry_otlp::WithExportConfig;

    let builder = opentelemetry_otlp::SpanExporter::builder();
    match config.protocol {
        Protocol::HttpProtobuf => {
            let mut builder = builder.with_http().with_timeout(config.export_timeout);
            if let Some(endpoint) = endpoint {
                builder = builder.with_endpoint(endpoint);
            }
            builder
                .build()
                .map_err(|error| ObservabilityError::Otlp(error.to_string()))
        }
        #[cfg(feature = "otlp-grpc")]
        Protocol::Grpc => {
            let mut builder = builder.with_tonic().with_timeout(config.export_timeout);
            if let Some(endpoint) = endpoint {
                builder = builder.with_endpoint(endpoint);
            }
            builder
                .build()
                .map_err(|error| ObservabilityError::Otlp(error.to_string()))
        }
        #[cfg(not(feature = "otlp-grpc"))]
        Protocol::Grpc => Err(ObservabilityError::Config(
            "OTLP/gRPC requires the `otlp-grpc` feature".to_owned(),
        )),
    }
}

fn metric_exporter(
    config: &ObservabilityConfig,
    endpoint: Option<&str>,
) -> Result<opentelemetry_otlp::MetricExporter, ObservabilityError> {
    use opentelemetry_otlp::WithExportConfig;

    let builder = opentelemetry_otlp::MetricExporter::builder();
    match config.protocol {
        Protocol::HttpProtobuf => {
            let mut builder = builder.with_http().with_timeout(config.export_timeout);
            if let Some(endpoint) = endpoint {
                builder = builder.with_endpoint(endpoint);
            }
            builder
                .build()
                .map_err(|error| ObservabilityError::Otlp(error.to_string()))
        }
        #[cfg(feature = "otlp-grpc")]
        Protocol::Grpc => {
            let mut builder = builder.with_tonic().with_timeout(config.export_timeout);
            if let Some(endpoint) = endpoint {
                builder = builder.with_endpoint(endpoint);
            }
            builder
                .build()
                .map_err(|error| ObservabilityError::Otlp(error.to_string()))
        }
        #[cfg(not(feature = "otlp-grpc"))]
        Protocol::Grpc => Err(ObservabilityError::Config(
            "OTLP/gRPC requires the `otlp-grpc` feature".to_owned(),
        )),
    }
}

#[cfg(feature = "otlp-logs")]
fn log_exporter(
    config: &ObservabilityConfig,
    endpoint: Option<&str>,
) -> Result<opentelemetry_otlp::LogExporter, ObservabilityError> {
    use opentelemetry_otlp::WithExportConfig;

    let builder = opentelemetry_otlp::LogExporter::builder();
    match config.protocol {
        Protocol::HttpProtobuf => {
            let mut builder = builder.with_http().with_timeout(config.export_timeout);
            if let Some(endpoint) = endpoint {
                builder = builder.with_endpoint(endpoint);
            }
            builder
                .build()
                .map_err(|error| ObservabilityError::Otlp(error.to_string()))
        }
        #[cfg(feature = "otlp-grpc")]
        Protocol::Grpc => {
            let mut builder = builder.with_tonic().with_timeout(config.export_timeout);
            if let Some(endpoint) = endpoint {
                builder = builder.with_endpoint(endpoint);
            }
            builder
                .build()
                .map_err(|error| ObservabilityError::Otlp(error.to_string()))
        }
        #[cfg(not(feature = "otlp-grpc"))]
        Protocol::Grpc => Err(ObservabilityError::Config(
            "OTLP/gRPC requires the `otlp-grpc` feature".to_owned(),
        )),
    }
}

pub(crate) fn build(config: &ObservabilityConfig) -> Result<OtelProviders, ObservabilityError> {
    use opentelemetry::propagation::TextMapCompositePropagator;
    use opentelemetry_sdk::propagation::{BaggagePropagator, TraceContextPropagator};

    opentelemetry::global::set_text_map_propagator(TextMapCompositePropagator::new(vec![
        Box::new(TraceContextPropagator::new()),
        Box::new(BaggagePropagator::new()),
    ]));

    let resource = resource(config);
    let endpoint = config.endpoint.as_deref();

    let tracer_builder = SdkTracerProvider::builder()
        .with_resource(resource.clone())
        .with_sampler(config.sampling.to_sdk())
        .with_span_limits(span_limits(config));
    let tracer_provider = if config.otlp_enabled {
        tracer_builder
            .with_batch_exporter(span_exporter(config, endpoint)?)
            .build()
    } else {
        tracer_builder.build()
    };
    opentelemetry::global::set_tracer_provider(tracer_provider.clone());
    let tracer = {
        use opentelemetry::trace::TracerProvider as _;
        tracer_provider.tracer("tower-agent")
    };

    let meter_builder = SdkMeterProvider::builder().with_resource(resource.clone());
    let meter_provider = if config.otlp_enabled {
        meter_builder
            .with_periodic_exporter(metric_exporter(config, endpoint)?)
            .build()
    } else {
        meter_builder.build()
    };
    opentelemetry::global::set_meter_provider(meter_provider.clone());

    #[cfg(feature = "otlp-logs")]
    let logger_provider = if config.otlp_enabled && config.log.otlp {
        let provider = opentelemetry_sdk::logs::SdkLoggerProvider::builder()
            .with_resource(resource)
            .with_batch_exporter(log_exporter(config, endpoint)?)
            .build();
        Some(provider)
    } else {
        None
    };

    Ok(OtelProviders {
        tracer_provider,
        tracer,
        meter_provider,
        #[cfg(feature = "otlp-logs")]
        logger_provider,
    })
}

/// Bounded flush timeout used by the guard.
#[allow(dead_code)]
pub(crate) fn flush_timeout(config: &ObservabilityConfig) -> Duration {
    config.export_timeout.min(Duration::from_secs(10))
}
