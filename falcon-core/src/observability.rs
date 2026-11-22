//! Initialize structured logging, OpenTelemetry tracing export, and the
//! Prometheus metrics handler in one place.
//!
//! `init` consumes an [`ObservabilityConfig`] and returns an
//! [`ObservabilityGuard`]. Hold the guard for the lifetime of the process;
//! dropping it shuts the OTLP exporter down cleanly so spans aren't lost.
//!
//! The Prometheus handle returned by [`ObservabilityGuard::metrics_handle`]
//! is what the HTTP `/metrics` endpoint serves -- typically by calling
//! `.render()` inside an axum handler.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::WithExportConfig as _;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};
use tracing::Subscriber;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::config::ObservabilityConfig;
use crate::error::ObservabilityError;

/// Resources held for the lifetime of the observability stack. Drop on
/// shutdown to flush queued spans/metrics.
#[derive(Debug)]
pub struct ObservabilityGuard {
    /// The OTLP tracer provider, when an endpoint is configured. Shutting it
    /// down flushes the batch processor's queued spans.
    tracer_provider: Option<SdkTracerProvider>,
    /// Latch consulted by both `shutdown` and `Drop`: whichever path runs
    /// first flips it, so the OTLP exporter is shut down exactly once even
    /// though `shutdown(self)` is immediately followed by `Drop`.
    otlp_shut_down: AtomicBool,
    metrics: PrometheusHandle,
}

impl ObservabilityGuard {
    /// The Prometheus snapshot handle: feed its `render()` output to
    /// whatever HTTP route serves `/metrics`.
    #[must_use]
    pub fn metrics_handle(&self) -> PrometheusHandle {
        self.metrics.clone()
    }

    /// Best-effort flush of any queued spans. Idempotent by construction:
    /// the OTLP shutdown runs at most once across explicit `shutdown` and
    /// the `Drop` that follows it.
    pub fn shutdown(self) {
        self.shutdown_otlp_once();
    }

    fn shutdown_otlp_once(&self) {
        if let Some(provider) = &self.tracer_provider
            && !self.otlp_shut_down.swap(true, Ordering::SeqCst)
        {
            // Best effort: an exporter that cannot flush at shutdown has
            // nowhere left to report it but the log it is part of.
            if let Err(error) = provider.shutdown() {
                tracing::warn!(%error, "OTLP tracer provider shutdown failed");
            }
        }
    }
}

impl Drop for ObservabilityGuard {
    fn drop(&mut self) {
        self.shutdown_otlp_once();
    }
}

/// Install global tracing + metrics. Must be called exactly once per process.
pub fn init(config: &ObservabilityConfig) -> Result<ObservabilityGuard, ObservabilityError> {
    let filter = build_filter(&config.log_filter)?;
    let fmt_layer = build_fmt_layer(config.log_json);
    let (otel_layer, tracer_provider) = build_otel_layer(config)?;

    let subscriber = tracing_subscriber::registry().with(filter).with(fmt_layer);
    if let Some(otel) = otel_layer {
        subscriber
            .with(otel)
            .try_init()
            .map_err(|e| ObservabilityError::Subscriber(e.to_string()))?;
    } else {
        subscriber
            .try_init()
            .map_err(|e| ObservabilityError::Subscriber(e.to_string()))?;
    }

    let metrics = PrometheusBuilder::new()
        .install_recorder()
        .map_err(|e| ObservabilityError::Prometheus(e.to_string()))?;

    Ok(ObservabilityGuard {
        tracer_provider,
        otlp_shut_down: AtomicBool::new(false),
        metrics,
    })
}

/// Install a minimal subscriber for tests / CLI subcommands. Sets up a fmt
/// layer and a Prometheus recorder; never installs OTLP.
pub fn init_minimal(filter: &str) -> Result<ObservabilityGuard, ObservabilityError> {
    let filter = build_filter(filter)?;
    let fmt_layer = build_fmt_layer(false);
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .try_init()
        .map_err(|e| ObservabilityError::Subscriber(e.to_string()))?;
    let metrics = PrometheusBuilder::new()
        .install_recorder()
        .map_err(|e| ObservabilityError::Prometheus(e.to_string()))?;
    Ok(ObservabilityGuard {
        tracer_provider: None,
        otlp_shut_down: AtomicBool::new(false),
        metrics,
    })
}

/// [`init_minimal`], with the fmt layer writing to **stderr** instead of
/// stdout. For CLI subcommands whose stdout is reserved for machine-readable
/// output (`falcon camera-test`'s JSON report — server/runtime.md A3): logs
/// stay visible without corrupting a piped report.
pub fn init_minimal_stderr(filter: &str) -> Result<ObservabilityGuard, ObservabilityError> {
    let filter = build_filter(filter)?;
    let fmt_layer = fmt::layer()
        .with_target(true)
        .with_thread_ids(false)
        .with_writer(std::io::stderr)
        .compact();
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .try_init()
        .map_err(|e| ObservabilityError::Subscriber(e.to_string()))?;
    let metrics = PrometheusBuilder::new()
        .install_recorder()
        .map_err(|e| ObservabilityError::Prometheus(e.to_string()))?;
    Ok(ObservabilityGuard {
        tracer_provider: None,
        otlp_shut_down: AtomicBool::new(false),
        metrics,
    })
}

fn build_filter(input: &str) -> Result<EnvFilter, ObservabilityError> {
    EnvFilter::try_new(input).map_err(|source| ObservabilityError::InvalidFilter {
        filter: input.to_string(),
        source,
    })
}

fn build_fmt_layer<S>(json: bool) -> Box<dyn Layer<S> + Send + Sync + 'static>
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    if json {
        Box::new(fmt::layer().with_target(true).with_thread_ids(true).json())
    } else {
        Box::new(
            fmt::layer()
                .with_target(true)
                .with_thread_ids(false)
                .compact(),
        )
    }
}

/// Map `observability.trace_sample_ratio` to a sampler: `>= 1.0` samples
/// everything, `<= 0.0` samples nothing, anything in between is
/// trace-ID-ratio based.
fn sampler_for(ratio: f64) -> Sampler {
    if ratio >= 1.0 {
        Sampler::AlwaysOn
    } else if ratio <= 0.0 {
        Sampler::AlwaysOff
    } else {
        Sampler::TraceIdRatioBased(ratio)
    }
}

type BoxedLayer<S> = Box<dyn Layer<S> + Send + Sync + 'static>;

fn build_otel_layer<S>(
    config: &ObservabilityConfig,
) -> Result<(Option<BoxedLayer<S>>, Option<SdkTracerProvider>), ObservabilityError>
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    let Some(endpoint) = config.otlp_endpoint.as_ref() else {
        return Ok((None, None));
    };

    // The tonic exporter's channel spawns its worker with `tokio::spawn`,
    // which panics outside a runtime context. Refuse
    // with a typed startup error instead so the requirement (A2 in
    // core/observability.md) is enforced rather than assumed; `serve` builds
    // its runtime first and calls `init` under `Runtime::enter`.
    if tokio::runtime::Handle::try_current().is_err() {
        return Err(ObservabilityError::Otlp(
            "the OTLP batch exporter requires a running Tokio runtime; \
             call init from within the runtime"
                .to_string(),
        ));
    }

    let sampler = sampler_for(config.trace_sample_ratio);

    // `builder_empty`, not `builder`: the default detectors read
    // `OTEL_*` environment variables, and the resource comes from config
    // only, as the log filter does (D2).
    let resource = Resource::builder_empty()
        .with_service_name(config.service_name.clone())
        .build();
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .with_endpoint(endpoint.as_str())
        .build()
        .map_err(|e| ObservabilityError::Otlp(e.to_string()))?;
    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_sampler(sampler)
        .with_resource(resource)
        .build();
    let tracer = provider.tracer(config.service_name.clone());
    opentelemetry::global::set_tracer_provider(provider.clone());
    let layer = tracing_opentelemetry::layer().with_tracer(tracer);

    Ok((Some(Box::new(layer) as BoxedLayer<S>), Some(provider)))
}

/// Shared metrics handle wrapper for ergonomic axum state.
#[derive(Clone, Debug)]
pub struct MetricsHandle(Arc<PrometheusHandle>);

impl MetricsHandle {
    #[must_use]
    pub fn new(handle: PrometheusHandle) -> Self {
        Self(Arc::new(handle))
    }
    #[must_use]
    pub fn render(&self) -> String {
        self.0.render()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use figment::Jail;

    use super::*;

    // `init` / `init_minimal` install process-global state (subscriber +
    // Prometheus recorder) and are exercised by the server boot smoke test;
    // the tests here cover what is decidable without global installs.

    #[test]
    fn build_filter_accepts_valid_directives() {
        let filter = build_filter("info,falcon=debug").unwrap();
        // EnvFilter's Display reorders directives (per-target ones first);
        // assert on the parsed set, not their order.
        let rendered = filter.to_string();
        assert!(rendered.contains("falcon=debug"), "got {rendered:?}");
        assert!(rendered.contains("info"), "got {rendered:?}");
    }

    #[test]
    fn build_filter_rejects_invalid_directives() {
        let err = build_filter("falcon=notalevel").unwrap_err();
        match err {
            ObservabilityError::InvalidFilter { filter, .. } => {
                assert_eq!(filter, "falcon=notalevel");
            }
            other => panic!("expected InvalidFilter, got {other:?}"),
        }
    }

    /// D2 (core/observability.md): the filter comes from config only —
    /// `RUST_LOG` must be inert because the filter is built with `try_new`,
    /// never `from_default_env`.
    #[test]
    fn rust_log_env_is_inert() {
        Jail::expect_with(|jail| {
            jail.set_env("RUST_LOG", "trace");
            let filter = build_filter("warn").unwrap();
            assert_eq!(filter.to_string(), "warn");
            Ok(())
        });
    }

    #[test]
    fn sampler_ratio_at_or_above_one_is_always_on() {
        assert!(matches!(sampler_for(1.0), Sampler::AlwaysOn));
        assert!(matches!(sampler_for(7.5), Sampler::AlwaysOn));
    }

    #[test]
    fn sampler_ratio_at_or_below_zero_is_always_off() {
        assert!(matches!(sampler_for(0.0), Sampler::AlwaysOff));
        assert!(matches!(sampler_for(-1.0), Sampler::AlwaysOff));
    }

    #[test]
    fn sampler_ratio_in_between_is_trace_id_ratio_based() {
        match sampler_for(0.25) {
            Sampler::TraceIdRatioBased(r) => assert!((r - 0.25).abs() < f64::EPSILON),
            other => panic!("expected TraceIdRatioBased, got {other:?}"),
        }
    }

    /// The by-value `shutdown(self)` is immediately followed by `Drop`; the
    /// latch must make the OTLP shutdown run at most once across both paths.
    #[test]
    fn guard_shutdown_latch_fires_once() {
        // A non-installed recorder keeps this test free of global state.
        let metrics = PrometheusBuilder::new().build_recorder().handle();
        // A provider with no exporter: shutting it down touches no network.
        let guard = ObservabilityGuard {
            tracer_provider: Some(SdkTracerProvider::builder().build()),
            otlp_shut_down: AtomicBool::new(false),
            metrics,
        };
        assert!(!guard.otlp_shut_down.load(Ordering::SeqCst));
        guard.shutdown_otlp_once();
        assert!(guard.otlp_shut_down.load(Ordering::SeqCst));
        // A second call (what `Drop` performs after `shutdown`) must observe
        // the latch and do nothing.
        guard.shutdown_otlp_once();
        assert!(guard.otlp_shut_down.load(Ordering::SeqCst));
    }

    /// An OTLP config pointing at an unroutable loopback port. The tonic
    /// channel connects lazily and no spans are ever exported, so these
    /// tests generate no network traffic (hermetic).
    fn otlp_config() -> ObservabilityConfig {
        ObservabilityConfig {
            otlp_endpoint: Some(url::Url::parse("http://127.0.0.1:1").unwrap()),
            ..ObservabilityConfig::default()
        }
    }

    /// Regression for S55 / observability.md A2: installing the OTLP batch
    /// exporter outside a Tokio runtime must be a typed startup error, never
    /// a `tokio::spawn` panic (the pre-S55 failure mode).
    #[test]
    fn otlp_install_outside_runtime_is_a_typed_error() {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "test precondition: no ambient runtime"
        );
        match build_otel_layer::<tracing_subscriber::Registry>(&otlp_config()) {
            Err(ObservabilityError::Otlp(msg)) => {
                assert!(msg.contains("Tokio runtime"), "unexpected message: {msg}");
            }
            Err(other) => panic!("expected ObservabilityError::Otlp, got {other}"),
            Ok((layer, provider)) => panic!(
                "exporter must not install outside a runtime (layer: {}, provider: {})",
                layer.is_some(),
                provider.is_some()
            ),
        }
    }

    /// Inside a runtime context the same path installs the batch exporter
    /// and returns the layer — the ordering `serve` provides via
    /// `Runtime::enter` (`falcon-server/src/main.rs`).
    #[test]
    fn otlp_install_inside_runtime_succeeds() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let _context = runtime.enter();
        let (layer, provider) = build_otel_layer::<tracing_subscriber::Registry>(&otlp_config())
            .expect("install inside runtime context");
        assert!(layer.is_some(), "OTLP layer must be produced");
        // Reap the batch worker; nothing was recorded, so nothing is sent.
        provider
            .expect("the provider must be returned for shutdown")
            .shutdown()
            .unwrap();
    }

    /// Without an OTLP endpoint the branch is a no-op and must stay callable
    /// with no runtime at all (`init_minimal`, `config-validate`-class
    /// subcommands).
    #[test]
    fn no_endpoint_needs_no_runtime() {
        let config = ObservabilityConfig::default();
        let (layer, provider) =
            build_otel_layer::<tracing_subscriber::Registry>(&config).expect("no-op branch");
        assert!(layer.is_none());
        assert!(provider.is_none());
    }
}
