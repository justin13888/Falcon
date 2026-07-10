//! Errors raised by `falcon-core` itself (config + observability).
//!
//! Other crates own their own error enums; conversions into a top-level
//! application error live in `falcon-server`.

use std::path::PathBuf;

/// Errors raised while loading and validating the on-disk configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read configuration file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse configuration: {0}")]
    Parse(#[from] figment::Error),
    #[error("configuration validation failed: {0}")]
    Validation(#[from] validator::ValidationErrors),
}

/// Errors raised while initialising the observability stack.
#[derive(Debug, thiserror::Error)]
pub enum ObservabilityError {
    #[error("invalid log/trace filter {filter:?}: {source}")]
    InvalidFilter {
        filter: String,
        #[source]
        source: tracing_subscriber::filter::ParseError,
    },
    #[error("failed to install otlp exporter: {0}")]
    Otlp(String),
    #[error("failed to install prometheus exporter: {0}")]
    Prometheus(String),
    #[error("failed to install global subscriber: {0}")]
    Subscriber(String),
}
