//! The Kubernetes probes and `/metrics` (adr/0017).
//!
//! - `/livez`: the process loop is alive. A [`Heartbeat`] task beats every
//!   [`HEARTBEAT_INTERVAL`]; a beat older than [`LIVENESS_STALL`] means the
//!   runtime stopped scheduling work, and only a restart helps.
//! - `/startupz`: every [`StartupStep`] is done: migrations, model load and
//!   key unwrap. A slow boot is reported as starting, not as dead.
//! - `/readyz`: startup is done and the [`ReadinessProbe`] passes: the
//!   database, storage and camera ownership. It never checks disk: a full
//!   disk is an alert (the disk gauges), not a reason to stop taking traffic.
//!
//! Both listeners serve the probes; `/metrics` is mounted on the ops listener
//! only, by passing it the metrics handle.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use falcon_core::MetricsHandle;
use falcon_db::Repositories;
use falcon_storage::{Storage, StorageKey};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

/// How often the [`Heartbeat`] task beats.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);

/// How old the last beat may be before `/livez` fails: ten missed beats.
/// Long enough that a briefly saturated runtime is not restarted, short
/// enough that a wedged one is.
pub const LIVENESS_STALL: Duration = Duration::from_secs(10);

/// The process loop's pulse: when the runtime last ran the heartbeat task.
#[derive(Debug)]
pub struct Heartbeat {
    origin: Instant,
    /// Milliseconds after `origin` of the last beat.
    last: AtomicU64,
}

impl Default for Heartbeat {
    fn default() -> Self {
        Self::new()
    }
}

impl Heartbeat {
    /// A heartbeat that beats now.
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            last: AtomicU64::new(0),
        }
    }

    /// Record a beat now.
    pub fn beat(&self) {
        let elapsed = u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last.store(elapsed, Ordering::Relaxed);
    }

    /// Time since the last beat.
    #[must_use]
    pub fn since_last_beat(&self) -> Duration {
        let last = Duration::from_millis(self.last.load(Ordering::Relaxed));
        self.origin.elapsed().saturating_sub(last)
    }

    /// Whether the last beat is recent enough for the process to be live.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.since_last_beat() <= LIVENESS_STALL
    }

    /// Beat every [`HEARTBEAT_INTERVAL`] until `cancel` fires.
    pub async fn run(self: Arc<Self>, cancel: CancellationToken) {
        let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = interval.tick() => self.beat(),
            }
        }
    }
}

/// One piece of boot work `/startupz` waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum StartupStep {
    /// The database schema is current.
    Migrations,
    /// Every configured model is loaded, or its fallback chosen.
    Models,
    /// The storage master key is read and usable, when encryption is on.
    Keys,
}

impl StartupStep {
    /// Every step, in boot order.
    pub const ALL: [Self; 3] = [Self::Migrations, Self::Models, Self::Keys];

    /// The step's name in the `/startupz` body.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Migrations => "migrations",
            Self::Models => "models",
            Self::Keys => "keys",
        }
    }
}

/// Which [`StartupStep`]s are done. Steps only ever complete.
#[derive(Debug, Default)]
pub struct Startup {
    migrations: AtomicBool,
    models: AtomicBool,
    keys: AtomicBool,
}

impl Startup {
    fn flag(&self, step: StartupStep) -> &AtomicBool {
        match step {
            StartupStep::Migrations => &self.migrations,
            StartupStep::Models => &self.models,
            StartupStep::Keys => &self.keys,
        }
    }

    /// Mark `step` done.
    pub fn complete(&self, step: StartupStep) {
        self.flag(step).store(true, Ordering::Release);
    }

    /// Whether `step` is done.
    #[must_use]
    pub fn is_complete(&self, step: StartupStep) -> bool {
        self.flag(step).load(Ordering::Acquire)
    }

    /// Whether every step is done.
    #[must_use]
    pub fn is_done(&self) -> bool {
        StartupStep::ALL.into_iter().all(|s| self.is_complete(s))
    }
}

/// Outcome of a single readiness dependency check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    /// The dependency is unusable; the string is a human-readable detail.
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

/// How many cameras this process owns, and whether any camera needs an
/// owner at all.
///
/// Until per-camera leases exist (adr/0007), a process owns every camera it
/// runs a chain for, so `owned` is the number of running chains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraOwnership {
    /// Cameras whose recording this process holds.
    pub owned: usize,
    /// Whether any camera is configured, and so needs an owner.
    pub any_expected: bool,
}

impl CameraOwnership {
    /// Ready when this process owns at least one camera, or none is
    /// expected (adr/0017).
    #[must_use]
    pub fn is_ready(self) -> bool {
        self.owned > 0 || !self.any_expected
    }
}

/// A boxed future, as the probe closures return.
pub type ProbeFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Reports this process's [`CameraOwnership`], or why it could not.
pub type OwnershipProbe =
    Arc<dyn Fn() -> ProbeFuture<Result<CameraOwnership, String>> + Send + Sync>;

/// A closure that probes live dependencies and reports each check's outcome.
/// Built by the composition root via [`readiness_probe`].
pub type ReadinessProbe = Arc<dyn Fn() -> ProbeFuture<ReadinessReport> + Send + Sync>;

/// Build the readiness probe from the runtime dependency handles. It runs a
/// lightweight database query through the pool (`database`), a storage
/// `head` on a sentinel key (`storage`: a missing sentinel still proves the
/// backend is reachable; only an error fails), and `ownership` (`cameras`).
/// There is no disk check (adr/0017).
#[must_use]
pub fn readiness_probe(
    repos: Repositories,
    storage: Arc<dyn Storage>,
    ownership: OwnershipProbe,
) -> ReadinessProbe {
    Arc::new(move || {
        let repos = repos.clone();
        let storage = storage.clone();
        let ownership = ownership.clone();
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

            checks.insert("cameras".to_string(), ownership_status(ownership().await));

            ReadinessReport { checks }
        })
    })
}

fn ownership_status(ownership: Result<CameraOwnership, String>) -> CheckStatus {
    match ownership {
        Ok(o) if o.is_ready() => CheckStatus::Ok,
        Ok(_) => CheckStatus::Failed("cameras are configured but this process owns none".into()),
        Err(detail) => CheckStatus::Failed(detail),
    }
}

/// What the probes read: the heartbeat, the startup steps, and the readiness
/// probe once the composition root has built it. Cheap to clone; every clone
/// shares the same state, so the listener can start before the rest of the
/// process is wired.
#[derive(Clone, Default)]
pub struct Probes {
    heartbeat: Arc<Heartbeat>,
    startup: Arc<Startup>,
    readiness: Arc<OnceLock<ReadinessProbe>>,
}

impl std::fmt::Debug for Probes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Probes")
            .field("heartbeat", &self.heartbeat)
            .field("startup", &self.startup)
            .field("readiness", &self.readiness.get().is_some())
            .finish()
    }
}

impl Probes {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The heartbeat `/livez` reads; run it with [`Heartbeat::run`].
    #[must_use]
    pub fn heartbeat(&self) -> &Arc<Heartbeat> {
        &self.heartbeat
    }

    /// The startup steps `/startupz` reads.
    #[must_use]
    pub fn startup(&self) -> &Startup {
        &self.startup
    }

    /// Install the readiness probe. The first one installed stays.
    pub fn set_readiness(&self, probe: ReadinessProbe) {
        let _ = self.readiness.set(probe);
    }
}

/// State for the probe routes: the probes, and the metrics handle when this
/// router serves `/metrics`. Nothing to authenticate.
#[derive(Clone)]
pub struct OpsState {
    pub probes: Probes,
    /// `Some` on the ops listener only: `/metrics` is served nowhere else.
    pub metrics: Option<MetricsHandle>,
}

impl std::fmt::Debug for OpsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpsState")
            .field("probes", &self.probes)
            .field("metrics", &self.metrics.is_some())
            .finish()
    }
}

/// `/livez`, `/readyz`, `/startupz`, and `/metrics` when `state.metrics` is
/// present. Unauthenticated by design: the operator scopes the ops port with
/// network policy.
pub fn ops_router(state: OpsState) -> Router {
    let mut router = Router::new()
        .route(
            "/livez",
            get(|State(s): State<OpsState>| async move { render_live(&s.probes.heartbeat) }),
        )
        .route(
            "/startupz",
            get(|State(s): State<OpsState>| async move { render_startup(&s.probes.startup) }),
        )
        .route(
            "/readyz",
            get(|State(s): State<OpsState>| async move { render_ready(&s.probes).await }),
        );
    if state.metrics.is_some() {
        router = router.route(
            "/metrics",
            get(|State(s): State<OpsState>| async move { render_metrics(s.metrics.as_ref()) }),
        );
    }
    router.with_state(state)
}

fn render_live(heartbeat: &Heartbeat) -> Response {
    if heartbeat.is_alive() {
        (StatusCode::OK, "ok").into_response()
    } else {
        let stalled = heartbeat.since_last_beat().as_secs();
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("stalled: no heartbeat for {stalled}s"),
        )
            .into_response()
    }
}

fn render_startup(startup: &Startup) -> Response {
    let steps: serde_json::Map<String, serde_json::Value> = StartupStep::ALL
        .into_iter()
        .map(|s| (s.as_str().to_string(), startup.is_complete(s).into()))
        .collect();
    let (status, label) = if startup.is_done() {
        (StatusCode::OK, "started")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "starting")
    };
    (
        status,
        axum::Json(serde_json::json!({ "status": label, "steps": steps })),
    )
        .into_response()
}

/// Not ready while starting: until every step is done and the readiness
/// probe is installed, there is nothing to check yet.
async fn render_ready(probes: &Probes) -> Response {
    let probe = probes.readiness.get().filter(|_| probes.startup.is_done());
    let Some(probe) = probe else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({ "status": "starting", "checks": {} })),
        )
            .into_response();
    };
    let report = probe().await;
    let checks: serde_json::Map<String, serde_json::Value> = report
        .checks
        .iter()
        .map(|(name, status)| {
            let value = match status {
                CheckStatus::Ok => "ok".to_string(),
                CheckStatus::Failed(detail) => detail.clone(),
            };
            (name.clone(), serde_json::Value::String(value))
        })
        .collect();
    let (status, label) = if report.is_ready() {
        (StatusCode::OK, "ready")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "degraded")
    };
    (
        status,
        axum::Json(serde_json::json!({ "status": label, "checks": checks })),
    )
        .into_response()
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
