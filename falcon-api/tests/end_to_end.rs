//! End-to-end test: a synthetic camera drives the recorder, segments land
//! in memory storage and the DB, and GraphQL queries see them.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;
use std::time::Duration;

use async_graphql::{Request, Variables};
use chrono::Utc;
use falcon_api::{ApiState, GraphQLContext, build_schema};
use falcon_core::{BroadcastEventBus, CameraId, CameraState, EventBus};
use falcon_db::{Camera, Pool, Repositories};
use falcon_storage::{OpendalStorage, Storage};
use falcon_stream::{
    AlwaysRecord, CameraIngest, ConcatSegmentMuxer, HlsRegistry, MotionGate, Recorder,
    RecorderConfig, SegmentMuxer, SyntheticCameraIngest,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use url::Url;

#[tokio::test]
async fn synthetic_camera_records_then_graphql_observes_segments() {
    // -- shared infra -------------------------------------------------------
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let repos = Repositories::from_pool(pool.clone());
    let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));

    // -- register a camera --------------------------------------------------
    let camera_id = CameraId::new();
    repos
        .cameras
        .create(&Camera {
            id: camera_id,
            name: "Front door".into(),
            url: "synthetic://test".into(),
            transport: "tcp".into(),
            state: CameraState::Healthy,
            state_detail: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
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
            key_prefix: format!("cameras/{camera_id}/segments"),
        },
        storage.clone(),
        muxer.clone(),
        motion,
        repos.segments.clone(),
        repos.recordings.clone(),
        bus.clone(),
    );
    let ingest = SyntheticCameraIngest::new(camera_id)
        .with_frame_interval(Duration::from_millis(2))
        .with_keyframe_every(10)
        .with_total_frames(80);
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

#[tokio::test]
async fn face_enrollment_via_graphql_persists_to_db() {
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let repos = Repositories::from_pool(pool);
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let gctx = GraphQLContext {
        repositories: repos.clone(),
        event_bus: bus,
        hls_registry: HlsRegistry::new(),
        public_origin: Url::parse("http://localhost:3000").unwrap(),
    };
    let schema = build_schema()
        .data(gctx)
        .data(falcon_api::User::dev_admin())
        .finish();

    let mutation = r#"
        mutation Enroll($input: EnrollFaceInput!) {
            enrollFace(input: $input) { id name }
        }
    "#;
    let mut embedding = vec![0.0f32; 512];
    embedding[0] = 1.0;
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

    // The matcher index sees the new embedding after refresh.
    let matcher = falcon_cv::CosineFaceMatcher::new(repos.faces.clone(), 0.9);
    matcher.refresh().await.unwrap();
    use falcon_cv::FaceMatcher as _;
    let m = matcher.match_face(&embedding).await.unwrap().unwrap();
    assert!((m.similarity - 1.0).abs() < 1e-6);
}

/// Persisted event identity end-to-end (S10 / api/graphql.md V1): a detection
/// pushed through the CV scheduler is published on the bus with the DB row's
/// identity, so the `id` a client sees over the `detectionEvents` subscription
/// is the same id `acknowledgeDetection` accepts.
#[tokio::test]
async fn detection_subscription_id_matches_row_and_acknowledges() {
    use falcon_core::WallClock;
    use falcon_cv::{
        BoundingBox, ConstantDecoder, Detection, DetectionScheduler, ObjectDetector,
        SchedulerConfig, SchedulerKeyframe, StubObjectDetector,
    };
    use falcon_db::DetectionFilter;
    use futures::StreamExt as _;

    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let repos = Repositories::from_pool(pool.clone());
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));

    let gctx = GraphQLContext {
        repositories: repos.clone(),
        event_bus: bus.clone(),
        hls_registry: HlsRegistry::new(),
        public_origin: Url::parse("http://localhost:3000").unwrap(),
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
        },
        Arc::new(ConstantDecoder::default()),
        detector,
        None,
        None,
        None,
        repos.detections.clone(),
        repos.faces.clone(),
        bus.clone(),
        WallClock::shared(),
    );

    // Drive one keyframe once the subscription is live (below the poll).
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let keyframes = futures::stream::iter(vec![SchedulerKeyframe {
            camera_id,
            payload: bytes::Bytes::from_static(b"key"),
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
