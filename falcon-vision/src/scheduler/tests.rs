use std::sync::Arc;

use falcon_core::{
    BroadcastEventBus, CameraId, EventBus, EventPayload, RecordingCursors, RecordingId, SegmentId,
    WallClock,
};
use falcon_core::{FaceEnrollment, FaceIdentity};
use falcon_db::{DetectionRepo, FaceRepo, Pool, Repositories, SqlxFaceRepo};
use futures::stream;
use jiff::Timestamp;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::decoder::ConstantDecoder;
use crate::detector::{BoundingBox, Detection, StubObjectDetector};
use crate::face::{FaceDetection, StubFaceDetector, StubFaceEmbedder};
use crate::matcher::CosineFaceMatcher;
use falcon_core::{DetectionEvent, DetectionEventRow};

/// The real database adapter for both vision ports.
fn repos(pool: &Pool) -> Arc<Repositories> {
    Arc::new(Repositories::from_pool(pool.clone()))
}

fn detection(label: &str, conf: f32) -> Detection {
    Detection {
        label: label.into(),
        confidence: conf,
        bbox: BoundingBox {
            xmin: 0.0,
            ymin: 0.0,
            xmax: 10.0,
            ymax: 10.0,
        },
    }
}

async fn scheduler_with(
    detector: Arc<dyn ObjectDetector>,
    face_detector: Option<Arc<dyn FaceDetector>>,
    face_embedder: Option<Arc<dyn FaceEmbedder>>,
    face_matcher: Option<Arc<dyn FaceMatcher>>,
    debounce: Duration,
) -> (
    DetectionScheduler,
    Arc<dyn DetectionRepo>,
    Arc<dyn FaceRepo>,
    Arc<dyn EventBus>,
) {
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let bundle = repos(&pool);
    let detections: Arc<dyn DetectionRepo> = bundle.detections.clone();
    let faces: Arc<dyn FaceRepo> = bundle.faces.clone();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::ZERO,
            event_debounce: debounce,
            min_confidence: 0.5,
            face_enabled: face_detector.is_some(),
            max_faces_per_frame: 4,
            decode_failure_threshold: 10,
        },
        Arc::new(ConstantDecoder::default()),
        detector,
        face_detector,
        face_embedder,
        face_matcher,
        bundle.clone(),
        bundle,
        bus.clone(),
        WallClock::shared(),
    );
    (scheduler, detections, faces, bus)
}

#[tokio::test]
async fn detection_events_persisted_and_published() {
    let detector: Arc<dyn ObjectDetector> = Arc::new(StubObjectDetector::new(vec![
        detection("person", 0.9),
        detection("car", 0.8),
    ]));
    let (scheduler, det_repo, _face_repo, bus) =
        scheduler_with(detector, None, None, None, Duration::from_millis(0)).await;
    let mut sub = bus.subscribe();
    let camera_id = CameraId::new();
    let keyframes = stream::iter(vec![SchedulerKeyframe {
        camera_id,
        codec: KeyframeCodec::H264,
        payload: bytes::Bytes::from_static(b"key"),
        pts: Duration::ZERO,
    }]);
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        // Allow some events to fire then cancel.
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_clone.cancel();
    });
    scheduler.run(keyframes, cancel).await.unwrap();
    let rows = det_repo
        .list(&falcon_db::DetectionFilter::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);

    let mut received = Vec::new();
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if let EventPayload::DetectionEvent(d) = evt.payload {
            received.push(d.label);
        }
    }
    assert!(received.contains(&"person".to_string()));
    assert!(received.contains(&"car".to_string()));
}

/// Drive one keyframe through a scheduler wired to `cursors` and return
/// the persisted rows plus the published detection events.
async fn run_one_keyframe(
    cursors: Option<RecordingCursors>,
    camera_id: CameraId,
) -> (Vec<DetectionEventRow>, Vec<DetectionEvent>) {
    let detector: Arc<dyn ObjectDetector> =
        Arc::new(StubObjectDetector::new(vec![detection("person", 0.9)]));
    let (mut scheduler, det_repo, _faces, bus) =
        scheduler_with(detector, None, None, None, Duration::from_millis(0)).await;
    if let Some(cursors) = cursors {
        scheduler = scheduler.with_recording_cursors(cursors);
    }
    let mut sub = bus.subscribe();
    let keyframes = stream::iter(vec![SchedulerKeyframe {
        camera_id,
        codec: KeyframeCodec::H264,
        payload: bytes::Bytes::from_static(b"key"),
        pts: Duration::ZERO,
    }]);
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_clone.cancel();
    });
    scheduler.run(keyframes, cancel).await.unwrap();

    let rows = det_repo
        .list(&falcon_db::DetectionFilter::default(), 10, 0)
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if let EventPayload::DetectionEvent(d) = evt.payload {
            events.push(d);
        }
    }
    (rows, events)
}

/// The gap this whole seam exists to close: before it, every detection
/// was written with `recording_id: None, segment_id: None`, so an
/// operator could never resolve an event to the video it came from.
#[tokio::test]
async fn detections_are_stamped_with_the_footage_being_recorded() {
    let camera_id = CameraId::new();
    let recording_id = RecordingId::new();
    let segment_id = SegmentId::new();
    let cursors = RecordingCursors::new();
    cursors.open(camera_id, recording_id, segment_id);

    let (rows, events) = run_one_keyframe(Some(cursors), camera_id).await;

    let row = rows.first().expect("one detection row");
    assert_eq!(row.recording_id, Some(recording_id));
    assert_eq!(row.segment_id, Some(segment_id));

    let event = events.first().expect("one published detection");
    assert_eq!(event.recording_id, Some(recording_id));
    assert_eq!(event.segment_id, Some(segment_id));
}

/// A camera that is not recording still produces events; they are just
/// honestly unlinked. Linkage is an enrichment, never a precondition.
#[tokio::test]
async fn detections_from_a_camera_that_is_not_recording_are_unlinked() {
    let camera_id = CameraId::new();
    // Cursors exist, but hold a position for a DIFFERENT camera.
    let cursors = RecordingCursors::new();
    cursors.open(CameraId::new(), RecordingId::new(), SegmentId::new());

    let (rows, events) = run_one_keyframe(Some(cursors), camera_id).await;

    let row = rows.first().expect("one detection row");
    assert_eq!(row.recording_id, None);
    assert_eq!(row.segment_id, None);
    assert_eq!(events.first().expect("published").recording_id, None);
}

/// No cursors wired at all -- the pre-existing behaviour, which must
/// keep working so every caller that does not opt in stays correct.
#[tokio::test]
async fn detections_without_cursors_behave_exactly_as_before() {
    let (rows, events) = run_one_keyframe(None, CameraId::new()).await;
    let row = rows.first().expect("one detection row");
    assert_eq!(row.recording_id, None);
    assert_eq!(row.segment_id, None);
    assert_eq!(events.first().expect("published").segment_id, None);
}

/// The row and the published envelope carry the same event id, so they
/// must not disagree about which footage that id refers to -- a
/// subscriber and a later query would resolve the same event to
/// different video.
#[tokio::test]
async fn the_row_and_the_event_never_disagree_about_the_footage() {
    let camera_id = CameraId::new();
    let cursors = RecordingCursors::new();
    cursors.open(camera_id, RecordingId::new(), SegmentId::new());

    let (rows, events) = run_one_keyframe(Some(cursors), camera_id).await;
    let row = rows.first().expect("row");
    let event = events.first().expect("event");
    assert_eq!(row.recording_id, event.recording_id);
    assert_eq!(row.segment_id, event.segment_id);
}

#[tokio::test]
async fn debounce_suppresses_repeated_labels() {
    let detector: Arc<dyn ObjectDetector> =
        Arc::new(StubObjectDetector::new(vec![detection("person", 0.9)]));
    let (scheduler, det_repo, _faces, _bus) =
        scheduler_with(detector, None, None, None, Duration::from_secs(60)).await;
    let camera_id = CameraId::new();
    let keyframes = stream::iter(vec![
        SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"a"),
            pts: Duration::ZERO,
        },
        SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"b"),
            pts: Duration::ZERO,
        },
        SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"c"),
            pts: Duration::ZERO,
        },
    ]);
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_clone.cancel();
    });
    scheduler.run(keyframes, cancel).await.unwrap();
    let rows = det_repo
        .list(&falcon_db::DetectionFilter::default(), 10, 0)
        .await
        .unwrap();
    // Despite 3 keyframes, only one detection persisted due to debounce.
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn face_pipeline_emits_match_event() {
    let detector: Arc<dyn ObjectDetector> = Arc::new(StubObjectDetector::new(vec![]));
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let face_repo: Arc<dyn FaceRepo> = Arc::new(SqlxFaceRepo::new(pool.clone()));
    let identity = FaceIdentity {
        id: falcon_core::FaceIdentityId::new(),
        name: "Alice".into(),
        description: None,
        created_at: Timestamp::now(),
        updated_at: Timestamp::now(),
    };
    face_repo.create_identity(&identity).await.unwrap();
    let enrollment = FaceEnrollment {
        id: falcon_core::FaceEnrollmentId::new(),
        identity_id: identity.id,
        embedding: vec![1.0, 0.0, 0.0, 0.0],
        source_storage_key: None,
        created_at: Timestamp::now(),
    };
    face_repo.add_enrollment(&enrollment).await.unwrap();

    let face_detector: Arc<dyn FaceDetector> = Arc::new(StubFaceDetector {
        faces: vec![FaceDetection {
            bbox: BoundingBox {
                xmin: 0.0,
                ymin: 0.0,
                xmax: 50.0,
                ymax: 50.0,
            },
            confidence: 0.95,
            landmarks: Some([[2.0, 2.0], [8.0, 2.0], [5.0, 5.0], [3.0, 8.0], [7.0, 8.0]]),
        }],
    });
    let face_embedder: Arc<dyn FaceEmbedder> = Arc::new(StubFaceEmbedder::one_hot(4, 0));
    let matcher = CosineFaceMatcher::new(repos(&pool), crate::matcher::MatchRules::default());
    matcher.refresh().await.unwrap();
    let face_matcher: Arc<dyn FaceMatcher> = Arc::new(matcher);

    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::ZERO,
            face_enabled: true,
            event_debounce: Duration::from_millis(0),
            min_confidence: 0.5,
            max_faces_per_frame: 4,
            decode_failure_threshold: 10,
        },
        Arc::new(ConstantDecoder::default()),
        detector,
        Some(face_detector),
        Some(face_embedder),
        Some(face_matcher),
        repos(&pool),
        repos(&pool),
        bus.clone(),
        WallClock::shared(),
    );
    let mut sub = bus.subscribe();
    let camera_id = CameraId::new();
    let keyframes = stream::iter(vec![SchedulerKeyframe {
        camera_id,
        codec: KeyframeCodec::H264,
        payload: bytes::Bytes::from_static(b"k"),
        pts: Duration::ZERO,
    }]);
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_clone.cancel();
    });
    scheduler.run(keyframes, cancel).await.unwrap();

    let mut got_match = false;
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if let EventPayload::FaceMatchEvent(m) = &evt.payload {
            assert_eq!(m.identity_name, "Alice");
            got_match = true;
        }
    }
    assert!(got_match);
    let matches = face_repo
        .list_matches_for_identity(identity.id, 10, 0)
        .await
        .unwrap();
    assert_eq!(matches.len(), 1);
}

/// Decoder failing the first `fail_first` calls, succeeding afterwards.
struct FlakyDecoder {
    fail_first: usize,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl KeyframeDecoder for FlakyDecoder {
    async fn decode(&self, _payload: &[u8]) -> Result<DynamicImage, CvError> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n < self.fail_first {
            Err(CvError::NalDecode("synthetic decode failure".into()))
        } else {
            Ok(DynamicImage::new_rgb8(4, 4))
        }
    }
    fn supports(&self, _codec: KeyframeCodec) -> bool {
        true
    }
    fn name(&self) -> &'static str {
        "flaky"
    }
}

/// S48: crossing `decode_failure_threshold` consecutive decode failures
/// publishes exactly one `cv:camera:{id}` Degraded event, and the first
/// successful decode afterwards publishes exactly one Up.
#[tokio::test]
async fn consecutive_decode_failures_degrade_then_recover() {
    use falcon_core::{HealthStatus, SystemHealthEvent};

    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let mut sub = bus.subscribe();
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::ZERO,
            event_debounce: Duration::ZERO,
            min_confidence: 0.5,
            face_enabled: false,
            max_faces_per_frame: 4,
            decode_failure_threshold: 3,
        },
        Arc::new(FlakyDecoder {
            fail_first: 5,
            calls: std::sync::atomic::AtomicUsize::new(0),
        }),
        Arc::new(StubObjectDetector::new(vec![])),
        None,
        None,
        None,
        repos(&pool),
        repos(&pool),
        bus.clone(),
        WallClock::shared(),
    );

    let camera_id = CameraId::new();
    // 5 failures (threshold 3 → one Degraded at #3, none at #4/#5), then
    // 2 successes (one Up at the first).
    let keyframes = stream::iter((0..7).map(move |_| SchedulerKeyframe {
        camera_id,
        codec: KeyframeCodec::H264,
        payload: bytes::Bytes::from_static(b"k"),
        pts: Duration::ZERO,
    }));
    scheduler
        .run(keyframes, CancellationToken::new())
        .await
        .unwrap();

    let mut statuses = Vec::new();
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if let EventPayload::SystemHealth(SystemHealthEvent {
            component, status, ..
        }) = evt.payload
        {
            assert_eq!(component, format!("cv:camera:{camera_id}"));
            statuses.push(status);
        }
    }
    assert_eq!(statuses, vec![HealthStatus::Degraded, HealthStatus::Up]);
}

/// Scripted decoder: pops one result per decode call; `supports` only
/// H.264 (the CPU backend's capability).
struct ScriptedDecoder {
    // true = decode succeeds, false = decode fails.
    script: parking_lot::Mutex<std::collections::VecDeque<bool>>,
}

impl ScriptedDecoder {
    fn new(script: impl IntoIterator<Item = bool>) -> Self {
        Self {
            script: parking_lot::Mutex::new(script.into_iter().collect()),
        }
    }
}

#[async_trait::async_trait]
impl KeyframeDecoder for ScriptedDecoder {
    async fn decode(&self, _payload: &[u8]) -> Result<DynamicImage, CvError> {
        if self.script.lock().pop_front().unwrap_or(true) {
            Ok(DynamicImage::new_rgb8(4, 4))
        } else {
            Err(CvError::NalDecode("scripted decode failure"))
        }
    }
    fn supports(&self, codec: KeyframeCodec) -> bool {
        matches!(codec, KeyframeCodec::H264)
    }
    fn name(&self) -> &'static str {
        "scripted"
    }
}

/// The multi-instance `HealthSignal` defect (post-integration review):
/// the decode-failure path and the codec gate used to hold SEPARATE
/// `cv:camera:{id}` signal instances. The interleaving
/// `decode failures → unsupported codec → supported codec → decode
/// failures again` then published a double Degraded, a premature Up
/// (while decode was still failing), and finally swallowed the renewed
/// degradation forever. With one shared signal and per-path causes the
/// component publishes exactly Degraded, Up, Degraded.
#[tokio::test]
async fn decode_and_codec_paths_share_one_camera_signal() {
    use falcon_core::{HealthStatus, SystemHealthEvent};

    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let mut sub = bus.subscribe();
    // Script: 3 H.264 decode failures (threshold 3 → Degraded), then —
    // after 2 H.265 keyframes that never reach the decoder — 1 success
    // (recovers the decode cause → Up, the codec cause being already
    // clear), then 3 failures again (→ Degraded re-published).
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::ZERO,
            event_debounce: Duration::ZERO,
            min_confidence: 0.5,
            face_enabled: false,
            max_faces_per_frame: 4,
            decode_failure_threshold: 3,
        },
        Arc::new(ScriptedDecoder::new([
            false, false, false, true, false, false, false,
        ])),
        Arc::new(StubObjectDetector::new(vec![])),
        None,
        None,
        None,
        repos(&pool),
        repos(&pool),
        bus.clone(),
        WallClock::shared(),
    );

    let camera_id = CameraId::new();
    let kf = move |codec| SchedulerKeyframe {
        camera_id,
        codec,
        payload: bytes::Bytes::from_static(b"k"),
        pts: Duration::ZERO,
    };
    let keyframes = stream::iter(
        std::iter::repeat_n(KeyframeCodec::H264, 3) // decode failures → Degraded
            .chain(std::iter::repeat_n(KeyframeCodec::H265, 2)) // excluded, no double event
            .chain(std::iter::repeat_n(KeyframeCodec::H264, 1)) // decode ok → Up
            .chain(std::iter::repeat_n(KeyframeCodec::H264, 3)) // failures → Degraded again
            .map(kf)
            .collect::<Vec<_>>(),
    );
    scheduler
        .run(keyframes, CancellationToken::new())
        .await
        .unwrap();

    let mut statuses = Vec::new();
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if let EventPayload::SystemHealth(SystemHealthEvent {
            component, status, ..
        }) = evt.payload
        {
            assert_eq!(component, format!("cv:camera:{camera_id}"));
            statuses.push(status);
        }
    }
    assert_eq!(
        statuses,
        vec![
            HealthStatus::Degraded,
            HealthStatus::Up,
            HealthStatus::Degraded,
        ],
        "one shared signal: no double Degraded at the codec exclusion, no \
         premature Up while decode still fails, and the renewed decode \
         degradation must re-publish"
    );
}

/// `forget_camera` clears every per-camera map entry and recovers the
/// degradation this scheduler holds, so runtime camera removal leaves no
/// stale throttle/debounce/health state behind (cv/pipeline.md).
#[tokio::test]
async fn forget_camera_clears_state_and_recovers_health() {
    use falcon_core::{HealthStatus, SystemHealthEvent};

    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let mut sub = bus.subscribe();
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::from_millis(500),
            event_debounce: Duration::from_secs(60),
            min_confidence: 0.5,
            face_enabled: false,
            max_faces_per_frame: 4,
            decode_failure_threshold: 2,
        },
        Arc::new(ScriptedDecoder::new([false, false, true])),
        Arc::new(StubObjectDetector::new(vec![])),
        None,
        None,
        None,
        repos(&pool),
        repos(&pool),
        bus.clone(),
        WallClock::shared(),
    );
    let camera_id = CameraId::new();
    // Two decode failures degrade (threshold 2) and one success recovers
    // (populating the sampling-throttle map); the trailing H.265
    // keyframe re-degrades via the codec gate — the standing state
    // `forget_camera` must clear and recover.
    let keyframes = stream::iter(
        [
            KeyframeCodec::H264,
            KeyframeCodec::H264,
            KeyframeCodec::H264,
            KeyframeCodec::H265,
        ]
        .into_iter()
        .map(move |codec| SchedulerKeyframe {
            camera_id,
            codec,
            payload: bytes::Bytes::from_static(b"k"),
            pts: Duration::ZERO,
        })
        .collect::<Vec<_>>(),
    );
    scheduler
        .run(keyframes, CancellationToken::new())
        .await
        .unwrap();
    assert!(!scheduler.decode_health.lock().is_empty());
    assert!(!scheduler.codec_exclusions.lock().is_empty());
    assert!(!scheduler.last_processed.lock().is_empty());

    scheduler.forget_camera(camera_id);
    assert!(scheduler.decode_health.lock().is_empty());
    assert!(scheduler.codec_exclusions.lock().is_empty());
    assert!(scheduler.last_processed.lock().is_empty());
    assert!(scheduler.last_emit.lock().is_empty());

    let mut statuses = Vec::new();
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if let EventPayload::SystemHealth(SystemHealthEvent { status, .. }) = evt.payload {
            statuses.push(status);
        }
    }
    assert_eq!(
        statuses,
        vec![
            HealthStatus::Degraded,
            HealthStatus::Up,
            HealthStatus::Degraded,
            HealthStatus::Up,
        ],
        "removal recovers the standing codec degradation exactly once"
    );
}

/// Deterministic hand-rolled clock: each `now()` call advances virtual
/// time by a fixed step. `falcon-core` gains a shared `TestClock` in S25;
/// until then this local stand-in drives the throttle without real sleeps.
struct StepClock {
    start: Timestamp,
    step_ms: i64,
    calls: std::sync::atomic::AtomicI64,
}

impl StepClock {
    fn new(step_ms: i64) -> Self {
        Self {
            start: Timestamp::UNIX_EPOCH,
            step_ms,
            calls: std::sync::atomic::AtomicI64::new(0),
        }
    }
}

#[async_trait::async_trait]
impl Clock for StepClock {
    fn now(&self) -> Timestamp {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.start + jiff::SignedDuration::from_millis(self.step_ms * n)
    }
    async fn sleep(&self, _dur: Duration) {}
}

/// Object detector that counts how many times inference ran and returns no
/// detections (so the scheduler never re-consults the clock for
/// `occurred_at`, keeping exactly one `now()` call per keyframe).
#[derive(Default)]
struct CountingDetector {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl ObjectDetector for CountingDetector {
    async fn detect(&self, _image: DynamicImage) -> Result<Vec<Detection>, CvError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Vec::new())
    }
    fn labels(&self) -> &[&'static str] {
        &[]
    }
    fn name(&self) -> &'static str {
        "counting"
    }
}

/// cv/pipeline.md step 6: the `last_emit` debounce entry records the last
/// EMISSION. A failed insert with no deferred queue emits nothing, so it
/// must not arm the debounce — otherwise one DB hiccup suppresses the
/// next detection for the whole window despite nothing being persisted
/// or published.
#[tokio::test]
async fn failed_insert_without_deferred_queue_does_not_arm_debounce() {
    let detector: Arc<dyn ObjectDetector> =
        Arc::new(StubObjectDetector::new(vec![detection("person", 0.9)]));
    let mut det_repo = falcon_core::MockDetectionSink::new();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_clone = calls.clone();
    // First insert fails (synthetic outage); the second succeeds.
    det_repo.expect_insert_detection().returning(move |_| {
        let n = calls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            Err(falcon_core::PortError::from_boxed(
                "synthetic outage".into(),
            ))
        } else {
            Ok(())
        }
    });
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::ZERO,
            event_debounce: Duration::from_secs(60),
            min_confidence: 0.5,
            face_enabled: false,
            max_faces_per_frame: 4,
            decode_failure_threshold: 10,
        },
        Arc::new(ConstantDecoder::default()),
        detector,
        None,
        None,
        None,
        Arc::new(det_repo),
        repos(&pool),
        bus,
        WallClock::shared(),
    );
    let camera_id = CameraId::new();
    let keyframes = stream::iter((0..2).map(move |_| SchedulerKeyframe {
        camera_id,
        codec: KeyframeCodec::H264,
        payload: bytes::Bytes::from_static(b"k"),
        pts: Duration::ZERO,
    }));
    scheduler
        .run(keyframes, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the second detection must be re-attempted: a failed, unqueued \
         insert emitted nothing and must not arm the debounce"
    );
}

/// cv/pipeline.md: only `sample_interval = 0` disables the throttle. A
/// sub-millisecond interval must still throttle — `as_millis()`
/// truncation used to zero it out and process every keyframe.
#[tokio::test]
async fn sub_millisecond_sample_interval_still_throttles() {
    /// Deterministic clock advancing 100µs per `now()` call.
    struct MicroStepClock {
        start: Timestamp,
        calls: std::sync::atomic::AtomicI64,
    }
    #[async_trait::async_trait]
    impl Clock for MicroStepClock {
        fn now(&self) -> Timestamp {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.start + jiff::SignedDuration::from_micros(100 * n)
        }
        async fn sleep(&self, _dur: Duration) {}
    }

    let detector = Arc::new(CountingDetector::default());
    let calls = detector.calls.clone();
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::from_micros(500),
            event_debounce: Duration::ZERO,
            min_confidence: 0.5,
            face_enabled: false,
            max_faces_per_frame: 4,
            decode_failure_threshold: 10,
        },
        Arc::new(ConstantDecoder::default()),
        detector,
        None,
        None,
        None,
        repos(&pool),
        repos(&pool),
        bus,
        Arc::new(MicroStepClock {
            start: Timestamp::UNIX_EPOCH,
            calls: std::sync::atomic::AtomicI64::new(0),
        }),
    );
    let camera_id = CameraId::new();
    // 10 keyframes land at t = 0, 100, …, 900µs; at a 500µs interval only
    // those ≥500µs after the last processed one may run inference.
    let keyframes = stream::iter((0..10).map(move |_| SchedulerKeyframe {
        camera_id,
        codec: KeyframeCodec::H264,
        payload: bytes::Bytes::from_static(b"k"),
        pts: Duration::ZERO,
    }));
    scheduler
        .run(keyframes, CancellationToken::new())
        .await
        .unwrap();
    let inferences = calls.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        (1..=3).contains(&inferences),
        "a 500µs interval must throttle 10 keyframes spanning ~1ms to \
         1..=3 inferences, got {inferences}"
    );
}

/// S18 verification (SLICES.md): 10 keyframes spanning ~1s at a 500ms
/// `sample_interval` yield at most 3 inferences. Uses `StepClock` so the
/// per-camera pre-inference throttle is exercised deterministically without
/// real time. With the empty-detection detector the scheduler calls
/// `clock.now()` exactly once per keyframe (the throttle), so the 10
/// keyframes land at t = 0,100,…,900ms and only those ≥500ms apart from
/// the last processed one run inference.
#[tokio::test]
async fn sampling_throttle_bounds_inferences_per_camera() {
    let detector = Arc::new(CountingDetector::default());
    let calls = detector.calls.clone();
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::from_millis(500),
            event_debounce: Duration::ZERO,
            min_confidence: 0.5,
            face_enabled: false,
            max_faces_per_frame: 4,
            decode_failure_threshold: 10,
        },
        Arc::new(ConstantDecoder::default()),
        detector,
        None,
        None,
        None,
        repos(&pool),
        repos(&pool),
        bus,
        Arc::new(StepClock::new(100)),
    );

    let camera_id = CameraId::new();
    let keyframes = stream::iter((0..10).map(move |_| SchedulerKeyframe {
        camera_id,
        codec: KeyframeCodec::H264,
        payload: bytes::Bytes::from_static(b"k"),
        pts: Duration::ZERO,
    }));
    // Stream ends after 10 items, so run returns without cancellation.
    scheduler
        .run(keyframes, CancellationToken::new())
        .await
        .unwrap();

    let inferences = calls.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        (1..=3).contains(&inferences),
        "expected 1..=3 inferences for 10 keyframes at 500ms interval, got {inferences}"
    );
}

/// Records every (camera, pts) handed to the motion sink.
#[derive(Default)]
struct RecordingSink {
    seen: parking_lot::Mutex<Vec<(CameraId, Duration)>>,
}

impl DecodedKeyframeSink for RecordingSink {
    fn keyframe_decoded(&self, camera_id: CameraId, pts: Duration, _image: &DynamicImage) {
        self.seen.lock().push((camera_id, pts));
    }
}

/// S64 short-GOP fixture ([stream/keyframes] "Two consumers"): keyframes
/// every 100ms against a 500ms `detection.interval`. The motion sink must
/// see EVERY keyframe (decode-then-throttle) while inference stays
/// throttled to 1..=3 runs — the exact ordering that would silently miss
/// motion if the throttle sat in front of the decode.
#[tokio::test]
async fn short_gop_gate_sees_every_keyframe_while_inference_is_throttled() {
    let detector = Arc::new(CountingDetector::default());
    let calls = detector.calls.clone();
    let sink = Arc::new(RecordingSink::default());
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::from_millis(500),
            event_debounce: Duration::ZERO,
            min_confidence: 0.5,
            face_enabled: false,
            max_faces_per_frame: 4,
            decode_failure_threshold: 10,
        },
        Arc::new(ConstantDecoder::default()),
        detector,
        None,
        None,
        None,
        repos(&pool),
        repos(&pool),
        bus,
        Arc::new(StepClock::new(100)),
    )
    .with_motion_sink(sink.clone());

    let camera_id = CameraId::new();
    // A 100ms GOP: media timestamps 0, 100, ..., 900ms.
    let keyframes = stream::iter((0..10u64).map(move |i| SchedulerKeyframe {
        camera_id,
        codec: KeyframeCodec::H264,
        payload: bytes::Bytes::from_static(b"k"),
        pts: Duration::from_millis(i * 100),
    }));
    scheduler
        .run(keyframes, CancellationToken::new())
        .await
        .unwrap();

    let seen = sink.seen.lock();
    assert_eq!(
        seen.len(),
        10,
        "the motion sink must see every keyframe, got {}",
        seen.len()
    );
    let expected: Vec<(CameraId, Duration)> = (0..10u64)
        .map(|i| (camera_id, Duration::from_millis(i * 100)))
        .collect();
    assert_eq!(
        *seen, expected,
        "sink must see keyframes in order with their PTS"
    );
    let inferences = calls.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        (1..=3).contains(&inferences),
        "inference must stay throttled to 1..=3 of the 10 keyframes, got {inferences}"
    );
}

/// H.264-only decoder double for the codec gate (mirrors the production
/// CPU backend's capability): counts decode calls and always succeeds,
/// so any decode attempt on an unsupported-codec keyframe is visible as
/// a nonzero count.
struct H264OnlyDecoder {
    decodes: std::sync::atomic::AtomicUsize,
}

impl H264OnlyDecoder {
    fn new() -> Self {
        Self {
            decodes: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl KeyframeDecoder for H264OnlyDecoder {
    async fn decode(&self, _payload: &[u8]) -> Result<DynamicImage, CvError> {
        self.decodes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(DynamicImage::new_rgb8(4, 4))
    }
    fn supports(&self, codec: KeyframeCodec) -> bool {
        matches!(codec, KeyframeCodec::H264)
    }
    fn name(&self) -> &'static str {
        "h264only"
    }
}

/// S63 codec gate (cv/pipeline.md D7): a burst of H.265 keyframes
/// against the CPU backend excludes the camera exactly once — one
/// `cv:camera:{id}` Degraded event, zero decode attempts, zero
/// decode-failure accounting — and H.264 keyframes from the same
/// camera afterwards recover the component and run analysis normally.
/// No per-keyframe failure storm: `decode_failure_threshold` is set
/// BELOW the number of H.265 keyframes, so if the gate misrouted them
/// into the decode-failure path this test would see extra events.
#[tokio::test]
async fn hevc_on_cpu_backend_is_excluded_once_then_h264_recovers() {
    use falcon_core::{HealthStatus, SystemHealthEvent};

    let decoder = Arc::new(H264OnlyDecoder::new());
    let detector = Arc::new(CountingDetector::default());
    let inference_calls = detector.calls.clone();
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let mut sub = bus.subscribe();
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::ZERO,
            event_debounce: Duration::ZERO,
            min_confidence: 0.5,
            face_enabled: false,
            max_faces_per_frame: 4,
            // Below the H.265 keyframe count: misrouting the gate into
            // the decode-failure path would degrade via that path too.
            decode_failure_threshold: 3,
        },
        decoder.clone(),
        detector,
        None,
        None,
        None,
        repos(&pool),
        repos(&pool),
        bus.clone(),
        WallClock::shared(),
    );

    let camera_id = CameraId::new();
    // 5 H.265 keyframes (excluded at the first), then 2 H.264 (analysis
    // resumes at the first — the camera was "reconfigured").
    let keyframes = stream::iter(
        (0..5)
            .map(|_| KeyframeCodec::H265)
            .chain((0..2).map(|_| KeyframeCodec::H264))
            .map(move |codec| SchedulerKeyframe {
                camera_id,
                codec,
                payload: bytes::Bytes::from_static(b"k"),
                pts: Duration::ZERO,
            })
            .collect::<Vec<_>>(),
    );
    scheduler
        .run(keyframes, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(
        decoder.decodes.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "H.265 keyframes must never reach the decoder; only the 2 H.264 ones decode"
    );
    assert_eq!(
        inference_calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "analysis must resume for the H.264 keyframes"
    );

    let mut statuses = Vec::new();
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if let EventPayload::SystemHealth(SystemHealthEvent {
            component, status, ..
        }) = evt.payload
        {
            assert_eq!(component, format!("cv:camera:{camera_id}"));
            statuses.push(status);
        }
    }
    assert_eq!(
        statuses,
        vec![HealthStatus::Degraded, HealthStatus::Up],
        "exactly one exclusion Degraded (5 H.265 keyframes, no storm) and one \
         recovery Up when the camera delivered H.264"
    );
}

/// S63: an H.264 camera on the CPU backend is byte-for-byte unaffected
/// by the codec gate — no exclusion event, every keyframe decoded.
#[tokio::test]
async fn h264_on_cpu_backend_is_unaffected_by_the_codec_gate() {
    let decoder = Arc::new(H264OnlyDecoder::new());
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let mut sub = bus.subscribe();
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::ZERO,
            event_debounce: Duration::ZERO,
            min_confidence: 0.5,
            face_enabled: false,
            max_faces_per_frame: 4,
            decode_failure_threshold: 3,
        },
        decoder.clone(),
        Arc::new(StubObjectDetector::new(vec![])),
        None,
        None,
        None,
        repos(&pool),
        repos(&pool),
        bus.clone(),
        WallClock::shared(),
    );
    let camera_id = CameraId::new();
    let keyframes = stream::iter((0..4).map(move |_| SchedulerKeyframe {
        camera_id,
        codec: KeyframeCodec::H264,
        payload: bytes::Bytes::from_static(b"k"),
        pts: Duration::ZERO,
    }));
    scheduler
        .run(keyframes, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        decoder.decodes.load(std::sync::atomic::Ordering::SeqCst),
        4,
        "every H.264 keyframe decodes"
    );
    let evt = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await;
    assert!(
        evt.is_err(),
        "no health event may be published for a fully supported camera"
    );
}

/// S63: every codec-gate skip is counted
/// (`falcon_cv_unsupported_codec_keyframes_total{camera, codec}`,
/// core/observability.md), while the `cv:camera:{id}` degradation fires
/// exactly once — ongoing exclusion is visible from metrics alone, but
/// never a per-keyframe event storm.
#[tokio::test]
async fn unsupported_codec_skips_are_counted_but_degrade_once() {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let mut sub = bus.subscribe();
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::ZERO,
            event_debounce: Duration::ZERO,
            min_confidence: 0.5,
            face_enabled: false,
            max_faces_per_frame: 4,
            decode_failure_threshold: 3,
        },
        Arc::new(H264OnlyDecoder::new()),
        Arc::new(StubObjectDetector::new(vec![])),
        None,
        None,
        None,
        repos(&pool),
        repos(&pool),
        bus.clone(),
        WallClock::shared(),
    );
    let camera_id = CameraId::new();

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, || {
        scheduler.note_unsupported_codec(camera_id, KeyframeCodec::H265);
        scheduler.note_unsupported_codec(camera_id, KeyframeCodec::H265);
        scheduler.note_unsupported_codec(camera_id, KeyframeCodec::H265);
    });

    let counters: Vec<(String, String, u64)> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter_map(|(key, _unit, _desc, value)| {
            let (kind, key) = key.into_parts();
            if kind != metrics_util::MetricKind::Counter
                || key.name() != "falcon_cv_unsupported_codec_keyframes_total"
            {
                return None;
            }
            let label = |name: &str| {
                key.labels()
                    .find(|l| l.key() == name)
                    .map(|l| l.value().to_owned())
            };
            match value {
                DebugValue::Counter(v) => Some((label("camera")?, label("codec")?, v)),
                _ => None,
            }
        })
        .collect();
    assert_eq!(
        counters,
        vec![(camera_id.to_string(), "h265".to_owned(), 3)],
        "every skip counts, labelled by camera and codec"
    );

    let mut health_events = 0;
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if matches!(evt.payload, EventPayload::SystemHealth(_)) {
            health_events += 1;
        }
    }
    assert_eq!(
        health_events, 1,
        "three skips, exactly one Degraded event — never an event per keyframe"
    );
}

/// A keyframe that fails to decode never reaches the motion sink: the
/// gate diffs decoded pixels, and a decode failure is handled by the
/// existing per-camera degradation path instead.
#[tokio::test]
async fn decode_failure_does_not_reach_the_motion_sink() {
    let sink = Arc::new(RecordingSink::default());
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::ZERO,
            event_debounce: Duration::ZERO,
            min_confidence: 0.5,
            face_enabled: false,
            max_faces_per_frame: 4,
            decode_failure_threshold: 0,
        },
        Arc::new(FlakyDecoder {
            fail_first: 1,
            calls: std::sync::atomic::AtomicUsize::new(0),
        }),
        Arc::new(StubObjectDetector::new(vec![])),
        None,
        None,
        None,
        repos(&pool),
        repos(&pool),
        bus,
        WallClock::shared(),
    )
    .with_motion_sink(sink.clone());

    let camera_id = CameraId::new();
    let keyframes = stream::iter((0..2u64).map(move |i| SchedulerKeyframe {
        camera_id,
        codec: KeyframeCodec::H264,
        payload: bytes::Bytes::from_static(b"k"),
        pts: Duration::from_millis(i * 100),
    }));
    scheduler
        .run(keyframes, CancellationToken::new())
        .await
        .unwrap();

    let seen = sink.seen.lock();
    assert_eq!(
        *seen,
        vec![(camera_id, Duration::from_millis(100))],
        "only the successfully decoded keyframe reaches the sink"
    );
}
