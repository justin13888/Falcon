//! Database wiring: the pool, its gauge sampler, and the health recorder
//! that persists `SystemHealth` bus events.

use std::sync::Arc;

use falcon_core::{
    EventBus, FalconConfig, GracefulShutdown, HealthSignal, ReplicaId, spawn_supervised,
};
use falcon_db::{
    Backend, InstanceLock, Pool, Repositories, SystemEventRepo, SystemEventRow, SystemEventSeverity,
};
use futures::StreamExt as _;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::WiringError;
use crate::cluster::Cluster;

/// Interval between `falcon_db_pool_connections` gauge samples for the
/// `db-pool-metrics` task ([core/observability] catalog). Two atomic reads;
/// cadence matches the other samplers.
const DB_POOL_SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// The database, and this server's place among the ones on it.
pub(super) struct Database {
    pub(super) pool: Pool,
    pub(super) repos: Repositories,
    pub(super) cluster: Arc<Cluster>,
    pub(super) metrics_handle: JoinHandle<()>,
    /// Keeps every other server off a SQLite file while this one runs.
    pub(super) instance_lock: Option<InstanceLock>,
}

/// Connect (and, with `database.auto_migrate`, migrate) the pool and start
/// its gauge sampler. On SQLite this takes the instance lock first, so a
/// second server changes nothing; on PostgreSQL this server is one of
/// several, under a new id (adr/0075).
pub(super) async fn open(
    config: &FalconConfig,
    shutdown: &GracefulShutdown,
) -> Result<Database, WiringError> {
    let instance_lock = InstanceLock::acquire(&config.database).map_err(WiringError::Database)?;
    let pool = Pool::connect(&config.database)
        .await
        .map_err(WiringError::Database)?;
    if config.database.auto_migrate {
        pool.migrate().await.map_err(WiringError::Database)?;
    }
    let (repos, cluster) = match pool.backend() {
        Backend::Sqlite => (Repositories::from_pool(pool.clone()), Cluster::alone()),
        Backend::Postgres => {
            let me = ReplicaId::new();
            let repos = Repositories::for_replica(pool.clone(), me);
            let (address, ttl) = (config.peer_origin(), config.cluster.lease_ttl);
            info!(replica = %me, address = address.as_ref().map(tracing::field::display),
                "sharing the cameras with the other servers on this database");
            let cluster = Cluster::shared(repos.camera_leases.clone(), me, address, ttl);
            (repos, cluster)
        }
    };

    // Pool gauge sampler ([core/observability] catalog,
    // `falcon_db_pool_connections{state}`).
    let pool_for_metrics = pool.clone();
    let pool_metrics_cancel = shutdown.child_token();
    let pool_metrics_handle = spawn_supervised("db-pool-metrics", shutdown.clone(), move || {
        let (pool, cancel) = (pool_for_metrics.clone(), pool_metrics_cancel.clone());
        async move {
            let mut interval = tokio::time::interval(DB_POOL_SAMPLE_INTERVAL);
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => pool.sample_metrics(),
                }
            }
        }
    });
    Ok(Database {
        pool,
        repos,
        cluster,
        metrics_handle: pool_metrics_handle,
        instance_lock,
    })
}

/// Start taking part in the leases: the keeper, which gives them up once
/// `leaving` fires, and the listener for what the other servers signal.
/// Nothing on a server that is alone.
pub(super) fn spawn_cluster(
    cluster: &Arc<Cluster>,
    pool: &Pool,
    event_bus: &Arc<dyn EventBus>,
    shutdown: &GracefulShutdown,
    leaving: CancellationToken,
) -> Vec<JoinHandle<()>> {
    if !cluster.is_shared() {
        return Vec::new();
    }
    let health = Arc::new(HealthSignal::new("cluster:leases", event_bus.clone()));
    let keeper = spawn_supervised("camera-leases", shutdown.clone(), {
        let (cluster, closing) = (cluster.clone(), shutdown.child_token());
        move || {
            let cluster = cluster.clone();
            let (health, closing, leaving) = (health.clone(), closing.clone(), leaving.clone());
            async move { cluster.run(health, closing, leaving).await }
        }
    });
    let listener = spawn_supervised("cluster-signals", shutdown.clone(), {
        let (cluster, pool, cancel) = (cluster.clone(), pool.clone(), shutdown.child_token());
        move || {
            let (cluster, pool, cancel) = (cluster.clone(), pool.clone(), cancel.clone());
            async move { cluster.listen(pool, cancel).await }
        }
    });
    vec![keeper, listener]
}

/// Start the `health-recorder` task.
pub(super) fn spawn_health_recorder(
    event_bus: &Arc<dyn EventBus>,
    repos: &Repositories,
    shutdown: &GracefulShutdown,
) -> JoinHandle<()> {
    // Health recorder: persists every `SystemHealth` bus event into
    // `system_events`, which is what `GET /api/system/health-events` reads —
    // without this task the query would only ever see rows written by hand
    // ([core/event-bus] degradation-signaling convention).
    let bus = event_bus.clone();
    let mut first = Some(bus.subscribe());
    let health_repo = repos.system_events.clone();
    let health_cancel = shutdown.child_token();
    spawn_supervised("health-recorder", shutdown.clone(), move || {
        let events = first.take().unwrap_or_else(|| bus.subscribe());
        record_health_events(events, health_repo.clone(), health_cancel.clone())
    })
}

/// Persist every `SystemHealth` event from `sub` as a `system_events` row.
///
/// Severity mapping is pinned: `Up` → `Info`, `Degraded` → `Warn`, `Down` →
/// `Error`. Persistence is best-effort — a failed insert is logged and the
/// loop continues, because health reporting must not die over bookkeeping
/// (the live bus/subscription paths are unaffected either way).
pub(super) async fn record_health_events(
    sub: falcon_core::EventStream,
    repo: Arc<dyn SystemEventRepo>,
    cancel: tokio_util::sync::CancellationToken,
) {
    tokio::pin!(sub);
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            evt = sub.next() => match evt {
                Some(evt) => {
                    let falcon_core::EventPayload::SystemHealth(h) = &evt.payload else {
                        continue;
                    };
                    let severity = match h.status {
                        falcon_core::HealthStatus::Up => SystemEventSeverity::Info,
                        falcon_core::HealthStatus::Degraded => SystemEventSeverity::Warn,
                        falcon_core::HealthStatus::Down => SystemEventSeverity::Error,
                    };
                    let row = SystemEventRow {
                        id: evt.id,
                        occurred_at: evt.at,
                        component: h.component.clone(),
                        severity,
                        message: h.detail.clone().unwrap_or_else(|| {
                            match h.status {
                                falcon_core::HealthStatus::Up => "up",
                                falcon_core::HealthStatus::Degraded => "degraded",
                                falcon_core::HealthStatus::Down => "down",
                            }
                            .to_string()
                        }),
                        details: None,
                    };
                    if let Err(e) = repo.record(&row).await {
                        warn!(error = %e, component = %h.component,
                            "failed to persist system health event");
                    }
                }
                None => break,
            },
        }
    }
}
