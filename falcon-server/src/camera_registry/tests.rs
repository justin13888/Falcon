use std::time::Duration;

use testkit::{TestInfra, synthetic_camera_config};
use url::Url;

use super::*;
use futures::StreamExt as _;

/// Fast synthetic cadence so recordings/segments appear within
/// milliseconds, not the default one-keyframe-per-2s.
fn fast_camera(id: CameraId, name: &str) -> CameraConfig {
    let mut cfg = synthetic_camera_config(id);
    cfg.name = name.to_string();
    cfg.url = Url::parse("synthetic://test/stream?fps=200&keyframe_every=5").unwrap();
    cfg.segment_duration_seconds = 1.0;
    cfg
}

async fn registry_over(infra: &TestInfra, shutdown: &GracefulShutdown) -> Arc<CameraRegistry> {
    registry_with(infra, shutdown, None)
}

fn registry_with(
    infra: &TestInfra,
    shutdown: &GracefulShutdown,
    analysis: Option<Arc<crate::wiring::AnalysisRig>>,
) -> Arc<CameraRegistry> {
    test_registry(infra, shutdown, analysis)
}

async fn segment_count(infra: &TestInfra, id: CameraId) -> usize {
    let recordings = infra
        .repos
        .recordings
        .list_for_camera(id, 50, 0)
        .await
        .unwrap();
    let mut n = 0;
    for rec in recordings {
        n += infra
            .repos
            .segments
            .list_for_recording(rec.id, 500, 0)
            .await
            .unwrap()
            .len();
    }
    n
}

async fn wait_for_segments(infra: &TestInfra, id: CameraId, at_least: usize) -> usize {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let n = segment_count(infra, id).await;
        if n >= at_least {
            return n;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "camera {id} produced only {n} segments before the deadline"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// S70: a camera added at runtime (no restart) begins recording — its
/// chain writes recording + segment rows and registers an HLS assembler.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_added_camera_begins_recording() {
    let infra = TestInfra::new().await.unwrap();
    let shutdown = GracefulShutdown::new();
    let registry = registry_over(&infra, &shutdown).await;

    let id = CameraId::new();
    let cfg = fast_camera(id, "runtime-cam");
    infra
        .insert_camera_row(&testkit::camera_row(id, "runtime-cam"))
        .await
        .unwrap();

    registry.start(&cfg, 1).await.unwrap();
    assert!(registry.is_running(id).await);
    assert!(registry.deps.hls_registry.get(id).is_some());

    wait_for_segments(&infra, id, 2).await;

    registry.stop(id).await;
    assert!(
        !shutdown.is_shutting_down(),
        "camera lifecycle must not trip process shutdown"
    );
}

/// adr/0060: a running chain reports its stream's rate and its footage,
/// and stops being reported once it stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_camera_is_measured_until_it_stops() {
    let infra = TestInfra::new().await.unwrap();
    let shutdown = GracefulShutdown::new();
    let registry = registry_over(&infra, &shutdown).await;
    let id = CameraId::new();
    infra
        .insert_camera_row(&testkit::camera_row(id, "measured"))
        .await
        .unwrap();
    assert!(registry.deps.stats.snapshot(id).is_none());
    registry
        .start(&fast_camera(id, "measured"), 1)
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let snapshot = registry.deps.stats.snapshot(id).unwrap();
        if let (Some(rate), Some(_)) = (snapshot.stream, snapshot.last_footage_at)
            && rate.frames_per_second > 0.0
            && rate.bits_per_second > 0.0
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never measured: {snapshot:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    registry.stop(id).await;
    assert!(registry.deps.stats.snapshot(id).is_none());
}

/// adr/0072: a camera stopped while its store failed does not leave
/// `storage:writes` degraded, and another camera's failure stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_camera_leaves_no_storage_fault_behind() {
    let infra = TestInfra::new().await.unwrap();
    let shutdown = GracefulShutdown::new();
    let registry = registry_over(&infra, &shutdown).await;
    let health = &registry.deps.storage_writes;
    let ids = [CameraId::new(), CameraId::new()];
    for (id, name) in ids.into_iter().zip(["one", "two"]) {
        infra
            .insert_camera_row(&testkit::camera_row(id, name))
            .await
            .unwrap();
        registry.start(&fast_camera(id, name), 1).await.unwrap();
        health.degrade_cause(id.to_string(), "full");
    }
    registry.stop(ids[0]).await;
    assert!(health.is_degraded());
    registry.stop(ids[1]).await;
    assert!(!health.is_degraded());
}

/// adr/0065: every running camera's main keyframes reach the snapshot
/// source, whatever else reads them, until it stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_camera_answers_snapshots_until_it_stops() {
    use falcon_api::{SnapshotError, SnapshotSource as _};
    let infra = TestInfra::new().await.unwrap();
    let shutdown = GracefulShutdown::new();
    let registry = registry_over(&infra, &shutdown).await;
    let id = CameraId::new();
    infra
        .insert_camera_row(&testkit::camera_row(id, "shown"))
        .await
        .unwrap();
    registry.start(&fast_camera(id, "shown"), 1).await.unwrap();
    // The synthetic stream's access units are not pictures, so a held
    // one is refused as undecodable rather than as missing.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while registry.deps.snapshots.snapshot(id).await != Err(SnapshotError::Undecodable) {
        assert!(std::time::Instant::now() < deadline, "no keyframe was held");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    registry.stop(id).await;
    assert_eq!(
        registry.deps.snapshots.snapshot(id).await,
        Err(SnapshotError::NoKeyframe)
    );
}

/// S70: a removed camera stops cleanly — tasks join, the HLS assembler
/// deregisters, segment production halts, and the process keeps running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removed_camera_stops_cleanly_and_releases_resources() {
    let infra = TestInfra::new().await.unwrap();
    let shutdown = GracefulShutdown::new();
    let registry = registry_over(&infra, &shutdown).await;

    let id = CameraId::new();
    infra
        .insert_camera_row(&testkit::camera_row(id, "doomed"))
        .await
        .unwrap();
    registry.start(&fast_camera(id, "doomed"), 1).await.unwrap();
    wait_for_segments(&infra, id, 2).await;

    assert!(registry.stop(id).await, "a running chain was removed");
    assert!(!registry.is_running(id).await);
    assert!(
        registry.deps.hls_registry.get(id).is_none(),
        "assembler must deregister"
    );

    // `stop` awaited the chain, so segment production has genuinely
    // halted: the count is stable across a settle window.
    let after_stop = segment_count(&infra, id).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        segment_count(&infra, id).await,
        after_stop,
        "a removed camera must write no further segments"
    );
    assert!(
        !shutdown.is_shutting_down(),
        "deliberate removal must not trip process shutdown"
    );
}

/// S70: rebuilding one camera leaves its neighbor recording throughout,
/// and the rebuilt camera picks its new settings up (a fresh recording —
/// the rebuild is a recording boundary).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconfigured_camera_keeps_neighbors_running() {
    let infra = TestInfra::new().await.unwrap();
    let shutdown = GracefulShutdown::new();
    let registry = registry_over(&infra, &shutdown).await;

    let (a, b) = (CameraId::new(), CameraId::new());
    for (id, name) in [(a, "cam-a"), (b, "cam-b")] {
        infra
            .insert_camera_row(&testkit::camera_row(id, name))
            .await
            .unwrap();
    }
    registry.start(&fast_camera(a, "cam-a"), 1).await.unwrap();
    registry.start(&fast_camera(b, "cam-b"), 1).await.unwrap();
    wait_for_segments(&infra, a, 2).await;
    let b_before = wait_for_segments(&infra, b, 2).await;

    // Reconfigure A (new name → new chain); B must keep recording.
    let mut new_cfg = fast_camera(a, "cam-a-renamed");
    new_cfg.segment_duration_seconds = 0.5;
    registry.rebuild(&new_cfg, 2).await.unwrap();

    // A records again after the rebuild, into a *fresh* recording row —
    // the rebuild is a recording boundary, not silent continuation. The
    // new chain connects asynchronously, so poll.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let recordings_a = infra
            .repos
            .recordings
            .list_for_camera(a, 50, 0)
            .await
            .unwrap();
        if recordings_a.len() >= 2 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no new recording opened after the rebuild; got {}",
            recordings_a.len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let a_after_rebuild = segment_count(&infra, a).await;
    wait_for_segments(&infra, a, a_after_rebuild + 1).await;
    // …and B never stopped.
    wait_for_segments(&infra, b, b_before + 1).await;
    assert!(!shutdown.is_shutting_down());

    registry.stop(a).await;
    registry.stop(b).await;
}

/// A chain construction failure (unsupported scheme) is an error that
/// leaves the registry untouched — nothing registered, nothing spawned,
/// process untouched (server/wiring.md pinned property).
#[tokio::test]
async fn failed_start_leaves_registry_untouched() {
    let infra = TestInfra::new().await.unwrap();
    let shutdown = GracefulShutdown::new();
    let registry = registry_over(&infra, &shutdown).await;

    let id = CameraId::new();
    let mut cfg = fast_camera(id, "bad");
    cfg.url = Url::parse("http://cam.example/mjpeg").unwrap();

    let err = registry.start(&cfg, 1).await.expect_err("must refuse");
    assert!(matches!(err, WiringError::UnsupportedCameraScheme(_)));
    assert!(!registry.is_running(id).await);
    assert!(registry.deps.hls_registry.get(id).is_none());
    assert!(!shutdown.is_shutting_down());
}

/// Double-start of the same camera is refused: the chain is cancelled,
/// never detached — there can never be two chains for one `camera_id`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_start_for_the_same_camera_is_refused() {
    let infra = TestInfra::new().await.unwrap();
    let shutdown = GracefulShutdown::new();
    let registry = registry_over(&infra, &shutdown).await;

    let id = CameraId::new();
    infra
        .insert_camera_row(&testkit::camera_row(id, "dup"))
        .await
        .unwrap();
    registry.start(&fast_camera(id, "dup"), 1).await.unwrap();
    let err = registry
        .start(&fast_camera(id, "dup"), 1)
        .await
        .expect_err("second start must fail");
    assert!(matches!(err, WiringError::CameraAlreadyRunning(_)));
    registry.stop(id).await;
}

/// Detects nothing: these chains never decode a real picture.
struct NoDetector;

impl falcon_vision::BatchDetector for NoDetector {
    fn detect_batch(
        &self,
        crops: &[image::RgbImage],
    ) -> Result<Vec<Vec<falcon_vision::Detection>>, falcon_vision::CvError> {
        Ok(vec![Vec::new(); crops.len()])
    }
    fn input_size(&self) -> u32 {
        320
    }
    fn name(&self) -> &'static str {
        "none"
    }
}

/// Start `cfg` under a registry running an analysis rig, and wait for
/// its analyzer to report on `cv:camera:{id}`. Synthetic access units
/// are not H.264 pictures, so an analyzer that receives them degrades
/// its decode health: the report proves the chain fed it.
async fn analyzer_reports(cfg: &CameraConfig, within: Duration) -> bool {
    let infra = TestInfra::new().await.unwrap();
    let shutdown = GracefulShutdown::new();
    let rig = Arc::new(crate::wiring::test_rig(Arc::new(NoDetector), &infra));
    let registry = registry_with(&infra, &shutdown, Some(rig));
    infra
        .insert_camera_row(&testkit::camera_row(cfg.id, &cfg.name))
        .await
        .unwrap();
    let component = format!("cv:camera:{}", cfg.id);
    let mut events = infra.bus.subscribe();
    registry.start(cfg, 1).await.unwrap();
    let reported = tokio::time::timeout(within, async {
        while let Some(evt) = events.next().await {
            if let falcon_core::EventPayload::SystemHealth(h) = &evt.payload
                && h.component == component
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    registry.stop(cfg.id).await;
    assert!(!shutdown.is_shutting_down());
    reported
}

/// A camera without a substream is analysed on its main stream's
/// keyframes: the chain creates a keyframe broadcaster for it even
/// though no motion-gate pump runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_without_a_substream_is_analysed_on_its_keyframes() {
    let cfg = fast_camera(CameraId::new(), "keyframes-only");
    assert!(!cfg.recording.uses_motion());
    assert!(
        analyzer_reports(&cfg, Duration::from_secs(10)).await,
        "the analyzer was never fed"
    );
}

/// A camera with a substream is analysed on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_with_a_substream_is_analysed_on_it() {
    let mut cfg = fast_camera(CameraId::new(), "substream");
    // One main-stream keyframe at most in the window: fewer than the
    // decode-failure threshold, so only the substream can trip it.
    cfg.url = Url::parse("synthetic://test/stream?fps=200&keyframe_every=100000").unwrap();
    cfg.substream_url = Some(Url::parse("synthetic://test/sub?fps=200").unwrap());
    assert!(
        analyzer_reports(&cfg, Duration::from_secs(10)).await,
        "the analyzer was never fed"
    );
}

/// A camera that opted out of detection runs no analyzer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_without_detection_is_not_analysed() {
    let mut cfg = fast_camera(CameraId::new(), "unanalysed");
    cfg.detection_enabled = false;
    assert!(!analyzer_reports(&cfg, Duration::from_secs(2)).await);
}
