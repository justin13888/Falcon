//! End-to-end tests: a synthetic camera drives the recorder and analysis,
//! and the REST API reads what they wrote.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use falcon_core::CameraId;
use falcon_ingest::{CameraIngest, SyntheticCameraIngest};
use falcon_media::{AlwaysRecord, ConcatSegmentMuxer, MotionGate, SegmentMuxer};
use falcon_record::{Recorder, RecorderConfig};
use serde_json::{Value, json};
use support::photos::{PHOTO, embedding};
use support::{ADMIN, Harness, OPERATOR, VIEWER};
use testkit::TestInfra;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn synthetic_camera_records_then_the_api_lists_its_segments() {
    // -- shared infra (testkit in-memory bundle) ----------------------------
    let h = Harness::new().await;
    let infra = &h.infra;
    let repos = infra.repos.clone();
    let media = infra.media.clone();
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
            chunk_duration: Duration::from_secs(60),
            key_prefix: format!("cameras/{camera_id}/segments"),
        },
        media.clone(),
        muxer.clone(),
        motion,
        repos.segments.clone(),
        repos.chunks.clone(),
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
        let range = falcon_storage::FragmentRange {
            offset: seg.byte_offset,
            len: seg.size_bytes,
        };
        let bytes = media
            .read_fragment(&key, seg.camera_id, range)
            .await
            .unwrap();
        assert!(!bytes.is_empty());
    }

    // -- read it back through the API ----------------------------------------
    let get = |path: String| {
        let client = &h.client;
        async move {
            let res = client.get(&path).bearer(VIEWER).send().await;
            res.assert_status(200);
            res.json::<Value>()
        }
    };
    let cameras = get("/api/cameras".into()).await;
    assert_eq!(cameras.as_array().unwrap().len(), 1);
    assert_eq!(cameras[0]["name"], "Front door");

    let recordings = get(format!("/api/cameras/{camera_id}/recordings")).await;
    assert_eq!(recordings[0]["id"], recording_id.to_string());

    let segs = get(format!("/api/recordings/{recording_id}/segments")).await;
    assert_eq!(segs.as_array().unwrap().len(), segments.len());

    let live = get(format!("/api/cameras/{camera_id}/live")).await;
    assert!(
        live["master_url"]
            .as_str()
            .unwrap()
            .contains(&camera_id.to_string())
    );
    h.client.assert_conformance();
}

/// The freshness contract (cv/face.md, server/wiring.md): enrolling and
/// deleting refresh the context's `FaceMatcher` after they commit, so a
/// just-enrolled face is matchable, and a just-deleted one is not, with no
/// periodic tick and no restart. The test never calls `refresh()` itself.
#[tokio::test]
async fn an_enrolled_face_is_matchable_without_restart() {
    let h = Harness::new().await;
    let matcher = h.api.context().matcher.clone();

    let embedding = embedding();
    assert!(
        matcher
            .match_face(&embedding)
            .await
            .unwrap()
            .matched()
            .is_none(),
        "empty index must not match"
    );

    let res = h
        .client
        .post("/api/faces/enrollments")
        .bearer(ADMIN)
        .json(&json!({ "name": "Alice", "photos": [PHOTO] }))
        .send()
        .await;
    res.assert_status(200);
    let identity_id = res.json::<Value>()["id"].as_str().unwrap().to_owned();

    let m = matcher
        .match_face(&embedding)
        .await
        .unwrap()
        .matched()
        .expect("enrolled face must match after the write-triggered refresh");
    assert!((m.similarity - 1.0).abs() < 1e-6);

    h.client
        .delete(&format!("/api/faces/identities/{identity_id}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    assert!(
        matcher
            .match_face(&embedding)
            .await
            .unwrap()
            .matched()
            .is_none(),
        "deleted identity must not match after the write-triggered refresh"
    );
    h.client.assert_conformance();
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
    let media = infra.media.clone();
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
            chunk_duration: Duration::from_secs(60),
            key_prefix: format!("cameras/{camera_id}/segments"),
        },
        media.clone(),
        Arc::new(ConcatSegmentMuxer),
        Arc::new(AlwaysRecord),
        repos.segments.clone(),
        repos.chunks.clone(),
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
            ..SupervisorConfig::default()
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

/// Persisted event identity end-to-end: a detection pushed through the CV
/// scheduler is published with the DB row's identity and journaled, so the
/// `id` a client reads off the event stream is the one
/// `POST /api/detections/{id}/acknowledge` accepts.
#[tokio::test]
async fn a_streamed_detection_carries_the_id_acknowledge_accepts() {
    use falcon_core::{EventPayload, WallClock};
    use falcon_db::DetectionFilter;
    use falcon_vision::{
        BoundingBox, ConstantDecoder, Detection, DetectionScheduler, ObjectDetector,
        SchedulerConfig, SchedulerKeyframe, StubObjectDetector,
    };

    let h = Harness::new().await;
    let repos = h.infra.repos.clone();
    let bus = h.infra.bus.clone();
    let api = h.api.context().clone();

    // The journal writer, as the server runs it, subscribed before anything
    // is published.
    let mut feed = api.feed.subscribe();
    let writer_cancel = CancellationToken::new();
    let writer = tokio::spawn(falcon_api::run_journal_writer(
        bus.subscribe(),
        api.repositories.journal.clone(),
        api.feed.clone(),
        writer_cancel.clone(),
    ));

    let camera_id = CameraId::new();

    // CV scheduler wired to the SAME bus + detections repo the API reads.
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

    // One keyframe, run to completion.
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

    // Once the detection is journaled, stop the writer.
    loop {
        let entry = feed.recv().await.unwrap();
        if matches!(entry.event.payload, EventPayload::DetectionEvent(_)) {
            break;
        }
    }
    writer_cancel.cancel();
    writer.await.unwrap();

    // Replay the whole journal over the event stream; a cancelled shutdown
    // token ends it once caught up.
    api.shutdown.cancel();
    let res = h
        .client
        .get("/api/events/stream")
        .header("last-event-id", "0")
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(200);
    let events = res.events();
    let detection = events
        .iter()
        .find(|e| e.event.as_deref() == Some("detection"))
        .expect("the detection is on the stream");
    let data: Value = detection.json();
    assert_eq!(data["label"], "person");
    let streamed_id = data["id"].as_str().unwrap().to_owned();

    let rows = repos
        .detections
        .list(&DetectionFilter::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "scheduler should persist exactly one row");
    assert_eq!(
        streamed_id,
        rows[0].id.to_string(),
        "stream id is the row id"
    );
    assert!(rows[0].acknowledged_at.is_none());

    h.client
        .post(&format!("/api/detections/{streamed_id}/acknowledge"))
        .bearer(OPERATOR)
        .send()
        .await
        .assert_status(204);
    let rows = repos
        .detections
        .list(&DetectionFilter::default(), 10, 0)
        .await
        .unwrap();
    assert!(rows[0].acknowledged_at.is_some());
    h.client.assert_conformance();
}
