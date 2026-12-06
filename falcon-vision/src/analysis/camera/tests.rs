#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{
    AudioEventRow, BroadcastEventBus, DetectionEventRow, DetectionSink, EventBus, EventPayload,
    FaceEnrollment, FaceEnrollmentId, FaceGallery, FaceIdentity, FaceIdentityId, FaceMatchRow,
    PortError, WallClock,
};
use futures::StreamExt as _;
use image::RgbImage;
use parking_lot::Mutex;

use super::*;
use crate::analysis::decode::AccessUnitDecoder;
use crate::analysis::device_motion::{DeviceMotion, DeviceMotionConfig};
use crate::analysis::feed::AnalysisFeed;
use crate::analysis::inference::{BatchDetector, InferenceSchedulerConfig};
use crate::analysis::test_stream::moving_square_stream;
use crate::detector::{BoundingBox, Detection};
use crate::error::CvError;
use crate::face::{FaceDetection, FaceMatch, FaceMatcher, StubFaceDetector, StubFaceEmbedder};

/// "Detects" a person wherever a crop has near-white pixels.
struct BrightPersonDetector;

impl BatchDetector for BrightPersonDetector {
    fn detect_batch(&self, crops: &[RgbImage]) -> Result<Vec<Vec<Detection>>, CvError> {
        Ok(crops
            .iter()
            .map(|crop| {
                let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
                for (x, y, p) in crop.enumerate_pixels() {
                    if p.0.iter().all(|c| *c > 220) {
                        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
                    }
                }
                if x0 == u32::MAX {
                    return Vec::new();
                }
                vec![Detection {
                    label: "person".into(),
                    confidence: 0.9,
                    bbox: BoundingBox {
                        xmin: x0 as f32,
                        ymin: y0 as f32,
                        xmax: x1 as f32,
                        ymax: y1 as f32,
                    },
                }]
            })
            .collect())
    }
    fn input_size(&self) -> u32 {
        160
    }
    fn name(&self) -> &'static str {
        "bright"
    }
}

#[derive(Default)]
struct MemorySink {
    detections: Mutex<Vec<DetectionEventRow>>,
    faces: Mutex<Vec<FaceMatchRow>>,
}

#[async_trait]
impl DetectionSink for MemorySink {
    async fn insert_detection(&self, row: &DetectionEventRow) -> Result<(), PortError> {
        self.detections.lock().push(row.clone());
        Ok(())
    }
    async fn record_face_match(&self, row: &FaceMatchRow) -> Result<(), PortError> {
        self.faces.lock().push(row.clone());
        Ok(())
    }
    async fn insert_sound_event(&self, _row: &AudioEventRow) -> Result<(), PortError> {
        Ok(())
    }
}

struct EmptyGallery;

#[async_trait]
impl FaceGallery for EmptyGallery {
    async fn list_enrollments(&self) -> Result<Vec<FaceEnrollment>, PortError> {
        Ok(Vec::new())
    }
    async fn get_identity(&self, _id: FaceIdentityId) -> Result<Option<FaceIdentity>, PortError> {
        Ok(None)
    }
}

/// Matches every embedding to one identity and counts the calls.
#[derive(Default)]
struct AlwaysMatcher {
    calls: Mutex<u32>,
}

#[async_trait]
impl FaceMatcher for AlwaysMatcher {
    async fn match_face(&self, _embedding: &[f32]) -> Result<Option<FaceMatch>, CvError> {
        *self.calls.lock() += 1;
        Ok(Some(FaceMatch {
            identity_id: FaceIdentityId::new(),
            enrollment_id: FaceEnrollmentId::new(),
            similarity: 0.9,
        }))
    }
    async fn refresh(&self) -> Result<(), CvError> {
        Ok(())
    }
}

/// [`BrightPersonDetector`] that counts the crops it is asked to infer.
#[derive(Default)]
struct CountingDetector {
    crops: Mutex<usize>,
    /// Whether any crop held a near-white pixel: the test person.
    saw_bright: Mutex<bool>,
}

impl BatchDetector for CountingDetector {
    fn detect_batch(&self, crops: &[RgbImage]) -> Result<Vec<Vec<Detection>>, CvError> {
        *self.crops.lock() += crops.len();
        if crops
            .iter()
            .any(|c| c.pixels().any(|p| p.0.iter().all(|v| *v > 220)))
        {
            *self.saw_bright.lock() = true;
        }
        BrightPersonDetector.detect_batch(crops)
    }
    fn input_size(&self) -> u32 {
        BrightPersonDetector.input_size()
    }
    fn name(&self) -> &'static str {
        "counting"
    }
}

struct Rig {
    sink: Arc<MemorySink>,
    bus: Arc<dyn EventBus>,
    matcher: Arc<AlwaysMatcher>,
    detector: Arc<CountingDetector>,
}

/// Run one analyzer over `units` to completion.
async fn analyse(units: Vec<AnalysisAccessUnit>, faces: bool) -> Rig {
    analyse_with(units, faces, AnalysisMotion::Luma).await
}

/// Run one analyzer following `motion` over `units` to completion.
async fn analyse_with(units: Vec<AnalysisAccessUnit>, faces: bool, motion: AnalysisMotion) -> Rig {
    analyse_masked(units, faces, motion, Vec::new()).await
}

/// Run one analyzer with `masks` over `units` to completion.
async fn analyse_masked(
    units: Vec<AnalysisAccessUnit>,
    faces: bool,
    motion: AnalysisMotion,
    masks: Vec<MaskConfig>,
) -> Rig {
    let sink = Arc::new(MemorySink::default());
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(256));
    let matcher = Arc::new(AlwaysMatcher::default());
    let detector = Arc::new(CountingDetector::default());
    let scheduler = Arc::new(
        InferenceScheduler::start(detector.clone(), InferenceSchedulerConfig::default()).unwrap(),
    );
    let outputs = AnalysisOutputs {
        sink: sink.clone(),
        gallery: Arc::new(EmptyGallery),
        event_bus: bus.clone(),
        clock: WallClock::shared(),
        cursors: None,
        deferred: None,
    };
    let config = CameraAnalyzerConfig {
        analysis_fps: 100.0,
        regions: MotionRegionConfig::default(),
        tracker: TrackerConfig::default(),
        event_debounce: Duration::from_secs(10),
        faces: faces.then(|| FaceStack {
            detector: Arc::new(StubFaceDetector {
                faces: vec![FaceDetection {
                    bbox: BoundingBox {
                        xmin: 1.0,
                        ymin: 1.0,
                        xmax: 10.0,
                        ymax: 10.0,
                    },
                    confidence: 0.9,
                    landmarks: None,
                }],
            }),
            embedder: Arc::new(StubFaceEmbedder::zeros(4)),
            matcher: matcher.clone(),
        }),
        max_face_attempts: 3,
        decode_failure_threshold: 3,
        motion,
        masks,
    };
    let health = HealthRegistry::new(bus.clone());
    let camera = CameraId::new();
    let analyzer = CameraAnalyzer::new(camera, config, scheduler, outputs, &health);
    let (tx, rx) = mpsc::channel(units.len().max(1));
    let task = tokio::spawn(analyzer.run(rx, CancellationToken::new()));
    // Pace the feed so every inference completes before the next frame.
    for unit in units {
        tx.send(unit).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    drop(tx);
    task.await.unwrap();
    Rig {
        sink,
        bus,
        matcher,
        detector,
    }
}

fn units(stream: Vec<Vec<u8>>) -> Vec<AnalysisAccessUnit> {
    stream
        .into_iter()
        .enumerate()
        .map(|(i, au)| AnalysisAccessUnit {
            codec: KeyframeCodec::H264,
            payload: Bytes::from(au),
            pts: Duration::from_millis(i as u64 * 100),
            keyframe: i == 0,
            received_at: Timestamp::now(),
        })
        .collect()
}

/// A person walking across the frame is one detection event, located where
/// the person is, not one event per frame.
#[tokio::test]
async fn a_moving_person_is_reported_once() {
    let stream = moving_square_stream(320, 192, 12, 24, |i| (i > 0).then(|| (20 + i * 3, 80)));
    let rig = analyse(units(stream), false).await;
    let rows = rig.sink.detections.lock().clone();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].label, "person");
    let [x0, y0, x1, y1] = rows[0].bbox;
    assert!(
        y0 >= 70.0 && y1 <= 115.0 && x1 > x0,
        "bbox {:?}",
        rows[0].bbox
    );
}

/// A device with `max_alarm`, fed by `notifications` through the sink
/// interface the ONVIF pull-point driver delivers into.
fn device_after(notifications: &[bool], max_alarm: Option<Duration>) -> Arc<DeviceMotion> {
    let device = Arc::new(DeviceMotion::new(
        CameraId::new(),
        DeviceMotionConfig {
            hold: Duration::ZERO,
            max_alarm,
        },
    ));
    let source: Arc<dyn crate::OnvifMotionSink> = device.clone();
    for active in notifications {
        source.motion(*active);
    }
    device
}

fn moving_person() -> Vec<AnalysisAccessUnit> {
    units(moving_square_stream(320, 192, 12, 24, |i| {
        (i > 0).then(|| (20 + i * 3, 80))
    }))
}

/// A person standing still: luma motion never sees it.
fn standing_person() -> Vec<AnalysisAccessUnit> {
    units(moving_square_stream(320, 192, 12, 24, |_| Some((140, 80))))
}

/// adr/0035: in onvif mode nothing is inferred while the device reports no
/// motion, even with a person walking through the frame.
#[tokio::test]
async fn onvif_mode_infers_nothing_while_the_device_is_still() {
    let device = device_after(&[true, false], None);
    let rig = analyse_with(moving_person(), false, AnalysisMotion::Onvif(device)).await;
    assert_eq!(*rig.detector.crops.lock(), 0);
    assert!(rig.sink.detections.lock().is_empty());
}

/// While the device reports motion the whole frame is inferred, so an
/// object luma motion cannot see is still found.
#[tokio::test]
async fn onvif_mode_infers_the_whole_frame_while_the_device_reports_motion() {
    let luma = analyse(standing_person(), false).await;
    assert!(
        luma.sink.detections.lock().is_empty(),
        "luma sees no motion"
    );

    let device = device_after(&[true], None);
    let rig = analyse_with(standing_person(), false, AnalysisMotion::Onvif(device)).await;
    assert!(*rig.detector.crops.lock() > 0);
    let rows = rig.sink.detections.lock().clone();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].label, "person");
}

/// Whole-frame tiles overlap: the 320x192 frame is two 192-px tiles
/// sharing x 128..192, and the standing person sits inside that overlap,
/// so both tiles see it whole. It is still one object: one track, one face
/// lookup, one face-match row.
#[tokio::test]
async fn a_person_seen_by_two_tiles_is_one_track() {
    let device = device_after(&[true], None);
    let rig = analyse_with(standing_person(), true, AnalysisMotion::Onvif(device)).await;
    assert!(*rig.detector.crops.lock() >= 2, "both tiles were inferred");
    assert_eq!(*rig.matcher.calls.lock(), 1, "one face lookup");
    assert_eq!(rig.sink.faces.lock().len(), 1, "one face-match row");
    let rows = rig.sink.detections.lock().clone();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let [x0, y0, x1, y1] = rows[0].bbox;
    assert!(
        x0 <= 141.0 && x1 >= 163.0 && y0 <= 81.0 && y1 >= 103.0,
        "the reported box spans the seam: {:?}",
        rows[0].bbox
    );
}

/// A device stuck on motion-on stops triggering inference at the maximum.
#[tokio::test]
async fn a_stuck_device_alarm_expires() {
    let device = device_after(&[true], Some(Duration::from_millis(1)));
    tokio::time::sleep(Duration::from_millis(20)).await;
    // Resent motion-on is not a new alarm.
    let sink: Arc<dyn crate::OnvifMotionSink> = device.clone();
    sink.motion(true);
    let rig = analyse_with(moving_person(), false, AnalysisMotion::Onvif(device)).await;
    assert_eq!(*rig.detector.crops.lock(), 0);
}

/// Before the device has said anything, onvif mode analyses as luma does
/// rather than going blind.
#[tokio::test]
async fn onvif_mode_without_a_verdict_analyses_as_luma() {
    let device = device_after(&[], None);
    let rig = analyse_with(moving_person(), false, AnalysisMotion::Onvif(device)).await;
    assert_eq!(rig.sink.detections.lock().len(), 1);
}

/// In both mode either signal triggers inference.
#[tokio::test]
async fn both_mode_infers_on_either_signal() {
    let still = device_after(&[false], None);
    let rig = analyse_with(moving_person(), false, AnalysisMotion::Both(still)).await;
    assert_eq!(rig.sink.detections.lock().len(), 1, "luma motion triggers");

    let moving = device_after(&[true], None);
    let rig = analyse_with(standing_person(), false, AnalysisMotion::Both(moving)).await;
    assert_eq!(
        rig.sink.detections.lock().len(),
        1,
        "device motion triggers"
    );
}

/// A mask over the standing person: x 128..176, y 67..115 of 320x192.
fn mask_over_standing_person() -> Vec<MaskConfig> {
    vec![MaskConfig {
        name: "person".into(),
        polygon: vec![[0.40, 0.35], [0.55, 0.35], [0.55, 0.60], [0.40, 0.60]],
    }]
}

/// adr/0037: with the whole frame inferred, a person under a mask never
/// reaches inference: the tiles are inferred, and none holds a pixel of it.
#[tokio::test]
async fn masked_pixels_never_reach_inference() {
    let device = device_after(&[true], None);
    let control = analyse_with(standing_person(), false, AnalysisMotion::Onvif(device)).await;
    assert!(*control.detector.saw_bright.lock(), "unmasked, it is seen");

    let device = device_after(&[true], None);
    let rig = analyse_masked(
        standing_person(),
        true,
        AnalysisMotion::Onvif(device),
        mask_over_standing_person(),
    )
    .await;
    assert!(*rig.detector.crops.lock() > 0, "the tiles were inferred");
    assert!(!*rig.detector.saw_bright.lock(), "no masked pixel inferred");
    assert!(rig.sink.detections.lock().is_empty());
    assert_eq!(*rig.matcher.calls.lock(), 0, "nor face-matched");
}

/// adr/0037: motion inside a mask is no motion, so it costs no inference;
/// a mask elsewhere in the frame changes nothing.
#[tokio::test]
async fn motion_under_a_mask_is_not_inferred() {
    let left_half = vec![MaskConfig {
        name: "left".into(),
        polygon: vec![[0.0, 0.0], [0.5, 0.0], [0.5, 1.0], [0.0, 1.0]],
    }];
    let stream = || {
        units(moving_square_stream(320, 192, 12, 24, |i| {
            (i > 0).then(|| (20 + i * 3, 80))
        }))
    };
    let rig = analyse_masked(stream(), false, AnalysisMotion::Luma, left_half).await;
    assert_eq!(*rig.detector.crops.lock(), 0);
    assert!(rig.sink.detections.lock().is_empty());

    let right_half = vec![MaskConfig {
        name: "right".into(),
        polygon: vec![[0.6, 0.0], [1.0, 0.0], [1.0, 1.0], [0.6, 1.0]],
    }];
    let rig = analyse_masked(stream(), false, AnalysisMotion::Luma, right_half).await;
    assert_eq!(rig.sink.detections.lock().len(), 1);
}

#[tokio::test]
async fn a_static_scene_reports_nothing() {
    let stream = moving_square_stream(320, 192, 10, 24, |_| None);
    let rig = analyse(units(stream), false).await;
    assert!(rig.sink.detections.lock().is_empty());
}

/// Faces are looked for only on confirmed people, and a matched person is
/// not matched again.
#[tokio::test]
async fn a_tracked_person_is_face_matched_once() {
    let stream = moving_square_stream(320, 192, 12, 24, |i| (i > 0).then(|| (20 + i * 3, 80)));
    let rig = analyse(units(stream), true).await;
    assert_eq!(*rig.matcher.calls.lock(), 1);
    assert_eq!(rig.sink.faces.lock().len(), 1);
    let _ = rig.bus;
}

/// The published envelope carries the persisted row's identity.
#[tokio::test]
async fn detection_events_are_published_with_the_row_id() {
    let sink = Arc::new(MemorySink::default());
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let mut events = bus.subscribe();
    let outputs = AnalysisOutputs {
        sink: sink.clone(),
        gallery: Arc::new(EmptyGallery),
        event_bus: bus.clone(),
        clock: WallClock::shared(),
        cursors: None,
        deferred: None,
    };
    let mut emitter = Emitter::new(CameraId::new(), Duration::from_secs(10));
    let track = Track {
        id: 1,
        label: "car".into(),
        bbox: BoundingBox {
            xmin: 0.0,
            ymin: 0.0,
            xmax: 5.0,
            ymax: 5.0,
        },
        confidence: 0.8,
        hits: 2,
        misses: 0,
        confirmed: true,
        first_seen: Duration::ZERO,
        last_seen: Duration::ZERO,
    };
    assert!(emitter.track_confirmed(&outputs, &track).await.unwrap());
    // Debounced: a second car within the window is not reported.
    assert!(!emitter.track_confirmed(&outputs, &track).await.unwrap());
    let event = events.next().await.unwrap();
    assert_eq!(event.id, sink.detections.lock()[0].id);
    assert!(matches!(event.payload, EventPayload::DetectionEvent(_)));
}

/// A non-H.264 analysis stream degrades the camera once and decodes
/// nothing.
#[tokio::test]
async fn an_h265_stream_is_excluded() {
    let mut units = units(moving_square_stream(64, 48, 3, 8, |_| None));
    for unit in &mut units {
        unit.codec = KeyframeCodec::H265;
    }
    let rig = analyse(units, false).await;
    assert!(rig.sink.detections.lock().is_empty());
}

#[test]
fn a_full_feed_drops_until_the_next_keyframe() {
    let camera = CameraId::new();
    let (mut feed, mut rx) = AnalysisFeed::channel(camera, 1);
    let unit = |keyframe| AnalysisAccessUnit {
        codec: KeyframeCodec::H264,
        payload: Bytes::new(),
        pts: Duration::ZERO,
        keyframe,
        received_at: Timestamp::now(),
    };
    assert!(feed.push(unit(true)));
    assert!(!feed.push(unit(false)), "queue full");
    rx.try_recv().unwrap();
    assert!(
        !feed.push(unit(false)),
        "a P-frame after a drop waits for a keyframe"
    );
    assert!(feed.push(unit(true)));
    assert!(rx.try_recv().unwrap().keyframe);
}

/// Panics on an empty access unit, decodes nothing otherwise, and counts
/// the units it was fed.
struct PanicsOnEmpty {
    fed: u32,
}

impl AccessUnitDecoder for PanicsOnEmpty {
    fn decode(
        &mut self,
        access_unit: &[u8],
        _pts: Duration,
        _keep: bool,
    ) -> Result<Option<YuvFrame>, CvError> {
        assert!(!access_unit.is_empty(), "decoder panicked on purpose");
        self.fed += 1;
        Ok(None)
    }
}

/// A decoder that panics is replaced, the unit counts as a decode failure,
/// and the fresh decoder serves the next unit; a decoder that does not
/// panic is handed back as it was.
#[tokio::test]
async fn a_panicked_decoder_is_rebuilt() {
    let camera = CameraId::new();
    let (decoder, out) = decode_blocking(
        camera,
        Box::new(PanicsOnEmpty { fed: 7 }),
        Bytes::from_static(&[1]),
        Duration::ZERO,
        true,
        || Some(Box::new(PanicsOnEmpty { fed: 0 })),
    )
    .await;
    assert!(matches!(out, Ok(None)));
    assert_eq!(
        decoder.unwrap().fed,
        8,
        "the same decoder came back, not a rebuilt one"
    );

    let (decoder, out) = decode_blocking(
        camera,
        Box::new(PanicsOnEmpty { fed: 7 }),
        Bytes::new(),
        Duration::ZERO,
        true,
        || Some(Box::new(PanicsOnEmpty { fed: 0 })),
    )
    .await;
    assert!(matches!(out, Err(CvError::NalDecode(_))));
    let decoder = decoder.expect("a replacement decoder");
    assert_eq!(decoder.fed, 0, "the replacement is fresh");

    let (decoder, out) = decode_blocking(
        camera,
        decoder,
        Bytes::from_static(&[1]),
        Duration::ZERO,
        true,
        || None,
    )
    .await;
    assert!(out.is_ok());
    assert_eq!(decoder.unwrap().fed, 1);
}
