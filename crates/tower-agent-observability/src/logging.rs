//! Local structured logging layer.

use std::{io::Write, path::Path};

use tracing_appender::{
    non_blocking::{NonBlocking, WorkerGuard},
    rolling::{RollingFileAppender, Rotation},
};
use tracing_subscriber::{Layer, Registry, filter::EnvFilter, fmt::writer::MakeWriter};

use crate::config::{LogConfig, LogFormat};

type BoxedLayer = Box<dyn Layer<Registry> + Send + Sync>;
type LayerSetup = (Option<BoxedLayer>, Option<WorkerGuard>);

#[derive(Clone)]
enum LogWriter {
    Stderr,
    File(NonBlocking),
}

impl<'a> MakeWriter<'a> for LogWriter {
    type Writer = Box<dyn Write + 'a>;

    fn make_writer(&'a self) -> Self::Writer {
        match self {
            Self::Stderr => Box::new(std::io::stderr()),
            Self::File(writer) => Box::new(writer.clone()),
        }
    }
}

pub(crate) fn fmt_layer(config: &LogConfig) -> Result<LayerSetup, crate::ObservabilityError> {
    let (writer, guard) = match &config.file {
        Some(path) => {
            let (appender, guard) = rolling_file(path, config.max_files)?;
            (LogWriter::File(appender), Some(guard))
        }
        None => (LogWriter::Stderr, None),
    };
    let filter_expression = format!("{},tower_metrics=off", config.filter);
    let filter = EnvFilter::try_new(&filter_expression).unwrap_or_else(|error| {
        eprintln!(
            "observability: invalid log filter {:?} ({error}); falling back to {}",
            config.filter,
            crate::DEFAULT_LOG_FILTER
        );
        EnvFilter::new(format!("{},tower_metrics=off", crate::DEFAULT_LOG_FILTER))
    });

    let layer: BoxedLayer = match config.format {
        LogFormat::Text => Box::new(
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_ansi(config.file.is_none())
                .with_target(true)
                .with_filter(filter),
        ),
        LogFormat::Json => Box::new(
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_ansi(false)
                .json()
                .flatten_event(true)
                .with_current_span(true)
                .with_span_list(true)
                .with_filter(filter),
        ),
    };
    Ok((Some(layer), guard))
}

fn rolling_file(
    path: &Path,
    max_files: Option<usize>,
) -> Result<(NonBlocking, WorkerGuard), crate::ObservabilityError> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(directory).map_err(|error| {
        crate::ObservabilityError::Log(format!(
            "create log directory {}: {error}",
            directory.display()
        ))
    })?;
    let prefix = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("tower-agent.log");
    let mut builder = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(prefix);
    if let Some(max) = max_files {
        builder = builder.max_log_files(max);
    }
    let appender = builder.build(directory).map_err(|error| {
        crate::ObservabilityError::Log(format!("open rolling log {}: {error}", path.display()))
    })?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    Ok((writer, guard))
}
