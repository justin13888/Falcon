//! End-to-end test: a synthetic camera drives the recorder, segments land
//! in memory storage and the DB, and GraphQL queries see them.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;
use std::time::Duration;

use async_graphql::{Request, Variables};
use falcon_api::{ApiState, GraphQLContext, build_schema};
use falcon_core::CameraId;
use falcon_ingest::{CameraIngest, SyntheticCameraIngest};
use falcon_live::HlsRegistry;
use falcon_media::{AlwaysRecord, ConcatSegmentMuxer, MotionGate, SegmentMuxer};
use falcon_record::{Recorder, RecorderConfig};
use serde_json::json;
use testkit::TestInfra;
use tokio_util::sync::CancellationToken;
use url::Url;

#[tokio::test]
async fn synthetic_camera_records_then_graphql_observes_segments() {
    // -- shared infra (testkit in-memory bundle) ----------------------------
    let infra = TestInfra::new().await.unwrap();
    let repos = infra.repos.clone();
    let storage = infra.storage.clone();
    let bus = infra.bus.clone();

    // -- register a camera --------------------------------------------------
    let camera_id = CameraId::new();
    infra
        .insert_camera_row(&testkit::camera_row(camera_id, "Front door"))
        .await
        .unwrap();

    // -- drive the recorder against synthetic frames ------------------------
    let muxer: Arc<dyn SegmentMuxer> = Arc::new(ConcatSegmentMuxer);
    let motion: Arc<dyn MotionGate> = Arc::new(AlwaysRecord);
    let recorder = Recorder::new(
        RecorderConfig {
            camera_id,
            target_segment_duration: Duration::from_millis(40),
            max_segment_duration: Duration::from_millis(200),
            part_duration: Some(Duration::from_millis(20)),
            key_prefix: format!("cameras/{camera_id}/segments"),
        },
        storage.clone(),
        muxer.clone(),
        motion,
        repos.segments.clone(),
        repos.recordings.clone(),
        bus.clone(),
    );
    let ingest = testkit::synthetic_ingest(camera_id);
    let (params, stream) = ingest.start().await.unwrap();
    let cancel = CancellationToken::new();
    let recording_id = recorder.run(params, stream, cancel).await.unwrap();
    assert!(!recording_id.to_string().is_empty());

    // The recorder should have written multiple segments to memory storage.
    let segments = repos
        .segments
        .list_for_recording(recording_id, 50, 0)
        .await
        .unwrap();
    assert!(!segments.is_empty(), "recorder produced no segments");
    for seg in &segments {
        let key = falcon_storage::StorageKey::new(seg.storage_key.clone()).unwrap();
        let bytes = storage.get(&key).await.unwrap();
        assert!(!bytes.is_empty());
    }

    // -- build a GraphQL schema over the same repos -------------------------
    let gctx = GraphQLContext {
        repositories: repos.clone(),
        event_bus: bus.clone(),
        hls_registry: HlsRegistry::new(),
        public_origin: Url::parse("http://localhost:3000").unwrap(),
        matcher: Arc::new(falcon_vision::CosineFaceMatcher::new(
            Arc::new(repos.clone()),
            0.9,
        )),
        camera_lifecycle: Arc::new(falcon_api::NoopCameraLifecycle),
        ptz: Arc::new(falcon_api::NoPtzBackend),
        discovery: Arc::new(falcon_api::NoDiscovery),
        config_zones: Arc::new(std::collections::HashMap::new()),
    };
    let schema = build_schema()
        .data(gctx)
        .data(falcon_api::User::dev_admin())
        .finish();
    let _state_unused = ApiState {
        schema: schema.clone(),
        verifier: Arc::new(falcon_api::NoAuthVerifier),
        metrics: None,
        enable_playground: false,
        dev_noauth: true,
        readiness: None,
    };

    // Query cameras
    let resp = schema
        .execute(Request::new("{ cameras { id name state } }"))
        .await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    let cameras = data["cameras"].as_array().unwrap();
    assert_eq!(cameras.len(), 1);
    assert_eq!(cameras[0]["name"], "Front door");

    // Query recordings for this camera
    let q = format!(r#"{{ recordings(cameraId: "{camera_id}") {{ id status }} }}"#);
    let resp = schema.execute(Request::new(q)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let recs = resp.data.into_json().unwrap()["recordings"]
        .as_array()
        .cloned()
        .unwrap();
    assert!(!recs.is_empty());

    // Query segments for the recording
    let q = format!(
        r#"{{ segments(recordingId: "{recording_id}") {{ id sequence durationSeconds }} }}"#
    );
    let resp = schema.execute(Request::new(q)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let segs = resp.data.into_json().unwrap()["segments"]
        .as_array()
        .cloned()
        .unwrap();
    assert_eq!(segs.len(), segments.len());

    // Live stream URL is generated correctly
    let q = format!(r#"{{ liveStream(cameraId: "{camera_id}") {{ masterUrl playlistUrl }} }}"#);
    let resp = schema.execute(Request::new(q)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    assert!(
        data["liveStream"]["masterUrl"]
            .as_str()
            .unwrap()
            .contains(&camera_id.to_string())
    );
}

/// S16 freshness contract (cv/face.md, server/wiring.md): the `enrollFace` /
/// `deleteFaceIdentity` mutations trigger `FaceMatcher::refresh()` after they
/// commit, so a just-enrolled face is matchable — and a just-deleted one is
/// un-matchable — with no periodic tick and no process restart. The matcher
/// handle the mutations refresh is the one carried in `GraphQLContext`, so the
/// test asserts against that exact handle and never calls `refresh()` itself.
#[tokio::test]
async fn face_enrollment_via_graphql_is_matchable_without_restart() {
    use falcon_vision::FaceMatcher as _;

    let infra = TestInfra::with_capacity(16).await.unwrap();
    let repos = infra.repos.clone();
    let bus = infra.bus.clone();
    // The same matcher handle lives in the context (so mutations refresh it)
    // and is asserted against directly below.
    let matcher = Arc::new(falcon_vision::CosineFaceMatcher::new(
        Arc::new(repos.clone()),
        0.9,
    ));
    let gctx = GraphQLContext {
        repositories: repos.clone(),
        event_bus: bus,
        hls_registry: HlsRegistry::new(),
        public_origin: Url::parse("http://localhost:3000").unwrap(),
        matcher: matcher.clone(),
        camera_lifecycle: Arc::new(falcon_api::NoopCameraLifecycle),
        ptz: Arc::new(falcon_api::NoPtzBackend),
        discovery: Arc::new(falcon_api::NoDiscovery),
        config_zones: Arc::new(std::collections::HashMap::new()),
    };
    let schema = build_schema()
        .data(gctx)
        .data(falcon_api::User::dev_admin())
        .finish();

    let mut embedding = vec![0.0f32; 512];
    embedding[0] = 1.0;

    // Before enrollment the index is empty, so nothing matches.
    assert!(
        matcher.match_face(&embedding).await.unwrap().is_none(),
        "empty index must not match"
    );

    let mutation = r#"
        mutation Enroll($input: EnrollFaceInput!) {
            enrollFace(input: $input) { id name }
        }
    "#;
    let resp = schema
        .execute(
            Request::new(mutation).variables(Variables::from_json(json!({
                "input": {
                    "name": "Alice",
                    "embedding": embedding,
                }
            }))),
        )
        .await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let identity_id = resp.data.into_json().unwrap()["enrollFace"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!identity_id.is_empty());

    // The mutation refreshed the context matcher itself: no manual refresh,
    // no restart, yet the enrollment is already matchable.
    let m = matcher
        .match_face(&embedding)
        .await
        .unwrap()
        .expect("enrolled face must match after the mutation-triggered refresh");
    assert!((m.similarity - 1.0).abs() < 1e-6);

    // Deleting the identity refreshes the same handle, dropping the (cascade-
    // deleted) enrollment from the live index, so the face stops matching.
    let del = format!(r#"mutation {{ deleteFaceIdentity(id: "{identity_id}") }}"#);
    let resp = schema.execute(Request::new(del)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    assert_eq!(resp.data.into_json().unwrap()["deleteFaceIdentity"], true);
    assert!(
        matcher.match_face(&embedding).await.unwrap().is_none(),
        "deleted identity must not match after the mutation-triggered refresh"
    );
}

/// S21 (stream/keyframes.md, stream/supervision.md, cv/pipeline.md,
/// server/wiring.md, architecture.md): the keyframe tee is connected inside
/// the supervised chain. A synthetic camera driven by a `CameraSupervisor`
/// wrapped with a shared `KeyframeBroadcaster` feeds the same broadcaster the
/// `DetectionScheduler` subscribes to, so keyframes flow ingest ->
/// tee_keyframes -> broadcaster -> scheduler and detection rows land in the DB
/// end-to-end. This is the analysis path that architecture.md V1 flagged as
/// dead.
#[tokio::test]
async fn supervised_camera_feeds_scheduler_and_persists_detections() {
    use falcon_core::WallClock;
    use falcon_db::DetectionFilter;
    use falcon_ingest::KeyframeBroadcaster;
    use falcon_record::{BackoffConfig, CameraSupervisor, SupervisorConfig};
    use falcon_vision::{
        BoundingBox, ConstantDecoder, Detection, DetectionScheduler, ObjectDetector,
        SchedulerConfig, SchedulerKeyframe, StubObjectDetector,
    };
    use futures::StreamExt as _;

    let infra = TestInfra::with_capacity(256).await.unwrap();
    let repos = infra.repos.clone();
    let storage = infra.storage.clone();
    let bus = infra.bus.clone();

    // Register the camera the supervisor updates state on.
    let camera_id = CameraId::new();
    infra
        .insert_camera_row(&testkit::camera_row(camera_id, "Analysis cam"))
        .await
        .unwrap();

    // Recording chain (ingest -> tee -> recorder), owned by the supervisor.
    let recorder = Arc::new(Recorder::new(
        RecorderConfig {
            camera_id,
            target_segment_duration: Duration::from_millis(40),
            max_segment_duration: Duration::from_millis(200),
            part_duration: Some(Duration::from_millis(20)),
            key_prefix: format!("cameras/{camera_id}/segments"),
        },
        storage.clone(),
        Arc::new(ConcatSegmentMuxer),
        Arc::new(AlwaysRecord),
        repos.segments.clone(),
        repos.recordings.clone(),
        bus.clone(),
    ));
    let ingest: Arc<dyn CameraIngest> = Arc::new(
        SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(2))
            .with_keyframe_every(5)
            .with_total_frames(40),
    );

    // The one shared broadcaster: the supervised chain feeds it, the scheduler
    // consumes it (mirrors falcon-server wiring).
    let keyframe_bus = Arc::new(KeyframeBroadcaster::new(128));

    let supervisor = CameraSupervisor::new(
        SupervisorConfig {
            camera_id,
            backoff: BackoffConfig {
                initial: Duration::from_millis(10),
                max: Duration::from_millis(20),
                multiplier: 1.0,
            },
            unhealthy_after_failures: 5,
        },
        ingest,
        recorder,
        repos.cameras.clone(),
        bus.clone(),
        WallClock::shared(),
    )
    .with_keyframe_broadcaster(keyframe_bus.clone());

    // Scheduler: a stub detector that reports a person on every keyframe.
    let detector: Arc<dyn ObjectDetector> = Arc::new(StubObjectDetector::new(vec![Detection {
        label: "person".into(),
        confidence: 0.9,
        bbox: BoundingBox {
            xmin: 0.0,
            ymin: 0.0,
            xmax: 10.0,
            ymax: 10.0,
        },
    }]));
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::ZERO,
            event_debounce: Duration::from_millis(0),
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
        Arc::new(repos.clone()),
        Arc::new(repos.clone()),
        bus.clone(),
        WallClock::shared(),
    );

    let sup_cancel = CancellationToken::new();
    let sched_cancel = CancellationToken::new();

    // Scheduler task: subscribe to the SAME broadcaster the tee feeds, mapping
    // each KeyframeNotice to the mirrored SchedulerKeyframe (as wiring.rs does).
    let sched_cancel_task = sched_cancel.clone();
    let sched_handle = tokio::spawn(async move {
        let mapped = keyframe_bus.subscribe().map(|n| SchedulerKeyframe {
            camera_id: n.camera_id,
            codec: match n.codec {
                falcon_media::VideoCodec::H264 => falcon_vision::KeyframeCodec::H264,
                falcon_media::VideoCodec::H265 => falcon_vision::KeyframeCodec::H265,
            },
            payload: n.payload,
            pts: n.pts,
        });
        tokio::pin!(mapped);
        scheduler.run(&mut mapped, sched_cancel_task).await
    });

    // Supervisor task: drives the synthetic camera through the teed chain.
    let sup_cancel_task = sup_cancel.clone();
    let sup_handle = tokio::spawn(async move { supervisor.run(sup_cancel_task).await });

    // Poll until detection rows produced by the teed keyframes appear.
    let mut rows = Vec::new();
    for _ in 0..50 {
        rows = repos
            .detections
            .list(&DetectionFilter::default(), 10, 0)
            .await
            .unwrap();
        if !rows.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    sup_cancel.cancel();
    sched_cancel.cancel();
    let _ = sup_handle.await.unwrap();
    let _ = sched_handle.await.unwrap();

    assert!(
        !rows.is_empty(),
        "supervised chain -> tee -> broadcaster -> scheduler should persist detections"
    );
    assert_eq!(rows[0].camera_id, camera_id);
    assert_eq!(rows[0].label, "person");
}

/// Persisted event identity end-to-end (S10 / api/graphql.md V1): a detection
/// pushed through the CV scheduler is published on the bus with the DB row's
/// identity, so the `id` a client sees over the `detectionEvents` subscription
/// is the same id `acknowledgeDetection` accepts.
#[tokio::test]
async fn detection_subscription_id_matches_row_and_acknowledges() {
    use falcon_core::WallClock;
    use falcon_db::DetectionFilter;
    use falcon_vision::{
        BoundingBox, ConstantDecoder, Detection, DetectionScheduler, ObjectDetector,
        SchedulerConfig, SchedulerKeyframe, StubObjectDetector,
    };
    use futures::StreamExt as _;

    let infra = TestInfra::new().await.unwrap();
    let repos = infra.repos.clone();
    let bus = infra.bus.clone();

    let gctx = GraphQLContext {
        repositories: repos.clone(),
        event_bus: bus.clone(),
        hls_registry: HlsRegistry::new(),
        public_origin: Url::parse("http://localhost:3000").unwrap(),
        matcher: Arc::new(falcon_vision::CosineFaceMatcher::new(
            Arc::new(repos.clone()),
            0.9,
        )),
        camera_lifecycle: Arc::new(falcon_api::NoopCameraLifecycle),
        ptz: Arc::new(falcon_api::NoPtzBackend),
        discovery: Arc::new(falcon_api::NoDiscovery),
        config_zones: Arc::new(std::collections::HashMap::new()),
    };
    let schema = build_schema()
        .data(gctx)
        .data(falcon_api::User::dev_admin())
        .finish();

    // Live GraphQL subscription over the shared bus. The first poll of this
    // stream runs the resolver and subscribes to the bus.
    let mut sub = schema.execute_stream(Request::new(
        "subscription { detectionEvents { id occurredAt label } }",
    ));

    let camera_id = CameraId::new();

    // CV scheduler wired to the SAME bus + detections repo the schema reads.
    let detector: Arc<dyn ObjectDetector> = Arc::new(StubObjectDetector::new(vec![Detection {
        label: "person".into(),
        confidence: 0.9,
        bbox: BoundingBox {
            xmin: 0.0,
            ymin: 0.0,
            xmax: 10.0,
            ymax: 10.0,
        },
    }]));
    let scheduler = DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: Duration::ZERO,
            event_debounce: Duration::from_millis(0),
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
        Arc::new(repos.clone()),
        Arc::new(repos.clone()),
        bus.clone(),
        WallClock::shared(),
    );

    // Drive one keyframe once the subscription is live (below the poll).
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let keyframes = futures::stream::iter(vec![SchedulerKeyframe {
            camera_id,
            codec: falcon_vision::KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"key"),
            pts: Duration::ZERO,
        }]);
        scheduler
            .run(keyframes, CancellationToken::new())
            .await
            .unwrap();
    });

    // Read the event the subscription delivers.
    let resp = tokio::time::timeout(Duration::from_secs(3), sub.next())
        .await
        .expect("subscription timed out")
        .expect("subscription ended without an event");
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    let event = &data["detectionEvents"];
    assert_eq!(event["label"], "person");
    let sub_id = event["id"].as_str().unwrap().to_string();

    // The DB row that the scheduler persisted.
    let rows = repos
        .detections
        .list(&DetectionFilter::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "scheduler should persist exactly one row");
    assert_eq!(
        sub_id,
        rows[0].id.to_string(),
        "subscription event id must equal the persisted row id"
    );
    assert!(rows[0].acknowledged_at.is_none());

    // The id delivered over the subscription is usable with acknowledgeDetection.
    let mutation = format!(r#"mutation {{ acknowledgeDetection(eventId: "{sub_id}") }}"#);
    let resp = schema.execute(Request::new(mutation)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    assert_eq!(resp.data.into_json().unwrap()["acknowledgeDetection"], true);

    let rows = repos
        .detections
        .list(&DetectionFilter::default(), 10, 0)
        .await
        .unwrap();
    assert!(
        rows[0].acknowledged_at.is_some(),
        "acknowledgeDetection with the subscription id should mark the row acknowledged"
    );
}
