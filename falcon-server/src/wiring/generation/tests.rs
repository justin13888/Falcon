#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::time::Duration;

use falcon_core::{
    CameraId, FaceSightingId, ReviewItemId, ReviewItemRow, ReviewSeverity, StillId, StillKind,
    StillRow, UnassignedFaceId, WallClock, await_with_timeout,
};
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

/// Run `test` with the lasting handles of a server over `infra`.
async fn with_lasting(infra: &TestInfra, test: impl AsyncFnOnce(&Lasting<'_>)) {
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
    let cluster = crate::cluster::Cluster::alone();
    let system_keys = testkit::envelope_over(
        Some([7; 32]),
        Arc::new(falcon_storage::MemoryDekStore::default()),
    );
    let (exports, export_workers) = wire_api::spawn_export_queue(
        &infra.media,
        &infra.repos,
        &system_keys,
        &cluster,
        &shutdown,
    );
    let push = Arc::new(crate::push_identity::PushIdentity::new(
        infra.repos.push_identity.clone(),
        system_keys,
    ));
    let wire_alerts::Alerts {
        engine,
        handles: alert_workers,
    } = wire_alerts::spawn_alerts(
        &infra.bus,
        &infra.repos,
        &clock,
        Arc::new(camera_stats.clone()),
        push.clone(),
        url::Url::parse("https://nvr.example").unwrap(),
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
        push: &push,
        disk_monitor: &None,
        camera_stats: &camera_stats,
        storage_writes: &storage_writes,
        cluster: &cluster,
        reloads: &reloads,
        shutdown: &shutdown,
    };

    test(&lasting).await;

    shutdown.trigger();
    let mut workers = vec![journal];
    workers.extend(export_workers);
    workers.extend(alert_workers);
    assert_eq!(
        await_with_timeout(workers, Duration::from_secs(10)).await,
        0
    );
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

    with_lasting(&infra, async |lasting| {
        for (enabled, retention_hours, max_faces, left) in
            [(true, 2, 500, 2), (true, 2, 1, 1), (false, 2, 500, 0)]
        {
            let mut settings = RuntimeSettings::default();
            settings.detection.enabled = false;
            settings.face.enabled = false;
            settings.face.memory_enabled = enabled;
            settings.face.memory_retention = Duration::from_secs(retention_hours * 60 * 60);
            settings.face.memory_max_faces = max_faces;
            let generation = Generation::start(lasting, &settings).await.unwrap();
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
    })
    .await;
}

/// adr/0083: `descriptions.enabled = false` keeps the descriptions there
/// are, and the API still answers them.
#[tokio::test]
async fn a_generation_without_descriptions_answers_the_stored_ones() {
    let infra = TestInfra::with_capacity(1024).await.unwrap();
    let camera_id = infra.insert_camera("porch").await.unwrap();
    let at = Timestamp::now();
    let item = ReviewItemRow {
        id: ReviewItemId::new(),
        camera_id,
        severity: ReviewSeverity::Alert,
        started_at: at,
        ended_at: None,
        labels: vec!["dog".into()],
        label_scores: BTreeMap::new(),
        zones: Vec::new(),
        recording_id: None,
        segment_id: None,
        acknowledged_at: None,
        bookmarked_at: None,
        false_positive_at: None,
    };
    infra.repos.reviews.upsert(&item).await.unwrap();
    let id = StillId::new();
    let still = StillRow {
        id,
        camera_id,
        kind: StillKind::Thumbnail,
        review_item_id: Some(item.id),
        label: Some("dog".into()),
        started_at: at,
        ended_at: at,
        width: 4,
        height: 4,
        tiles: None,
        storage_key: StillRow::key(camera_id, id),
        size_bytes: 1,
    };
    infra.repos.stills.insert(&still).await.unwrap();
    let text = b"A dog on a porch.".to_vec();
    let descriptions = &infra.repos.descriptions;
    assert!(descriptions.put(id, Some(text)).await.unwrap());

    with_lasting(&infra, async |lasting| {
        let mut settings = RuntimeSettings::default();
        settings.detection.enabled = false;
        settings.face.enabled = false;
        settings.descriptions.enabled = false;
        let generation = Generation::start(lasting, &settings).await.unwrap();
        let request = http::Request::builder()
            .uri(format!("/api/review/{}", item.id))
            .header(http::header::AUTHORIZATION, "Bearer any")
            .body(axum::body::Body::empty())
            .unwrap();
        let router = generation.router.clone();
        let answer = tower::ServiceExt::oneshot(router, request).await.unwrap();
        assert_eq!(answer.status(), http::StatusCode::OK);
        let body = axum::body::to_bytes(answer.into_body(), 1 << 16).await;
        let body: serde_json::Value = serde_json::from_slice(&body.unwrap()).unwrap();
        assert_eq!(body["description"], "A dog on a porch.");
        let tasks = generation.stop().await;
        assert_eq!(await_with_timeout(tasks, Duration::from_secs(10)).await, 0);
    })
    .await;
}
