//! Alerting wiring (adr/0072): the rule engine on the bus, the monitor that
//! puts system faults to it, and the outbox worker that delivers what it records. Analysis publishes review items
//! through `PublishingReviewSink` (see `wire_analysis`); the API sends test
//! notifications through the engine.

use std::sync::Arc;

use falcon_alerts::{AlertEngine, FaultMonitor, HttpSender, OutboxWorker};
use falcon_core::{CameraWatch, Clock, EventBus, GracefulShutdown, spawn_supervised};
use falcon_db::Repositories;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use url::Url;

use crate::push_identity::PushIdentity;

/// The running alert workers.
pub(super) struct Alerts {
    /// Evaluates review items, and sends test notifications for the API.
    pub(super) engine: Arc<AlertEngine>,
    pub(super) handles: [JoinHandle<()>; 3],
}

/// Start the rule engine, the fault monitor over `cameras` and the outbox
/// worker, each supervised and stopped by `shutdown`. Browsers are sent to as
/// `push`, with notifications that lead to the web app at `app`. The first two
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
    push: Arc<PushIdentity>,
    app: Url,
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
        .map_err(|e| eyre::eyre!("alert delivery HTTP client could not be built: {e}"))?
        .with_browsers(push, app);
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
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use falcon_core::{
        AlertNotification, AlertRule, AlertRuleId, AlertTrigger, ArmingMode, ArmingState,
        BroadcastEventBus, CameraId, CameraStats, Event, EventPayload, HealthSignal, ReviewItemId,
        ReviewItemRow, ReviewSeverity, UserId, WallClock, await_with_timeout,
    };
    use falcon_db::{Chunk, ChunkState, ChunkTier, Pool, Role, User};
    use futures::{FutureExt as _, StreamExt as _};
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

    fn admin(now: Timestamp) -> User {
        User {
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
        }
    }

    fn rule(user_id: UserId, triggers: Vec<AlertTrigger>, now: Timestamp) -> AlertRule {
        AlertRule {
            id: AlertRuleId::new(),
            user_id,
            name: "All".into(),
            enabled: true,
            triggers,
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
        }
    }

    /// A review item on the bus reaches the supervised engine, and a store's
    /// fault the fault monitor, even in a disarmed household; each is
    /// recorded and published, and shutdown stops every worker.
    #[tokio::test]
    async fn the_workers_hear_review_items_and_faults_and_stop() {
        let repos = Repositories::from_pool(Pool::connect_in_memory_for_tests().await.unwrap());
        let now = Timestamp::now();
        let user = admin(now);
        repos.users.create(&user).await.unwrap();
        repos
            .alert_rules
            .create(&rule(
                user.id,
                vec![AlertTrigger::ReviewItem, AlertTrigger::StorageFailure],
                now,
            ))
            .await
            .unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
        let shutdown = GracefulShutdown::new();
        let alerts = spawn_alerts(
            &bus,
            &repos,
            &WallClock::shared(),
            Arc::new(CameraStats::new()),
            Arc::new(PushIdentity::new(
                repos.push_identity.clone(),
                testkit::envelope_over(
                    Some([7; 32]),
                    Arc::new(falcon_storage::MemoryDekStore::default()),
                ),
            )),
            Url::parse("https://nvr.example").unwrap(),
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

    /// What the wired sweeper publishes, in the order it does, is one alert
    /// for each spell of eviction, though each takes it two passes.
    #[tokio::test]
    async fn each_spell_of_the_sweepers_eviction_is_one_alert() {
        let mut config = testkit::ConfigBuilder::in_memory().build();
        config.storage.evict_horizon = std::time::Duration::ZERO;
        config.storage.store_quota_bytes = 1_000;
        let repos = Repositories::from_pool(Pool::connect_in_memory_for_tests().await.unwrap());
        let now = Timestamp::now();
        let user = admin(now);
        repos.users.create(&user).await.unwrap();
        repos
            .alert_rules
            .create(&rule(user.id, vec![AlertTrigger::FootageEvicted], now))
            .await
            .unwrap();
        let camera = testkit::camera_row(CameraId::new(), "yard");
        repos.cameras.create(&camera).await.unwrap();
        // Long enough ago that nothing counts as being written now.
        let at = now - jiff::SignedDuration::from_hours(24);
        let recording = repos.recordings.start(camera.id, at).await.unwrap().id;

        let stack = crate::wiring::wire_storage::build_storage(&config, &repos)
            .await
            .unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let mut events = bus.subscribe();
        let sweeper = crate::wiring::wire_record::retention_sweeper(
            &config,
            &stack.storage,
            stack.media.identities(),
            &repos,
            &None,
            &bus,
        );
        let clock = WallClock::shared();
        let engine = AlertEngine::new(
            Arc::new(repos.clone()),
            Arc::new(BroadcastEventBus::new(64)),
            clock.clone(),
            Arc::new(Notify::new()),
        );
        let monitor = FaultMonitor::new(Arc::new(engine), Arc::new(CameraStats::new()), clock);

        for spell in 0..2 {
            // 2,500 bytes over the quota, so more than one pass may take.
            let stored = repos.chunks.sealed_bytes().await.unwrap();
            for i in 0..(3_500 - stored) / 100 {
                let chunk = Chunk {
                    storage_key: format!("cameras/c/{spell}-{i}.chunk"),
                    recording_id: recording,
                    camera_id: camera.id,
                    started_at: at,
                    ended_at: at,
                    size_bytes: 0,
                    state: ChunkState::Open,
                    motion: false,
                    tier: ChunkTier::Pending,
                };
                repos.chunks.open(&chunk).await.unwrap();
                repos
                    .chunks
                    .seal(&chunk.storage_key, at, 100, false)
                    .await
                    .unwrap();
            }
            let mut alerts = Vec::new();
            for pass in 0..2 {
                assert!(sweeper.evict_if_pressured().await.unwrap() > 0, "{pass}");
                while let Some(Some(event)) = events.next().now_or_never() {
                    alerts.extend(monitor.observe(event).await);
                }
            }
            assert_eq!(sweeper.evict_if_pressured().await.unwrap(), 0);
            assert_eq!(alerts.len(), 1, "spell {spell}");
            assert_eq!(alerts[0].trigger, Some(AlertTrigger::FootageEvicted));
        }
    }
}
