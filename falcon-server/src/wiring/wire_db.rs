//! Database wiring: the pool, its gauge sampler, and the health recorder
//! that persists `SystemHealth` bus events.

use std::sync::Arc;

use falcon_core::{EventBus, FalconConfig, GracefulShutdown, spawn_supervised};
use falcon_db::{Pool, Repositories, SystemEventRepo, SystemEventRow, SystemEventSeverity};
use futures::StreamExt as _;
use tokio::task::JoinHandle;
use tracing::warn;

use super::WiringError;

/// Interval between `falcon_db_pool_connections` gauge samples for the
/// `db-pool-metrics` task ([core/observability] catalog). Two atomic reads;
/// cadence matches the other samplers.
const DB_POOL_SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Connect (and, with `database.auto_migrate`, migrate) the pool and start
/// its gauge sampler.
pub(super) async fn open(
    config: &FalconConfig,
    shutdown: &GracefulShutdown,
) -> Result<(Pool, Repositories, JoinHandle<()>), WiringError> {
    let pool = Pool::connect(&config.database)
        .await
        .map_err(WiringError::Database)?;
    if config.database.auto_migrate {
        pool.migrate().await.map_err(WiringError::Database)?;
    }
    let repos = Repositories::from_pool(pool.clone());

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
    Ok((pool, repos, pool_metrics_handle))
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
