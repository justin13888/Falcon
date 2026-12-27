//! End-to-end tests: a synthetic camera drives the recorder and analysis,
//! and the REST API reads what they wrote.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use falcon_core::{CameraId, EventBus, HealthRegistry, WallClock};
use falcon_db::Repositories;
use falcon_ingest::{CameraIngest, FrameStream};
use falcon_media::{
    AlwaysRecord, ConcatSegmentMuxer, FrameKind, MediaFrame, MotionGate, SegmentMuxer, StreamError,
    StreamParameters, VideoCodec,
};
use falcon_record::{Recorder, RecorderConfig};
use falcon_vision::{
    AnalysisAccessUnit, AnalysisFeed, AnalysisMotion, AnalysisOutputs, BoundingBox, CameraAnalyzer,
    CameraAnalyzerConfig, Detection, InferenceScheduler, InferenceSchedulerConfig, KeyframeCodec,
    MockBatchDetector, MotionRegionConfig, SheddingConfig, TrackerConfig, moving_square_stream,
};
use futures::StreamExt as _;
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

/// The freshness contract: enrolling and deleting refresh the context's
/// `FaceMatcher` after they commit, so a just-enrolled face is matchable, and
/// a just-deleted one is not, with no periodic tick and no restart. The test
/// never calls `refresh()` itself.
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

/// Finds a person wherever a crop has near-white pixels: the square of
/// [`walk`].
fn white_square_detector() -> MockBatchDetector {
    let mut detector = MockBatchDetector::new();
    detector.expect_input_size().return_const(160u32);
    detector.expect_name().return_const("white-square");
    detector.expect_detect_batch().returning(|crops| {
        let person = |white: Vec<(f32, f32)>| {
            let (x, y): (Vec<f32>, Vec<f32>) = white.into_iter().unzip();
            Some(Detection {
                label: "person".into(),
                confidence: 0.9,
                bbox: BoundingBox {
                    xmin: x.iter().copied().reduce(f32::min)?,
                    ymin: y.iter().copied().reduce(f32::min)?,
                    xmax: x.iter().copied().reduce(f32::max)? + 1.0,
                    ymax: y.iter().copied().reduce(f32::max)? + 1.0,
                },
            })
        };
        Ok(crops
            .iter()
            .map(|crop| {
                let white = crop
                    .enumerate_pixels()
                    .filter(|(_, _, p)| p.0.iter().all(|c| *c > 220))
                    .map(|(x, y, _)| (x as f32, y as f32))
                    .collect();
                person(white).into_iter().collect()
            })
            .collect())
    });
    detector
}

/// Media time between two frames of a [`walk`].
const FRAME: Duration = Duration::from_millis(100);

/// A bright square walking across a still scene, each frame a keyframe that
/// decodes on its own.
fn walk() -> Vec<Bytes> {
    (0..40)
        .flat_map(|i| moving_square_stream(320, 192, 1, 24, |_| Some((20 + i * 3, 80))))
        .map(Bytes::from)
        .collect()
}

/// An analyzer of `camera`, writing to the database and the bus as the
/// server's does. It reports a label once.
fn analyzer(camera: CameraId, repos: &Repositories, bus: &Arc<dyn EventBus>) -> CameraAnalyzer {
    let repos = Arc::new(repos.clone());
    CameraAnalyzer::new(
        camera,
        CameraAnalyzerConfig {
            analysis_fps: 100.0,
            shedding: SheddingConfig::default(),
            // Regions from the second frame on.
            regions: MotionRegionConfig {
                calibration: Duration::ZERO,
                min_frames: 1,
                ..MotionRegionConfig::default()
            },
            tracker: TrackerConfig::default(),
            event_debounce: Duration::from_secs(3600),
            faces: None,
            plates: None,
            decode_failure_threshold: 10,
            motion: AnalysisMotion::Luma,
            masks: Vec::new(),
            zones: Vec::new(),
            review_gap: Duration::from_secs(30),
        },
        Arc::new(
            InferenceScheduler::start(
                Arc::new(white_square_detector()),
                InferenceSchedulerConfig::default(),
            )
            .unwrap(),
        ),
        AnalysisOutputs {
            sink: repos.clone(),
            reviews: repos.clone(),
            gallery: repos,
            event_bus: bus.clone(),
            clock: WallClock::shared(),
            cursors: None,
            deferred: None,
            stills: None,
        },
        &HealthRegistry::new(bus.clone()),
    )
}

/// A camera watching a [`walk`] that starts over at its end.
struct WalkIngest(CameraId);

#[async_trait::async_trait]
impl CameraIngest for WalkIngest {
    fn camera_id(&self) -> CameraId {
        self.0
    }
    async fn start(&self) -> Result<(StreamParameters, FrameStream), StreamError> {
        let params = StreamParameters {
            video_codec: Some(VideoCodec::H264),
            ..StreamParameters::default()
        };
        let frames = walk().into_iter().cycle().zip(0u32..);
        let frames = futures::stream::iter(frames).then(|(payload, i)| async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok(MediaFrame {
                payload,
                kind: FrameKind::Video(VideoCodec::H264),
                pts: FRAME * i,
                dts: FRAME * i,
                is_keyframe: true,
                received_at: jiff::Timestamp::now(),
            })
        });
        Ok((params, Box::pin(frames)))
    }
}

/// The keyframe tee is connected inside the supervised chain. A camera
/// without a substream, driven by a `CameraSupervisor` with a shared
/// `KeyframeBroadcaster`, is analysed on its main stream's keyframes
/// (adr/0034): they flow ingest -> tee_keyframes -> broadcaster -> analyzer
/// and detection rows land in the DB end-to-end.
#[tokio::test]
async fn supervised_camera_feeds_the_analyzer_and_persists_detections() {
    use falcon_db::DetectionFilter;
    use falcon_ingest::{KeyframeBroadcaster, with_parameter_sets};
    use falcon_record::{BackoffConfig, CameraSupervisor, SupervisorConfig};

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
    let ingest: Arc<dyn CameraIngest> = Arc::new(WalkIngest(camera_id));

    // The one shared broadcaster: the supervised chain feeds it, the analyzer's
    // feed reads it (mirrors falcon-server wiring).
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

    // Subscribed before the camera starts, as the server's feed task is.
    let mut keyframes = keyframe_bus.subscribe();
    let (mut feed, mut units) = AnalysisFeed::channel(camera_id, 64);
    let feeder = tokio::spawn(async move {
        while let Some(n) = keyframes.next().await {
            feed.push(AnalysisAccessUnit {
                codec: KeyframeCodec::H264,
                payload: with_parameter_sets(&n.params, &n.payload),
                pts: n.pts,
                keyframe: true,
                received_at: n.received_at,
            });
        }
    });
    let analyzer = analyzer(camera_id, &repos, &bus);
    let sup_cancel = CancellationToken::new();
    let analyzer_cancel = CancellationToken::new();
    let analyzer_cancel_task = analyzer_cancel.clone();
    let analysis =
        tokio::spawn(async move { analyzer.run(&mut units, analyzer_cancel_task).await });

    // Supervisor task: drives the camera through the teed chain.
    let sup_cancel_task = sup_cancel.clone();
    let sup_handle = tokio::spawn(async move { supervisor.run(sup_cancel_task).await });

    // Poll until detection rows produced by the teed keyframes appear.
    let mut rows = Vec::new();
    for _ in 0..500 {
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
    analyzer_cancel.cancel();
    let _ = sup_handle.await.unwrap();
    analysis.await.unwrap();
    feeder.abort();

    assert!(
        !rows.is_empty(),
        "supervised chain -> tee -> broadcaster -> analyzer should persist detections"
    );
    assert_eq!(rows[0].camera_id, camera_id);
    assert_eq!(rows[0].label, "person");
}

/// Persisted event identity end-to-end: a detection the camera's
/// analyzer makes is published with the DB row's identity and journaled, so the
/// `id` a client reads off the event stream is the one
/// `POST /api/detections/{id}/acknowledge` accepts.
#[tokio::test]
async fn a_streamed_detection_carries_the_id_acknowledge_accepts() {
    use falcon_core::EventPayload;
    use falcon_db::DetectionFilter;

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
    h.infra
        .insert_camera_row(&testkit::camera_row(camera_id, "Analysis cam"))
        .await
        .unwrap();

    // An analyzer on the SAME bus and database the API reads, fed until it
    // is cancelled.
    let (units, mut input) = tokio::sync::mpsc::channel(1);
    let feeder = tokio::spawn(async move {
        for (payload, i) in walk().into_iter().cycle().zip(0u32..) {
            let unit = AnalysisAccessUnit {
                codec: KeyframeCodec::H264,
                payload,
                pts: FRAME * i,
                keyframe: true,
                received_at: jiff::Timestamp::now(),
            };
            if units.send(unit).await.is_err() {
                break;
            }
        }
    });
    let analyzer = analyzer(camera_id, &repos, &bus);
    let analyzer_cancel = CancellationToken::new();
    let cancel = analyzer_cancel.clone();
    let analysis = tokio::spawn(async move { analyzer.run(&mut input, cancel).await });

    // Once the detection is journaled, stop the analyzer and the writer.
    loop {
        let entry = feed.recv().await.unwrap();
        if matches!(entry.event.payload, EventPayload::DetectionEvent(_)) {
            break;
        }
    }
    analyzer_cancel.cancel();
    analysis.await.unwrap();
    feeder.await.unwrap();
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
    assert_eq!(rows.len(), 1, "the debounce leaves exactly one row");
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
