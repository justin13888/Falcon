//! `/health/live`, `/health/ready` and `/metrics`, on the main and the
//! operations listener.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use falcon_core::MetricsHandle;
use falcon_db::Repositories;
use falcon_storage::{DiskMonitor, Storage, StorageKey};

/// Outcome of a single readiness dependency check.
#[derive(Debug, Clone)]
pub enum CheckStatus {
    Ok,
    /// The dependency is unreachable; the string is a human-readable detail.
    Failed(String),
}

/// Per-dependency outcomes produced by a [`ReadinessProbe`]. Ready iff every
/// check is [`CheckStatus::Ok`].
#[derive(Debug, Clone, Default)]
pub struct ReadinessReport {
    pub checks: BTreeMap<String, CheckStatus>,
}

impl ReadinessReport {
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.checks.values().all(|s| matches!(s, CheckStatus::Ok))
    }
}

/// A closure that probes live dependencies (the database pool and object
/// storage) and reports each check's outcome. Built by the composition root
/// via [`readiness_probe`] so `/health/ready` consults real dependencies
/// rather than answering unconditionally.
pub type ReadinessProbe =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ReadinessReport> + Send>> + Send + Sync>;

/// Build the readiness probe from the runtime dependency handles. The probe
/// runs a lightweight database query through the pool (`database` check), a
/// storage `head` on a sentinel key (`storage` check — a missing sentinel
/// object still proves the backend is reachable; only an error is a failure),
/// and, when a [`DiskMonitor`] is wired, its free-space watermark (`disk`
/// check). Readiness is the alert channel, not a kill switch: a failing
/// `disk` check degrades `/health/ready` while recording continues
/// best-effort ([api/http] D5).
#[must_use]
pub fn readiness_probe(
    repos: Repositories,
    storage: Arc<dyn Storage>,
    disk: Option<Arc<DiskMonitor>>,
) -> ReadinessProbe {
    Arc::new(move || {
        let repos = repos.clone();
        let storage = storage.clone();
        let disk = disk.clone();
        Box::pin(async move {
            let mut checks = BTreeMap::new();

            let database = match repos.cameras.list(1, 0).await {
                Ok(_) => CheckStatus::Ok,
                Err(e) => CheckStatus::Failed(e.to_string()),
            };
            checks.insert("database".to_string(), database);

            let storage_status = match StorageKey::new("_falcon/readiness-probe") {
                Ok(sentinel) => match storage.head(&sentinel).await {
                    Ok(_) => CheckStatus::Ok,
                    Err(e) => CheckStatus::Failed(e.to_string()),
                },
                Err(e) => CheckStatus::Failed(e.to_string()),
            };
            checks.insert("storage".to_string(), storage_status);

            if let Some(monitor) = disk.as_ref() {
                let disk_status = match monitor.check() {
                    Ok(()) => CheckStatus::Ok,
                    Err(detail) => CheckStatus::Failed(detail),
                };
                checks.insert("disk".to_string(), disk_status);
            }

            ReadinessReport { checks }
        })
    })
}

/// State for the operational listener: metrics render handle and readiness
/// probe only — no API, nothing to authenticate.
#[derive(Clone)]
pub struct OpsState {
    pub metrics: Option<MetricsHandle>,
    pub readiness: Option<ReadinessProbe>,
}

impl std::fmt::Debug for OpsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpsState")
            .field("metrics", &self.metrics.is_some())
            .field("readiness", &self.readiness.is_some())
            .finish()
    }
}

/// `/health/live`, `/health/ready`, and `/metrics` when `state.metrics` is
/// present. Unauthenticated by design: the operator scopes the operations
/// port with network policy ([api/http] A2). The main listener mounts the
/// same routes with `metrics: None` when a split ops bind serves `/metrics`.
pub fn ops_router(state: OpsState) -> Router {
    let mut router = Router::new().route("/health/live", get(health_live)).route(
        "/health/ready",
        get(|State(s): State<OpsState>| async move { render_ready(s.readiness.as_ref()).await }),
    );
    if state.metrics.is_some() {
        router = router.route(
            "/metrics",
            get(|State(s): State<OpsState>| async move { render_metrics(s.metrics.as_ref()) }),
        );
    }
    router.with_state(state)
}

async fn health_live() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

/// No probe wired: readiness collapses to liveness.
async fn render_ready(readiness: Option<&ReadinessProbe>) -> Response {
    let Some(probe) = readiness else {
        return (
            StatusCode::OK,
            axum::Json(serde_json::json!({ "status": "ready", "checks": {} })),
        )
            .into_response();
    };
    let report = probe().await;
    let checks: serde_json::Map<String, serde_json::Value> = report
        .checks
        .iter()
        .map(|(name, status)| {
            let value = match status {
                CheckStatus::Ok => serde_json::Value::String("ok".to_string()),
                CheckStatus::Failed(detail) => serde_json::Value::String(detail.clone()),
            };
            (name.clone(), value)
        })
        .collect();
    if report.is_ready() {
        (
            StatusCode::OK,
            axum::Json(serde_json::json!({ "status": "ready", "checks": checks })),
        )
            .into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({ "status": "degraded", "checks": checks })),
        )
            .into_response()
    }
}

fn render_metrics(metrics: Option<&MetricsHandle>) -> Response {
    let Some(handle) = metrics else {
        return (StatusCode::NOT_FOUND, "metrics not enabled".to_string()).into_response();
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        handle.render(),
    )
        .into_response()
}
