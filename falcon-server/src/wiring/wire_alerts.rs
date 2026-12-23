//! Alerting wiring (adr/0071): the rule engine on the bus, the monitor that
//! puts system faults to it, and the outbox worker that delivers what it records. Analysis publishes review items
//! through `PublishingReviewSink` (see `wire_analysis`); the API sends test
//! notifications through the engine.

use std::sync::Arc;

use falcon_alerts::{AlertEngine, FaultMonitor, HttpSender, OutboxWorker};
use falcon_core::{CameraWatch, Clock, EventBus, GracefulShutdown, spawn_supervised};
use falcon_db::Repositories;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// The running alert workers.
pub(super) struct Alerts {
    /// Evaluates review items, and sends test notifications for the API.
    pub(super) engine: Arc<AlertEngine>,
    pub(super) handles: [JoinHandle<()>; 3],
}

/// Start the rule engine, the fault monitor over `cameras` and the outbox
/// worker, each supervised and stopped by `shutdown`. The first two
/// subscribe here, before anything that publishes to them starts.
///
/// # Errors
///
/// When the HTTP client the outbox sends with cannot be built.
pub(super) fn spawn_alerts(
    event_bus: &Arc<dyn EventBus>,
    repos: &Repositories,
    clock: &Arc<dyn Clock>,
    cameras: Arc<dyn CameraWatch>,
    shutdown: &GracefulShutdown,
) -> eyre::Result<Alerts> {
    let store = Arc::new(repos.clone());
    let wake = Arc::new(Notify::new());
    let engine = Arc::new(AlertEngine::new(
        store.clone(),
        event_bus.clone(),
        clock.clone(),
        wake.clone(),
    ));
    let sender = HttpSender::new()
        .map_err(|e| eyre::eyre!("alert delivery HTTP client could not be built: {e}"))?;
    let outbox = OutboxWorker::new(store, Arc::new(sender), clock.clone(), wake);
    let engine_handle = spawn_supervised("alert-engine", shutdown.clone(), {
        let (engine, bus, cancel) = (engine.clone(), event_bus.clone(), shutdown.child_token());
        let mut first = Some(bus.subscribe());
        move || {
            let events = first.take().unwrap_or_else(|| bus.subscribe());
            engine.clone().run(events, cancel.clone())
        }
    });
    let monitor = Arc::new(FaultMonitor::new(engine.clone(), cameras, clock.clone()));
    let monitor_handle = spawn_supervised("fault-monitor", shutdown.clone(), {
        let (bus, cancel) = (event_bus.clone(), shutdown.child_token());
        let mut first = Some(bus.subscribe());
        move || {
            let events = first.take().unwrap_or_else(|| bus.subscribe());
            monitor.clone().run(events, cancel.clone())
        }
    });
    let outbox_handle = spawn_supervised("alert-outbox", shutdown.clone(), {
        let cancel = shutdown.child_token();
        move || outbox.clone().run(cancel.clone())
    });
    Ok(Alerts {
        engine,
        handles: [engine_handle, monitor_handle, outbox_handle],
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use falcon_core::{
        AlertNotification, AlertRule, AlertRuleId, AlertTrigger, ArmingMode, ArmingState,
        BroadcastEventBus, CameraId, CameraStats, Event, EventPayload, HealthSignal, ReviewItemId,
        ReviewItemRow, ReviewSeverity, UserId, WallClock, await_with_timeout,
    };
    use falcon_db::{Pool, Role, User};
    use futures::StreamExt as _;
    use jiff::Timestamp;

    use super::*;

    async fn next_notification(events: &mut falcon_core::EventStream) -> AlertNotification {
        loop {
            match events.next().await.unwrap().payload {
                EventPayload::AlertNotification(n) => break n,
                EventPayload::ReviewItem(_) | EventPayload::SystemHealth(_) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    /// A review item on the bus reaches the supervised engine, and a store's
    /// fault the fault monitor, even in a disarmed household; each is
    /// recorded and published, and shutdown stops every worker.
    #[tokio::test]
    async fn the_workers_hear_review_items_and_faults_and_stop() {
        let repos = Repositories::from_pool(Pool::connect_in_memory_for_tests().await.unwrap());
        let now = Timestamp::now();
        let user = User {
            id: UserId::new(),
            username: "ada".into(),
            display_name: None,
            password_hash: None,
            role: Role::Admin,
            all_cameras: false,
            disabled: false,
            oidc: None,
            created_at: now,
            updated_at: now,
        };
        repos.users.create(&user).await.unwrap();
        repos
            .alert_rules
            .create(&AlertRule {
                id: AlertRuleId::new(),
                user_id: user.id,
                name: "All".into(),
                enabled: true,
                triggers: vec![AlertTrigger::ReviewItem, AlertTrigger::StorageFailure],
                cameras: Vec::new(),
                camera_groups: Vec::new(),
                labels: Vec::new(),
                zones: Vec::new(),
                severities: vec![ReviewSeverity::Alert],
                arming_modes: vec![ArmingMode::Home, ArmingMode::Away],
                faults_follow_arming: false,
                camera_offline_seconds: 30,
                replication_lag_seconds: 3_600,
                cooldown_seconds: 0,
                quiet_hours: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
        let shutdown = GracefulShutdown::new();
        let alerts = spawn_alerts(
            &bus,
            &repos,
            &WallClock::shared(),
            Arc::new(CameraStats::new()),
            &shutdown,
        )
        .unwrap();
        let mut events = bus.subscribe();
        let item = ReviewItemRow {
            id: ReviewItemId::new(),
            camera_id: CameraId::new(),
            severity: ReviewSeverity::Alert,
            started_at: now,
            ended_at: None,
            labels: vec!["person".into()],
            label_scores: std::collections::BTreeMap::new(),
            zones: Vec::new(),
            recording_id: None,
            segment_id: None,
            acknowledged_at: None,
            bookmarked_at: None,
            false_positive_at: None,
        };
        bus.publish(Event::new(EventPayload::ReviewItem(item.clone())));
        let seen = next_notification(&mut events).await;
        assert_eq!(seen.review_item_id, Some(item.id));
        repos
            .arming
            .set(&ArmingState {
                mode: ArmingMode::Off,
                set_at: now,
                ..ArmingState::default()
            })
            .await
            .unwrap();
        HealthSignal::new("storage:writes", bus.clone()).degrade("full");
        let fault = next_notification(&mut events).await;
        assert_eq!(fault.trigger, Some(AlertTrigger::StorageFailure));
        assert_eq!(
            repos
                .alert_notifications
                .list_for_user(user.id, 10, 0)
                .await
                .unwrap(),
            vec![fault, seen]
        );
        shutdown.trigger();
        let pending = await_with_timeout(alerts.handles, std::time::Duration::from_secs(5)).await;
        assert_eq!(pending, 0);
    }
}
