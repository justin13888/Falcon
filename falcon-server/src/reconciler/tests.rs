#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use falcon_core::{CameraPassword, GracefulShutdown};
use falcon_storage::CameraCredentials;
use testkit::{TestInfra, camera_record, credential_sealer, synthetic_camera_config};

use super::*;
use crate::camera_registry::test_registry;
use falcon_core::CameraConfig;
use url::Url;

const KEY: [u8; 32] = [9; 32];

/// A synthetic camera fast enough to write segments within milliseconds.
fn fast_camera(name: &str) -> CameraConfig {
    let mut cfg = synthetic_camera_config(CameraId::new());
    cfg.name = name.to_owned();
    cfg.url = Url::parse("synthetic://test/stream?fps=200&keyframe_every=5").unwrap();
    cfg.segment_duration_seconds = 1.0;
    cfg
}

struct Rig {
    infra: TestInfra,
    shutdown: GracefulShutdown,
    reconciler: Arc<Reconciler>,
}

impl Rig {
    async fn new() -> Self {
        Self::beside(TestInfra::new().await.unwrap(), Cluster::alone())
    }

    /// A server with `cluster`'s place on `infra`'s database.
    fn beside(infra: TestInfra, cluster: Arc<Cluster>) -> Self {
        let shutdown = GracefulShutdown::new();
        let registry = test_registry(&infra, &shutdown, None);
        let sealer = credential_sealer(Some(KEY));
        let reconciler = Reconciler::new(registry, infra.repos.clone(), sealer, cluster);
        Self {
            infra,
            shutdown,
            reconciler,
        }
    }

    async fn store(&self, cfg: &CameraConfig) {
        self.infra
            .repos
            .cameras
            .create_record(&camera_record(cfg))
            .await
            .unwrap();
    }

    async fn running(&self, id: CameraId) -> Option<i64> {
        self.reconciler
            .registry()
            .running_revisions()
            .await
            .get(&id)
            .copied()
    }

    async fn segments(&self, id: CameraId) -> usize {
        let mut n = 0;
        for rec in self
            .infra
            .repos
            .recordings
            .list_for_camera(id, 50, 0)
            .await
            .unwrap()
        {
            n += self
                .infra
                .repos
                .segments
                .list_for_recording(rec.id, 500, 0)
                .await
                .unwrap()
                .len();
        }
        n
    }

    /// Poll until `id` has written more than `after` segments.
    async fn records_past(&self, id: CameraId, after: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let n = self.segments(id).await;
            if n > after {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "camera {id} wrote {n} segments, not more than {after}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Acceptance (issue 44): a camera added, edited and removed in the
/// database takes effect in the running process, with no restart. The
/// edit rebuilds the chain on the new revision; the removal stops it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adding_editing_and_removing_a_camera_applies_without_a_restart() {
    let rig = Rig::new().await;
    let cfg = fast_camera("porch");
    let id = cfg.id;

    rig.store(&cfg).await;
    assert_eq!(rig.reconciler.apply(id).await.unwrap(), Applied::Started);
    assert_eq!(rig.running(id).await, Some(1));
    rig.records_past(id, 0).await;
    assert_eq!(rig.reconciler.apply(id).await.unwrap(), Applied::Current);

    let mut record = rig
        .infra
        .repos
        .cameras
        .get_record(id)
        .await
        .unwrap()
        .unwrap();
    record.camera.name = "front porch".into();
    record.settings.segment_duration_seconds = 2.0;
    let revision = rig
        .infra
        .repos
        .cameras
        .update_record(&record)
        .await
        .unwrap();
    assert_eq!(revision, 2);
    let before = rig.segments(id).await;
    assert_eq!(rig.reconciler.apply(id).await.unwrap(), Applied::Started);
    assert_eq!(
        rig.running(id).await,
        Some(2),
        "rebuilt on the new revision"
    );
    rig.records_past(id, before).await;

    rig.infra.repos.cameras.delete(id).await.unwrap();
    assert_eq!(rig.reconciler.apply(id).await.unwrap(), Applied::Stopped);
    assert_eq!(rig.running(id).await, None);
    assert_eq!(rig.reconciler.apply(id).await.unwrap(), Applied::Absent);
    assert!(
        !rig.shutdown.is_shutting_down(),
        "camera changes never trip process shutdown"
    );
}

/// The poll applies writes made by another process (an import, another
/// replica): a stored camera starts, a changed one rebuilds, a deleted one
/// stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_poll_applies_changes_made_elsewhere() {
    let rig = Rig::new().await;
    let (a, b) = (fast_camera("a"), fast_camera("b"));
    rig.store(&a).await;
    rig.store(&b).await;
    assert_eq!(rig.reconciler.reconcile_all().await.unwrap(), 0);
    assert_eq!(rig.running(a.id).await, Some(1));
    assert_eq!(rig.running(b.id).await, Some(1));

    rig.infra
        .repos
        .cameras
        .set_zones(
            a.id,
            Some(vec![falcon_core::ZoneConfig {
                name: "door".into(),
                polygon: vec![[0.1, 0.1], [0.9, 0.1], [0.9, 0.9]],
                ..falcon_core::ZoneConfig::default()
            }]),
        )
        .await
        .unwrap();
    rig.infra.repos.cameras.delete(b.id).await.unwrap();
    assert_eq!(rig.reconciler.reconcile_all().await.unwrap(), 0);
    assert_eq!(rig.running(a.id).await, Some(2));
    assert_eq!(rig.running(b.id).await, None);
    rig.reconciler.registry().stop(a.id).await;
}

/// A camera that cannot be built is marked unhealthy with the reason and
/// left alone by the poll until its configuration changes; the fix then
/// applies without a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_that_cannot_start_is_unhealthy_until_it_changes() {
    let rig = Rig::new().await;
    let mut cfg = fast_camera("bad");
    cfg.url = Url::parse("http://cam.lan/mjpeg").unwrap();
    rig.store(&cfg).await;

    assert_eq!(rig.reconciler.reconcile_all().await.unwrap(), 1);
    let row = rig.infra.repos.cameras.get(cfg.id).await.unwrap().unwrap();
    assert_eq!(row.state, CameraState::Unhealthy);
    assert!(row.state_detail.is_some());
    assert_eq!(
        rig.reconciler.reconcile_all().await.unwrap(),
        0,
        "the failed revision is not retried"
    );

    let mut record = rig
        .infra
        .repos
        .cameras
        .get_record(cfg.id)
        .await
        .unwrap()
        .unwrap();
    record.camera.url = "synthetic://test/stream?fps=200&keyframe_every=5".into();
    rig.infra
        .repos
        .cameras
        .update_record(&record)
        .await
        .unwrap();
    assert_eq!(rig.reconciler.reconcile_all().await.unwrap(), 0);
    assert_eq!(rig.running(cfg.id).await, Some(2));
    rig.reconciler.registry().stop(cfg.id).await;
}

/// Issue 104: a row stored before credentials moved to the sealed field
/// (migration 0016) may hold them in a URL. It never runs: the camera is
/// unhealthy with a detail naming the fix, and neither that detail nor the
/// reason the reconciler logs carries the credentials, even from a URL
/// that no longer parses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credentials_stored_in_a_url_are_refused_without_echoing_them() {
    let rig = Rig::new().await;
    for (name, url, substream, onvif) in [
        ("both", "rtsp://admin:hunter2@cam.lan/main", None, None),
        ("user-only", "rtsp://hunter2@cam.lan/main", None, None),
        (
            "unparsable",
            "rtsp://admin:hunter2@cam.lan:99999/main",
            None,
            None,
        ),
        (
            "substream",
            "rtsp://cam.lan/main",
            Some("rtsp://admin:hunter2@cam.lan/sub"),
            None,
        ),
        (
            "onvif",
            "rtsp://cam.lan/main",
            None,
            Some("http://admin:hunter2@cam.lan/onvif/device_service"),
        ),
    ] {
        let mut cfg = fast_camera(name);
        cfg.substream_url = substream.map(|s| Url::parse(s).unwrap());
        cfg.onvif_url = onvif.map(|s| Url::parse(s).unwrap());
        let mut record = camera_record(&cfg);
        record.camera.url = url.to_owned();
        rig.infra
            .repos
            .cameras
            .create_record(&record)
            .await
            .unwrap();

        let reason = rig.reconciler.apply(cfg.id).await.unwrap_err();
        assert!(!reason.contains("hunter2"), "{name}: {reason}");
        assert_eq!(rig.running(cfg.id).await, None, "{name}: never runs");
        let row = rig.infra.repos.cameras.get(cfg.id).await.unwrap().unwrap();
        assert_eq!(row.state, CameraState::Unhealthy, "{name}");
        let detail = row.state_detail.unwrap();
        assert!(!detail.contains("hunter2"), "{name}: {detail}");
        if name != "unparsable" {
            assert!(
                detail.contains("must not carry credentials"),
                "{name}: {detail}"
            );
        }
        if name == "onvif" {
            assert!(detail.starts_with("settings.onvif_url "), "{detail}");
        }

        // The fix is an edit that stores every URL without userinfo: the
        // new revision runs and the camera leaves Unhealthy.
        let mut record = rig
            .infra
            .repos
            .cameras
            .get_record(cfg.id)
            .await
            .unwrap()
            .unwrap();
        record.camera.url = cfg.url.to_string();
        record.settings.substream_url = None;
        record.settings.onvif_url = None;
        rig.infra
            .repos
            .cameras
            .update_record(&record)
            .await
            .unwrap();
        assert_eq!(
            rig.reconciler.apply(cfg.id).await.unwrap(),
            Applied::Started,
            "{name}"
        );
        assert_eq!(rig.running(cfg.id).await, Some(2), "{name}");
        // The supervisor marks the camera healthy on connecting, before
        // the first segment is written.
        rig.records_past(cfg.id, 0).await;
        let row = rig.infra.repos.cameras.get(cfg.id).await.unwrap().unwrap();
        assert_eq!(row.state, CameraState::Healthy, "{name}");
        rig.reconciler.registry().stop(cfg.id).await;
    }
}

/// Acceptance (issue 44): the chain receives the credentials the database
/// holds sealed, opened with the master key; another key cannot open them.
#[tokio::test]
async fn sealed_credentials_are_opened_for_the_chain() {
    let cfg = fast_camera("gate");
    let mut record = camera_record(&cfg);
    let credentials = CameraCredentials {
        username: "viewer".into(),
        password: CameraPassword::new("hunter2"),
    };
    // One store of data keys, as one database: the sealer that writes and
    // the one that reads share it.
    let deks: Arc<dyn falcon_storage::DekStore> =
        Arc::new(falcon_storage::MemoryDekStore::default());
    let over = |key| CredentialSealer::new(testkit::envelope_over(key, deks.clone()));
    record.credentials_sealed = Some(over(Some(KEY)).seal(cfg.id, &credentials).await.unwrap());
    let built = camera_config(&record, None, &over(Some(KEY)))
        .await
        .unwrap();
    assert_eq!(built.username.as_deref(), Some("viewer"));
    assert_eq!(built.password.unwrap().expose(), "hunter2");
    assert!(built.password_env.is_none());

    for sealer in [over(Some([1; 32])), over(None)] {
        let err = camera_config(&record, None, &sealer).await.unwrap_err();
        assert!(err.contains("master key"), "{err}");
    }
}

/// A camera added at runtime runs every stored setting, its substream
/// included: nothing is pinned for a camera that was not in a file.
#[tokio::test]
async fn a_stored_camera_runs_its_own_settings() {
    let mut cfg = fast_camera("drive");
    cfg.substream_url = Some(Url::parse("synthetic://test/sub?fps=200").unwrap());
    cfg.llhls = true;
    cfg.recording = falcon_core::RecordingSettings {
        mode: falcon_core::RecordingMode::Motion,
        ..falcon_core::RecordingSettings::default()
    };
    let built = camera_config(
        &camera_record(&cfg),
        Some(cfg.recording.clone()),
        &credential_sealer(None),
    )
    .await
    .unwrap();
    assert_eq!(built.substream_url, cfg.substream_url);
    assert_eq!(built.recording, cfg.recording);
    let bare = camera_config(&camera_record(&cfg), None, &credential_sealer(None))
        .await
        .unwrap();
    assert_eq!(
        bare.recording,
        falcon_core::RecordingSettings::keep_forever(),
        "a camera without recording settings records continuously, kept forever"
    );
    assert_eq!(built.settings(), cfg.settings());
    assert_eq!(built.identity(), cfg.identity());
}

/// Issue #46: of two servers on one database each camera runs on exactly
/// one. It moves when the shares change, only once its chain has stopped,
/// its footage plays from both, and a deletion made through either stops it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn servers_hand_cameras_over_and_serve_each_others_footage() {
    let infra = TestInfra::new().await.unwrap();
    let member = || {
        let leases = infra.repos.camera_leases.clone();
        let ttl = Duration::from_secs(60);
        Cluster::shared(leases, falcon_core::ReplicaId::new(), None, ttl)
    };
    let a = Rig::beside(infra.clone(), member());
    let b = Rig::beside(infra.clone(), member());
    let (front, back) = (fast_camera("front"), fast_camera("back"));
    a.store(&front).await;
    a.store(&back).await;
    let running = async |rig: &Rig| -> HashSet<CameraId> {
        let running = rig.reconciler.registry().running_revisions().await;
        running.into_keys().collect()
    };

    a.reconciler.cluster.beat_now().await;
    assert_eq!(a.reconciler.reconcile_all().await.unwrap(), 0);
    assert_eq!(running(&a).await, HashSet::from([front.id, back.id]));

    // B joins; A stops one of them and only then lets go of it.
    b.reconciler.cluster.beat_now().await;
    a.reconciler.cluster.beat_now().await;
    b.reconciler.cluster.beat_now().await;
    b.reconciler.reconcile_all().await.unwrap();
    assert!(running(&b).await.is_empty(), "A still runs both");
    a.reconciler.reconcile_all().await.unwrap();
    b.reconciler.cluster.beat_now().await;
    b.reconciler.reconcile_all().await.unwrap();
    let (on_a, on_b) = (running(&a).await, running(&b).await);
    assert_eq!((on_a.len(), on_b.len()), (1, 1));
    assert!(on_a.is_disjoint(&on_b));
    let moved = *on_b.iter().next().unwrap();
    for rig in [&a, &b] {
        for id in [front.id, back.id] {
            assert!(rig.reconciler.registry().serves(id), "{id} plays from both");
        }
    }

    // Deleted through A, which does not run it.
    infra.repos.cameras.delete(moved).await.unwrap();
    assert_eq!(a.reconciler.apply(moved).await.unwrap(), Applied::Elsewhere);
    b.reconciler.reconcile_all().await.unwrap();
    a.reconciler.reconcile_all().await.unwrap();
    assert!(running(&b).await.is_empty());
    for rig in [&a, &b] {
        assert!(!rig.reconciler.registry().serves(moved));
        rig.reconciler.registry().stop_all().await;
        rig.shutdown.trigger();
    }
}

/// Issue #46: a camera this server loses stops at once, before and without
/// a reconcile, and runs again when it is this server's again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_camera_stops_at_once() {
    let infra = TestInfra::new().await.unwrap();
    let leases = infra.repos.camera_leases.clone();
    let ttl = Duration::from_secs(60);
    let cluster = Cluster::shared(leases, falcon_core::ReplicaId::new(), None, ttl);
    let rig = Rig::beside(infra, cluster.clone());
    let cfg = fast_camera("porch");
    rig.store(&cfg).await;
    cluster.beat_now().await;
    rig.reconciler.reconcile_all().await.unwrap();
    rig.records_past(cfg.id, 0).await;
    let guard = rig
        .reconciler
        .spawn_guard(&rig.shutdown, rig.shutdown.child_token());

    cluster.fence_now();
    // Wait for the guard, then see that nothing more is written.
    while rig.running(cfg.id).await == Some(1) {
        tokio::task::yield_now().await;
    }
    rig.reconciler.reconcile_all().await.unwrap();
    assert_eq!(rig.running(cfg.id).await, None);
    let written = rig.segments(cfg.id).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.segments(cfg.id).await, written);

    cluster.beat_now().await;
    rig.reconciler.reconcile_all().await.unwrap();
    rig.records_past(cfg.id, written).await;
    rig.reconciler.registry().stop_all().await;
    rig.shutdown.trigger();
    guard.await.unwrap();
}
