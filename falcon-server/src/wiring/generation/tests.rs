#![allow(clippy::unwrap_used)]

use std::time::Duration;

use falcon_core::{CameraId, FaceSightingId, UnassignedFaceId, WallClock, await_with_timeout};
use falcon_db::UnassignedFaceRow;
use jiff::{SignedDuration, Timestamp};
use testkit::{ConfigBuilder, TestInfra};

use super::super::{wire_alerts, wire_api};
use super::*;

const HOUR: SignedDuration = SignedDuration::from_hours(1);

async fn keep_a_face(infra: &TestInfra, camera_id: CameraId, seen_at: Timestamp) {
    let row = UnassignedFaceRow {
        id: UnassignedFaceId::new(),
        sighting_id: FaceSightingId::new(),
        camera_id,
        seen_at,
        embedding: Vec::new(),
    };
    let rows = &infra.repos.unassigned_faces;
    rows.insert(&row, b"").await.unwrap();
}

/// adr/0074: each generation deletes the kept faces its settings no longer
/// allow, by age, by number, and all of them once the memory is off.
#[tokio::test]
async fn a_generation_deletes_the_kept_faces_its_settings_do_not_allow() {
    let infra = TestInfra::with_capacity(1024).await.unwrap();
    let camera = infra.insert_camera("porch").await.unwrap();
    let now = Timestamp::now();
    for age in [HOUR * 3, HOUR, HOUR] {
        keep_a_face(&infra, camera, now - age).await;
    }

    let config = ConfigBuilder::in_memory().build();
    let shutdown = GracefulShutdown::new();
    let clock = WallClock::shared();
    let probes = Probes::new();
    let sealer = testkit::credential_sealer(None);
    let hls_registry = HlsRegistry::new(0);
    let camera_stats = CameraStats::new();
    let storage_writes = Arc::new(HealthSignal::new("storage:writes", infra.bus.clone()));
    let authn = wire_api::authenticator(&config.auth, &config.server, &sealer, infra.repos.clone())
        .await
        .unwrap();
    let (journal_feed, journal) =
        wire_api::spawn_event_journal(&infra.bus, &infra.repos, &shutdown);
    let (exports, export_worker) =
        wire_api::spawn_export_queue(&infra.media, &infra.repos, &shutdown);
    let exports: Arc<dyn ClipExporter> = exports;
    let wire_alerts::Alerts {
        engine,
        handles: alert_workers,
    } = wire_alerts::spawn_alerts(
        &infra.bus,
        &infra.repos,
        &clock,
        Arc::new(camera_stats.clone()),
        &shutdown,
    )
    .unwrap();
    let alerts: Arc<dyn AlertNotifier> = engine;
    let (reloads, _reload_requests) = mpsc::channel(1);
    let lasting = Lasting {
        config: &config,
        probes: &probes,
        repos: &infra.repos,
        storage: &infra.storage,
        media: &infra.media,
        sealer: &sealer,
        event_bus: &infra.bus,
        clock: &clock,
        hls_registry: &hls_registry,
        authn: &authn,
        journal_feed: &journal_feed,
        exports: &exports,
        alerts: &alerts,
        disk_monitor: &None,
        camera_stats: &camera_stats,
        storage_writes: &storage_writes,
        cluster: &crate::cluster::Cluster::alone(),
        reloads: &reloads,
        shutdown: &shutdown,
    };

    for (enabled, retention_hours, max_faces, left) in
        [(true, 2, 500, 2), (true, 2, 1, 1), (false, 2, 500, 0)]
    {
        let mut settings = RuntimeSettings::default();
        settings.detection.enabled = false;
        settings.face.enabled = false;
        settings.face.memory_enabled = enabled;
        settings.face.memory_retention = Duration::from_secs(retention_hours * 60 * 60);
        settings.face.memory_max_faces = max_faces;
        let generation = Generation::start(&lasting, &settings).await.unwrap();
        // The first sweep is at the start.
        let swept = tokio::time::timeout(Duration::from_secs(10), async {
            let rows = &infra.repos.unassigned_faces;
            while rows.list(Timestamp::MIN).await.unwrap().len() != left {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(swept.is_ok(), "{left} faces left by {:?}", settings.face);
        let tasks = generation.stop().await;
        assert_eq!(await_with_timeout(tasks, Duration::from_secs(10)).await, 0);
    }

    shutdown.trigger();
    let mut workers = vec![journal, export_worker];
    workers.extend(alert_workers);
    assert_eq!(
        await_with_timeout(workers, Duration::from_secs(10)).await,
        0
    );
}
