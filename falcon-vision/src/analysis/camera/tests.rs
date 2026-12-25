#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod activity;
mod stills;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{
    ActivityBucketRow, AudioEventRow, BroadcastEventBus, CameraSnapshot, CameraStats, Clock,
    DetectionEventRow, DetectionSink, EventBus, EventPayload, FaceEnrollment, FaceEnrollmentId,
    FaceGallery, FaceIdentity, FaceIdentityId, FaceLabel, FaceMatchRow, FaceSightingRow, PortError,
    ReviewItemId, ReviewSeverity, ReviewSink, StillStore, WallClock,
};
use futures::StreamExt as _;
use image::RgbImage;
use parking_lot::Mutex;

use super::*;
use crate::analysis::decode::AccessUnitDecoder;
use crate::analysis::device_motion::{DeviceMotion, DeviceMotionConfig};
use crate::analysis::emit::Emitter;
use crate::analysis::feed::AnalysisFeed;
use crate::analysis::frame::YuvFrame;
use crate::analysis::inference::{BatchDetector, InferenceSchedulerConfig};
use crate::analysis::test_stream::moving_square_stream;
use crate::analysis::tracker::Track;
use crate::analysis::{FaceRules, MockPlateReader, PlateRead, PlateRules};
use crate::detector::{BoundingBox, Detection};
use crate::error::CvError;
use crate::face::{
    FaceDetection, FaceDetector, FaceMatch, FaceMatcher, FaceVerdict, StubFaceDetector,
    StubFaceEmbedder,
};
use falcon_core::ReviewItemRow;
use std::time::Instant;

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
    /// Every face sighting written, in order.
    sightings: Mutex<Vec<FaceSightingRow>>,
    /// Review items by id, as the last upsert left them.
    reviews: Mutex<Vec<ReviewItemRow>>,
    /// Upserts to fail before the sink starts accepting them.
    failing_review_writes: Mutex<u32>,
    /// Every `close_open_review_items` call, as (camera, keep).
    review_sweeps: Mutex<Vec<(Option<CameraId>, Option<ReviewItemId>)>>,
    /// Every activity bucket written, in order.
    activity: Mutex<Vec<ActivityBucketRow>>,
    /// Activity writes to fail before the sink starts accepting them.
    failing_activity_writes: Mutex<u32>,
}

#[async_trait]
impl ReviewSink for MemorySink {
    async fn upsert_review_item(&self, row: &ReviewItemRow) -> Result<(), PortError> {
        {
            let mut failing = self.failing_review_writes.lock();
            if *failing > 0 {
                *failing -= 1;
                return Err(PortError::new(std::io::Error::other("database down")));
            }
        }
        let mut reviews = self.reviews.lock();
        reviews.retain(|r| r.id != row.id);
        reviews.push(row.clone());
        Ok(())
    }

    async fn close_open_review_items(
        &self,
        camera_id: Option<CameraId>,
        keep: Option<ReviewItemId>,
    ) -> Result<u64, PortError> {
        self.review_sweeps.lock().push((camera_id, keep));
        let mut closed = 0;
        for row in self.reviews.lock().iter_mut() {
            if row.ended_at.is_none()
                && camera_id.is_none_or(|c| c == row.camera_id)
                && keep != Some(row.id)
            {
                row.ended_at = Some(row.started_at);
                closed += 1;
            }
        }
        Ok(closed)
    }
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
    async fn record_face_sighting(&self, row: &FaceSightingRow) -> Result<(), PortError> {
        self.sightings.lock().push(row.clone());
        Ok(())
    }
    async fn insert_sound_event(&self, _row: &AudioEventRow) -> Result<(), PortError> {
        Ok(())
    }
    async fn record_activity(&self, row: &ActivityBucketRow) -> Result<(), PortError> {
        {
            let mut failing = self.failing_activity_writes.lock();
            if *failing > 0 {
                *failing -= 1;
                return Err(PortError::new(std::io::Error::other("database down")));
            }
        }
        self.activity.lock().push(row.clone());
        Ok(())
    }
}

struct OnePersonGallery;

#[async_trait]
impl FaceGallery for OnePersonGallery {
    async fn list_enrollments(&self) -> Result<Vec<FaceEnrollment>, PortError> {
        Ok(Vec::new())
    }
    async fn get_identity(&self, id: FaceIdentityId) -> Result<Option<FaceIdentity>, PortError> {
        Ok(Some(FaceIdentity {
            id,
            name: "Alice".into(),
            description: None,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        }))
    }
}

/// Matches every embedding to one identity and counts the calls.
#[derive(Default)]
struct AlwaysMatcher {
    calls: Mutex<u32>,
}

#[async_trait]
impl FaceMatcher for AlwaysMatcher {
    async fn match_face(&self, _embedding: &[f32]) -> Result<FaceVerdict, CvError> {
        *self.calls.lock() += 1;
        Ok(FaceVerdict::Match(FaceMatch {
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
    /// Most crops in one call: one camera's requests are inferred one at a
    /// time, so most regions in one frame, up to the scheduler's batch.
    most_crops: Mutex<usize>,
    /// When it was last called.
    last_call: Mutex<Option<Timestamp>>,
    /// Whether any crop held a near-white pixel: the test person.
    saw_bright: Mutex<bool>,
    /// What everything found is said to be, instead of a person.
    label: Option<&'static str>,
}

impl BatchDetector for CountingDetector {
    fn detect_batch(&self, crops: &[RgbImage]) -> Result<Vec<Vec<Detection>>, CvError> {
        *self.crops.lock() += crops.len();
        {
            let mut most = self.most_crops.lock();
            *most = (*most).max(crops.len());
        }
        *self.last_call.lock() = Some(Timestamp::now());
        if crops
            .iter()
            .any(|c| c.pixels().any(|p| p.0.iter().all(|v| *v > 220)))
        {
            *self.saw_bright.lock() = true;
        }
        let mut found = BrightPersonDetector.detect_batch(crops)?;
        if let Some(label) = self.label {
            for detection in found.iter_mut().flatten() {
                detection.label = label.into();
            }
        }
        Ok(found)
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
    measured: CameraSnapshot,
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
    analyse_full(
        units,
        Setup {
            faces,
            motion,
            masks,
            ..Setup::default()
        },
    )
    .await
}

/// Everything a test may vary about one analyzer.
struct Setup {
    faces: bool,
    motion: AnalysisMotion,
    masks: Vec<MaskConfig>,
    zones: Vec<ZoneConfig>,
    regions: MotionRegionConfig,
    review_gap: Duration,
    tracker: TrackerConfig,
    camera: CameraId,
    sink: Arc<MemorySink>,
    /// Pause after each access unit, so its inference completes first.
    pace: Duration,
    /// A longer pause after the access unit at this index.
    pause_after: Option<(usize, Duration)>,
    stills: Option<Arc<dyn StillStore>>,
    detector: Arc<CountingDetector>,
    /// Finds one small face on everybody unless given.
    face_detector: Option<Arc<dyn FaceDetector>>,
    plates: Option<PlateStack>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            faces: false,
            motion: AnalysisMotion::Luma,
            masks: Vec::new(),
            zones: Vec::new(),
            // Regions from the second frame on: the streams are about a
            // second long, all of it calibration by default.
            regions: MotionRegionConfig {
                calibration: Duration::ZERO,
                min_frames: 1,
                ..MotionRegionConfig::default()
            },
            review_gap: Duration::from_secs(30),
            tracker: TrackerConfig::default(),
            camera: CameraId::new(),
            sink: Arc::new(MemorySink::default()),
            pace: Duration::from_millis(30),
            pause_after: None,
            stills: None,
            detector: Arc::new(CountingDetector::default()),
            face_detector: None,
            plates: None,
        }
    }
}

/// Run one analyzer set up as `setup` over `units` to completion.
async fn analyse_full(units: Vec<AnalysisAccessUnit>, setup: Setup) -> Rig {
    let Setup {
        faces,
        motion,
        masks,
        zones,
        regions,
        review_gap,
        tracker,
        camera,
        sink,
        pace,
        pause_after,
        stills,
        detector,
        face_detector,
        plates,
    } = setup;
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(256));
    let matcher = Arc::new(AlwaysMatcher::default());
    let face_detector = face_detector.unwrap_or_else(|| {
        Arc::new(StubFaceDetector {
            faces: vec![FaceDetection {
                bbox: BoundingBox {
                    xmin: 1.0,
                    ymin: 1.0,
                    xmax: 10.0,
                    ymax: 10.0,
                },
                confidence: 0.9,
                landmarks: Some([[2.0, 2.0], [8.0, 2.0], [5.0, 5.0], [3.0, 8.0], [7.0, 8.0]]),
            }],
        })
    });
    let scheduler = Arc::new(
        InferenceScheduler::start(detector.clone(), InferenceSchedulerConfig::default()).unwrap(),
    );
    let outputs = AnalysisOutputs {
        sink: sink.clone(),
        reviews: sink.clone(),
        gallery: Arc::new(OnePersonGallery),
        event_bus: bus.clone(),
        clock: WallClock::shared(),
        cursors: None,
        deferred: None,
        stills,
    };
    let config = CameraAnalyzerConfig {
        analysis_fps: 100.0,
        shedding: SheddingConfig::default(),
        regions,
        tracker,
        event_debounce: Duration::from_secs(10),
        faces: faces.then(|| FaceStack {
            detector: face_detector,
            embedder: Arc::new(StubFaceEmbedder::zeros(4)),
            matcher: matcher.clone(),
            // The person is 24 pixels tall.
            rules: FaceRules {
                min_size: 5.0,
                min_sharpness: 0.0,
                min_confidence: 0.5,
                match_frames: 1,
            },
            memory: None,
        }),
        plates,
        decode_failure_threshold: 3,
        motion,
        masks,
        zones,
        review_gap,
    };
    let health = HealthRegistry::new(bus.clone());
    let stats = CameraStats::new();
    let analyzer = CameraAnalyzer::new(camera, config, scheduler, outputs, &health)
        .with_meter(stats.track(camera));
    let (tx, mut rx) = mpsc::channel(units.len().max(1));
    let task = tokio::spawn(async move { analyzer.run(&mut rx, CancellationToken::new()).await });
    // Pace the feed so every inference completes before the next frame.
    for (i, unit) in units.into_iter().enumerate() {
        tx.send(unit).await.unwrap();
        tokio::time::sleep(pace).await;
        if let Some((at, pause)) = pause_after
            && at == i
        {
            tokio::time::sleep(pause).await;
        }
    }
    drop(tx);
    task.await.unwrap();
    Rig {
        sink,
        bus,
        matcher,
        detector,
        measured: stats.snapshot(camera).unwrap(),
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

/// The meter hears of every decode, measured from the access unit's
/// arrival, and of inference only when some ran (adr/0067).
#[tokio::test]
async fn the_meter_reads_decoder_lag_and_inference_latency() {
    let behind = Duration::from_secs(5);
    let arrived_earlier = |stream| {
        let mut units = units(stream);
        for unit in &mut units {
            unit.received_at = unit.received_at.checked_sub(behind).unwrap();
        }
        units
    };
    let walking = moving_square_stream(320, 192, 6, 24, |i| (i > 0).then(|| (20 + i * 3, 80)));
    let measured = analyse(arrived_earlier(walking), false).await.measured;
    let lag = measured.decoder_lag.unwrap();
    assert!(lag.mean >= behind, "{lag:?}");
    assert!(lag.p95 >= lag.mean, "{lag:?}");
    let inference = measured.inference_latency.unwrap();
    assert!(inference.p95 > Duration::ZERO && inference.p95 < behind);

    let still = moving_square_stream(320, 192, 6, 24, |_| None);
    let measured = analyse(arrived_earlier(still), false).await.measured;
    assert!(measured.decoder_lag.is_some());
    assert_eq!(measured.inference_latency, None, "nothing was inferred");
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

/// With the default tuning, a person who walks in once the background is
/// calibrated is reported.
#[tokio::test]
async fn a_person_is_reported_after_the_default_calibration() {
    let stream = moving_square_stream(320, 192, 20, 24, |i| (i > 11).then(|| (20 + i * 3, 80)));
    let rig = analyse_full(
        units(stream),
        Setup {
            regions: MotionRegionConfig::default(),
            ..Setup::default()
        },
    )
    .await;
    assert_eq!(rig.sink.detections.lock().len(), 1);
}

/// A light switched on costs no inference and is counted, also when a mask
/// covers more of the frame than the lightswitch share leaves (adr/0058).
#[test]
fn a_brightness_step_is_counted_and_not_inferred() {
    let half = MaskConfig {
        name: "left".into(),
        polygon: vec![[0.0, 0.0], [0.5, 0.0], [0.5, 1.0], [0.0, 1.0]],
    };
    for masks in [Vec::new(), vec![half]] {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let rig = metrics::with_local_recorder(&recorder, || {
            // A white square over the whole frame from the fourth on.
            let stream = moving_square_stream(320, 192, 8, 320, |i| (i > 3).then_some((0, 0)));
            runtime.block_on(analyse_masked(
                units(stream),
                false,
                AnalysisMotion::Luma,
                masks,
            ))
        });
        assert_eq!(*rig.detector.crops.lock(), 0);
        let resets: Vec<_> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == "falcon_vision_motion_lightswitch_resets_total")
            .map(|(.., value)| value)
            .collect();
        assert_eq!(resets, [metrics_util::debugging::DebugValue::Counter(1)]);
    }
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
        source.motion(*active, jiff::Timestamp::now());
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
    sink.motion(true, jiff::Timestamp::now());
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

/// adr/0047: with the whole frame inferred, a person under a mask never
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

/// adr/0047: motion inside a mask is no motion, so it costs no inference;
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

fn zone(name: &str, polygon: &[[f64; 2]]) -> ZoneConfig {
    ZoneConfig {
        name: name.into(),
        polygon: polygon.to_vec(),
        ..ZoneConfig::default()
    }
}

const WHOLE_FRAME: [[f64; 2]; 4] = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
const TOP_STRIP: [[f64; 2]; 4] = [[0.0, 0.0], [1.0, 0.0], [1.0, 0.3], [0.0, 0.3]];

/// Run the moving person past a camera with `zones`; return its review
/// items and detections.
async fn review_person(zones: Vec<ZoneConfig>) -> (Vec<ReviewItemRow>, Vec<DetectionEventRow>) {
    let rig = analyse_full(
        moving_person(),
        Setup {
            zones,
            ..Setup::default()
        },
    )
    .await;
    let reviews = rig.sink.reviews.lock().clone();
    let detections = rig.sink.detections.lock().clone();
    (reviews, detections)
}

/// adr/0047: a person crossing a zoneless camera is one review item, an
/// alert, closed when analysis stops, and its detection names it.
#[tokio::test]
async fn a_tracked_person_is_one_review_item() {
    let (reviews, detections) = review_person(Vec::new()).await;
    assert_eq!(reviews.len(), 1, "{reviews:?}");
    let item = &reviews[0];
    assert_eq!(item.severity, ReviewSeverity::Alert, "no zones: alert");
    assert_eq!(item.labels, vec!["person".to_string()]);
    assert!(item.zones.is_empty());
    let ended = item.ended_at.expect("closed when analysis stopped");
    assert!(ended >= item.started_at);
    assert_eq!(detections.len(), 1);
    assert_eq!(detections[0].review_item_id, Some(item.id));
}

/// adr/0047: with zones, the item is an alert only when the person counts
/// in one: standing in it, with a label it counts, after its wait.
#[tokio::test]
async fn zone_filters_decide_the_review_severity() {
    let cases = [
        (zone("yard", &WHOLE_FRAME), ReviewSeverity::Alert),
        (zone("sky", &TOP_STRIP), ReviewSeverity::Detection),
        (
            ZoneConfig {
                objects: vec!["car".into()],
                ..zone("drive", &WHOLE_FRAME)
            },
            ReviewSeverity::Detection,
        ),
        (
            ZoneConfig {
                min_area: 0.5,
                ..zone("big", &WHOLE_FRAME)
            },
            ReviewSeverity::Detection,
        ),
        (
            ZoneConfig {
                loitering_seconds: 60.0,
                ..zone("linger", &WHOLE_FRAME)
            },
            ReviewSeverity::Detection,
        ),
    ];
    for (zone, expected) in cases {
        let name = zone.name.clone();
        let (reviews, _) = review_person(vec![zone]).await;
        assert_eq!(reviews.len(), 1, "{name}: {reviews:?}");
        assert_eq!(reviews[0].severity, expected, "{name}");
        let zones = if expected == ReviewSeverity::Alert {
            vec![name.clone()]
        } else {
            Vec::new()
        };
        assert_eq!(reviews[0].zones, zones, "{name}");
    }
}

/// adr/0047: an item closes once nothing has been seen for the review gap,
/// and the same person seen again after it starts a new item.
#[tokio::test]
async fn a_quiet_gap_closes_the_item_and_a_new_sighting_opens_another() {
    let sink = Arc::new(MemorySink::default());
    let _ = analyse_full(
        moving_person(),
        Setup {
            review_gap: Duration::from_millis(100),
            pause_after: Some((6, Duration::from_millis(1500))),
            sink: sink.clone(),
            ..Setup::default()
        },
    )
    .await;
    let reviews = sink.reviews.lock().clone();
    assert_eq!(reviews.len(), 2, "{reviews:?}");
    assert!(reviews.iter().all(|r| r.ended_at.is_some()));
    assert!(reviews[0].ended_at.unwrap() < reviews[1].started_at);
}

/// Who stops moving is background, no longer motion, half a second later.
fn absorbing_soon() -> MotionRegionConfig {
    MotionRegionConfig {
        static_time: Duration::from_millis(500),
        ..Setup::default().regions
    }
}

/// adr/0059: someone who walks in and then stays put is still looked at now
/// and then, stays one track, and does not hold the review item open.
#[tokio::test]
async fn rechecking_a_stationary_person_does_not_hold_the_item_open() {
    let gap = Duration::from_millis(600);
    let stream = moving_square_stream(320, 192, 80, 24, |i| {
        (i > 0).then(|| (20 + i.min(8) * 8, 80))
    });
    let rig = analyse_full(
        units(stream),
        Setup {
            review_gap: gap,
            regions: absorbing_soon(),
            tracker: TrackerConfig {
                stationary_hits: 3,
                recheck_frames: 4,
                ..TrackerConfig::default()
            },
            ..Setup::default()
        },
    )
    .await;
    let reviews = rig.sink.reviews.lock().clone();
    assert_eq!(reviews.len(), 1, "{reviews:?}");
    let ended = reviews[0].ended_at.unwrap();
    let last_look = rig.detector.last_call.lock().unwrap();
    assert!(
        last_look > ended + gap,
        "re-checked at {last_look}, after the item ended at {ended}"
    );
    assert_eq!(rig.sink.detections.lock().len(), 1);
}

/// adr/0047: someone who stays put in a loitering zone counts in it once the
/// wait is over, with nothing moving. That reaches the open item, or opens
/// one when the last has closed, once: re-checks do not hold it open.
#[tokio::test]
async fn a_still_person_who_loiters_raises_an_alert() {
    use ReviewSeverity::{Alert, Detection};
    let long = Duration::from_secs(30);
    let short = Duration::from_millis(600);
    for (gap, expected) in [(long, vec![Alert]), (short, vec![Detection, Alert])] {
        let stream = moving_square_stream(320, 192, 100, 24, |i| {
            (i > 0).then(|| (20 + i.min(8) * 8, 80))
        });
        let rig = analyse_full(
            units(stream),
            Setup {
                review_gap: gap,
                zones: vec![ZoneConfig {
                    loitering_seconds: 5.0,
                    ..zone("yard", &WHOLE_FRAME)
                }],
                regions: absorbing_soon(),
                tracker: TrackerConfig {
                    stationary_hits: 3,
                    recheck_frames: 4,
                    ..TrackerConfig::default()
                },
                ..Setup::default()
            },
        )
        .await;
        let reviews = rig.sink.reviews.lock().clone();
        let severities: Vec<_> = reviews.iter().map(|r| r.severity).collect();
        assert_eq!(severities, expected, "gap {gap:?}: {reviews:?}");
        let alert = reviews.last().unwrap();
        assert_eq!(alert.zones, vec!["yard".to_string()]);
        let last_look = rig.detector.last_call.lock().unwrap();
        assert!(
            last_look > alert.ended_at.unwrap() + Duration::from_millis(300),
            "re-checked at {last_look}, after the alert's last sighting"
        );
    }
}

/// A one-frame detection never becomes an event: it is looked for again,
/// with no motion needed, and dropped when it is not there.
#[tokio::test]
async fn a_one_frame_detection_is_no_event() {
    let stream = moving_square_stream(320, 192, 12, 24, |i| (i == 4).then_some((140, 80)));
    let rig = analyse(units(stream), false).await;
    assert!(*rig.detector.saw_bright.lock(), "it was detected");
    assert!(rig.sink.detections.lock().is_empty());
    assert!(rig.sink.reviews.lock().is_empty());
}

/// Motion and tracked objects at both ends of the frame want two regions;
/// no frame is inferred on more than the camera's cap.
#[tokio::test]
async fn regions_per_frame_stay_within_the_cap() {
    let jumping = || {
        units(moving_square_stream(320, 192, 16, 24, |i| {
            Some((if i % 2 == 0 { 8 } else { 280 }, 80))
        }))
    };
    for (max_regions, expected) in [(3, 2), (1, 1)] {
        let rig = analyse_full(
            jumping(),
            Setup {
                regions: MotionRegionConfig {
                    max_regions,
                    ..Setup::default().regions
                },
                ..Setup::default()
            },
        )
        .await;
        assert_eq!(*rig.detector.most_crops.lock(), expected);
    }
}

/// A failed review write is retried, so the item still lands, closed.
#[tokio::test]
async fn a_failed_review_write_is_retried() {
    let sink = Arc::new(MemorySink::default());
    *sink.failing_review_writes.lock() = 1;
    let _ = analyse_full(
        moving_person(),
        Setup {
            sink: sink.clone(),
            ..Setup::default()
        },
    )
    .await;
    let reviews = sink.reviews.lock().clone();
    assert_eq!(reviews.len(), 1);
    assert!(reviews[0].ended_at.is_some());
    assert_eq!(*sink.failing_review_writes.lock(), 0);
}

/// An item a previous analyzer of this camera left open (its closing write
/// lost to a crash or a failed write at stop) is closed when the camera's
/// analysis starts; another camera's open item and the item this analyzer
/// opens are left to their own analyzers.
#[tokio::test]
async fn a_leftover_open_item_is_closed_when_analysis_starts() {
    let sink = Arc::new(MemorySink::default());
    let camera = CameraId::new();
    let leftover = |camera_id| ReviewItemRow {
        id: ReviewItemId::new(),
        camera_id,
        severity: ReviewSeverity::Alert,
        started_at: Timestamp::now(),
        ended_at: None,
        labels: vec!["person".into()],
        label_scores: std::collections::BTreeMap::new(),
        zones: Vec::new(),
        recording_id: None,
        segment_id: None,
        acknowledged_at: None,
        bookmarked_at: None,
        false_positive_at: None,
    };
    let (mine, theirs) = (leftover(camera), leftover(CameraId::new()));
    sink.reviews.lock().extend([mine.clone(), theirs.clone()]);
    let _ = analyse_full(
        moving_person(),
        Setup {
            camera,
            sink: sink.clone(),
            ..Setup::default()
        },
    )
    .await;
    let reviews = sink.reviews.lock().clone();
    let ended = |id| reviews.iter().find(|r| r.id == id).unwrap().ended_at;
    assert_eq!(ended(mine.id), Some(mine.started_at));
    assert_eq!(ended(theirs.id), None);
    assert_eq!(reviews.len(), 3, "{reviews:?}");
    assert!(
        sink.review_sweeps
            .lock()
            .iter()
            .all(|(c, _)| *c == Some(camera))
    );
}

/// After a failed review write (one that may have been dropped past the
/// retry cap), the camera's leftover open items are closed once writes
/// recover, keeping only the item still open: a sweep follows the
/// recovery, not just the start.
#[tokio::test]
async fn a_failed_review_write_is_followed_by_a_sweep_once_writes_recover() {
    let quiet = Arc::new(MemorySink::default());
    let _ = analyse_full(
        moving_person(),
        Setup {
            sink: quiet.clone(),
            ..Setup::default()
        },
    )
    .await;
    assert_eq!(quiet.review_sweeps.lock().len(), 1, "one sweep at start");

    let camera = CameraId::new();
    let failing = Arc::new(MemorySink::default());
    *failing.failing_review_writes.lock() = 1;
    let _ = analyse_full(
        moving_person(),
        Setup {
            camera,
            sink: failing.clone(),
            ..Setup::default()
        },
    )
    .await;
    let sweeps = failing.review_sweeps.lock().clone();
    assert_eq!(
        sweeps.len(),
        2,
        "a second sweep after the failure: {sweeps:?}"
    );
    let reviews = failing.reviews.lock().clone();
    assert_eq!(reviews.len(), 1);
    assert!(reviews[0].ended_at.is_some());
    assert_eq!(
        sweeps[1],
        (Some(camera), Some(reviews[0].id)),
        "the recovery sweep is scoped to this camera and spares its open item"
    );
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
    let sightings = rig.sink.sightings.lock().clone();
    assert_eq!(
        sightings.iter().map(|s| s.label).collect::<Vec<_>>(),
        [FaceLabel::CantTell, FaceLabel::Known],
        "the face is recorded before it is recognised"
    );
    assert_eq!(sightings[0].id, sightings[1].id);
    let faces = rig.sink.faces.lock().clone();
    assert_eq!(faces.len(), 1);
    let detections = rig.sink.detections.lock().clone();
    assert!(faces[0].review_item_id.is_some());
    assert_eq!(
        faces[0].review_item_id, detections[0].review_item_id,
        "a face joins the item its person is in"
    );
    let _ = rig.bus;
}

/// A face detector that answers only once analysis went on without it.
struct SlowFaceDetector {
    objects: Arc<CountingDetector>,
    /// Whether it did, for each call.
    went_on: Mutex<Vec<bool>>,
}

#[async_trait]
impl FaceDetector for SlowFaceDetector {
    async fn detect_faces(&self, _: image::DynamicImage) -> Result<Vec<FaceDetection>, CvError> {
        let before = *self.objects.crops.lock();
        let went_on = tokio::time::timeout(Duration::from_secs(10), async {
            while *self.objects.crops.lock() < before + 5 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .is_ok();
        self.went_on.lock().push(went_on);
        Ok(Vec::new())
    }
    fn name(&self) -> &'static str {
        "slow"
    }
}

/// adr/0074: recognition never holds detection up. While the face models are
/// busy with one frame, the frames after it are still searched for objects.
#[tokio::test]
async fn objects_are_detected_while_the_face_models_are_busy() {
    let objects = Arc::new(CountingDetector::default());
    let slow = Arc::new(SlowFaceDetector {
        objects: objects.clone(),
        went_on: Mutex::default(),
    });
    let stream = moving_square_stream(320, 192, 16, 24, |i| (i > 0).then(|| (20 + i * 3, 80)));
    let rig = analyse_full(
        units(stream),
        Setup {
            faces: true,
            detector: objects,
            face_detector: Some(slow.clone()),
            ..Setup::default()
        },
    )
    .await;
    assert_eq!(slow.went_on.lock().first(), Some(&true));
    assert_eq!(rig.sink.detections.lock().len(), 1);
    assert!(rig.sink.sightings.lock().is_empty(), "no face was found");
}

/// adr/0080: a tracked vehicle has its plate read, and it joins the
/// vehicle's review item; a person is never looked at.
#[tokio::test]
async fn a_tracked_vehicle_has_its_plate_read() {
    for (label, plates) in [("car", 1), ("person", 0)] {
        let mut reader = MockPlateReader::new();
        reader.expect_name().return_const("mock");
        reader.expect_read_plate().returning(|vehicle| {
            Ok(Some(PlateRead {
                bbox: BoundingBox {
                    xmin: 0.0,
                    ymin: 0.0,
                    xmax: vehicle.width() as f32,
                    ymax: 4.0,
                },
                text: "AB12CDE".into(),
                confidence: 0.95,
            }))
        });
        let rules = PlateRules {
            min_confidence: 0.9,
            match_frames: 2,
        };
        let stream = moving_square_stream(320, 192, 16, 24, |i| (i > 0).then(|| (20 + i * 3, 80)));
        let rig = analyse_full(
            units(stream),
            Setup {
                detector: Arc::new(CountingDetector {
                    label: Some(label),
                    ..CountingDetector::default()
                }),
                plates: Some(PlateStack::new(Arc::new(reader), rules)),
                ..Setup::default()
            },
        )
        .await;
        let item = rig.sink.reviews.lock()[0].id;
        let rows = rig.sink.detections.lock();
        let read: Vec<_> = rows.iter().filter(|r| r.plate.is_some()).collect();
        assert_eq!(read.len(), plates, "{label}");
        assert!(read.iter().all(|r| r.review_item_id == Some(item)));
        assert_eq!(
            rows.len(),
            plates + 1,
            "the {label} itself is still reported"
        );
    }
}

/// The published envelope carries the persisted row's identity.
#[tokio::test]
async fn detection_events_are_published_with_the_row_id() {
    let sink = Arc::new(MemorySink::default());
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    let mut events = bus.subscribe();
    let outputs = AnalysisOutputs {
        sink: sink.clone(),
        reviews: sink.clone(),
        gallery: Arc::new(OnePersonGallery),
        event_bus: bus.clone(),
        clock: WallClock::shared(),
        cursors: None,
        deferred: None,
        stills: None,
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
    let item = ReviewItemId::new();
    assert!(
        emitter
            .track_confirmed(&outputs, &track, Some(item))
            .await
            .unwrap()
    );
    // Debounced: a second car within the window is not reported.
    assert!(
        !emitter
            .track_confirmed(&outputs, &track, Some(item))
            .await
            .unwrap()
    );
    let event = events.next().await.unwrap();
    assert_eq!(event.id, sink.detections.lock()[0].id);
    assert_eq!(sink.detections.lock()[0].review_item_id, Some(item));
    assert!(matches!(
        event.payload,
        EventPayload::DetectionEvent(d) if d.review_item_id == Some(item)
    ));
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

/// Finds nothing, taking `delay` over it, and notes when it was called.
#[derive(Default)]
struct SlowDetector {
    delay: Mutex<Duration>,
    calls: Mutex<Vec<Instant>>,
}

impl BatchDetector for SlowDetector {
    fn detect_batch(&self, crops: &[RgbImage]) -> Result<Vec<Vec<Detection>>, CvError> {
        self.calls.lock().push(Instant::now());
        let delay = *self.delay.lock();
        std::thread::sleep(delay);
        Ok(vec![Vec::new(); crops.len()])
    }
    fn input_size(&self) -> u32 {
        160
    }
    fn name(&self) -> &'static str {
        "slow"
    }
}

/// Every value each gauge was set to and each histogram was given, in
/// order.
#[derive(Default)]
struct SeriesRecorder(Mutex<HashMap<String, Arc<Series>>>);

#[derive(Default)]
struct Series(Mutex<Vec<f64>>);

impl metrics::GaugeFn for Series {
    fn increment(&self, _value: f64) {}
    fn decrement(&self, _value: f64) {}
    fn set(&self, value: f64) {
        self.0.lock().push(value);
    }
}

impl metrics::HistogramFn for Series {
    fn record(&self, value: f64) {
        self.0.lock().push(value);
    }
}

impl SeriesRecorder {
    fn series(&self, name: &str) -> Arc<Series> {
        self.0.lock().entry(name.to_string()).or_default().clone()
    }

    fn values(&self, name: &str) -> Vec<f64> {
        self.series(name).0.lock().clone()
    }

    fn rates(&self) -> Vec<f64> {
        self.values("falcon_vision_analysis_fps")
    }

    fn rate(&self) -> Option<f64> {
        self.rates().last().copied()
    }

    fn steps(&self) -> Option<f64> {
        let steps = self.values("falcon_vision_analysis_shed_steps");
        steps.last().copied()
    }
}

impl metrics::Recorder for SeriesRecorder {
    fn describe_counter(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn describe_gauge(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn describe_histogram(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn register_counter(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Counter {
        metrics::Counter::noop()
    }
    fn register_gauge(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
        metrics::Gauge::from_arc(self.series(key.name()))
    }
    fn register_histogram(
        &self,
        key: &metrics::Key,
        _: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        metrics::Histogram::from_arc(self.series(key.name()))
    }
}

/// The wall clock until it is broken, and a panic in whoever reads it after.
#[derive(Default)]
struct BreakableClock {
    broken: AtomicBool,
}

#[async_trait]
impl Clock for BreakableClock {
    fn now(&self) -> Timestamp {
        assert!(!self.broken.load(Ordering::Relaxed), "the clock is broken");
        Timestamp::now()
    }
    async fn sleep(&self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

/// A camera at 50 fps whose device always reports motion, so every sampled
/// frame is inferred: at 16 fps, or as few as 2 while results are over
/// 200 ms late.
struct LiveCamera {
    camera: CameraId,
    clock: Arc<BreakableClock>,
    detector: Arc<SlowDetector>,
    signal: Arc<HealthSignal>,
    meter: Arc<CameraMeter>,
    metrics: Arc<SeriesRecorder>,
    feed: AnalysisFeed,
    /// What the stream is said to be coded in.
    codec: KeyframeCodec,
    keyframe: Bytes,
    started: Instant,
    cancel: CancellationToken,
    analyzer: tokio::task::JoinHandle<()>,
}

impl LiveCamera {
    fn start(metrics: Arc<SeriesRecorder>, delay: Duration) -> Self {
        let camera = CameraId::new();
        Self::analyse(camera, CameraStats::new().track(camera), metrics, delay)
    }

    /// Another analyzer of this camera, with a detector that is not slow.
    fn replacement(&self) -> Self {
        let (meter, metrics) = (self.meter.clone(), self.metrics.clone());
        Self::analyse(self.camera, meter, metrics, Duration::ZERO)
    }

    fn analyse(
        camera: CameraId,
        meter: Arc<CameraMeter>,
        metrics: Arc<SeriesRecorder>,
        delay: Duration,
    ) -> Self {
        let clock = Arc::new(BreakableClock::default());
        let detector = Arc::new(SlowDetector::default());
        *detector.delay.lock() = delay;
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(256));
        let sink = Arc::new(MemorySink::default());
        let health = HealthRegistry::new(bus.clone());
        let config = CameraAnalyzerConfig {
            analysis_fps: 16.0,
            shedding: SheddingConfig {
                min_fps: 2.0,
                lag_threshold: Duration::from_millis(200),
                window: Duration::from_millis(500),
                shed_windows: 2,
                restore_windows: 2,
                max_restore_windows: 16,
            },
            regions: MotionRegionConfig::default(),
            tracker: TrackerConfig::default(),
            event_debounce: Duration::from_secs(10),
            faces: None,
            plates: None,
            decode_failure_threshold: 3,
            motion: AnalysisMotion::Onvif(device_after(&[true], None)),
            masks: Vec::new(),
            zones: Vec::new(),
            review_gap: Duration::from_secs(30),
        };
        let analyzer = CameraAnalyzer::new(
            camera,
            config,
            Arc::new(
                InferenceScheduler::start(detector.clone(), InferenceSchedulerConfig::default())
                    .unwrap(),
            ),
            AnalysisOutputs {
                sink: sink.clone(),
                reviews: sink,
                gallery: Arc::new(OnePersonGallery),
                event_bus: bus,
                clock: clock.clone(),
                cursors: None,
                deferred: None,
                stills: None,
            },
            &health,
        )
        .with_meter(meter.clone());
        let (feed, mut rx) = AnalysisFeed::channel(camera, 64);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        Self {
            camera,
            clock,
            detector,
            signal: health.component(format!("cv:camera:{camera}")),
            meter,
            metrics,
            feed,
            codec: KeyframeCodec::H264,
            keyframe: Bytes::from(moving_square_stream(160, 160, 1, 24, |_| None).remove(0)),
            started: Instant::now(),
            cancel,
            analyzer: tokio::spawn(async move { analyzer.run(&mut rx, stop).await }),
        }
    }

    /// The rate and shed steps the camera's meter reads.
    fn metered(&self) -> Option<(f32, u32)> {
        let rate = self.meter.snapshot().analysis_rate;
        rate.map(|r| (r.fps, r.shed_steps))
    }

    /// Stream until `done`.
    async fn stream_until(&mut self, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "rates: {:?}",
                self.metrics.rates()
            );
            self.feed.push(AnalysisAccessUnit {
                codec: self.codec,
                payload: self.keyframe.clone(),
                pts: self.started.elapsed(),
                keyframe: true,
                received_at: Timestamp::now(),
            });
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Stream until the detector has been called `calls` times more, and
    /// the median time between those calls.
    async fn median_call_gap(&mut self, calls: usize) -> Duration {
        let from = self.detector.calls.lock().len();
        self.stream_until(|c| c.detector.calls.lock().len() > from + calls)
            .await;
        let calls = self.detector.calls.lock()[from..].to_vec();
        let mut gaps: Vec<_> = calls.windows(2).map(|w| w[1] - w[0]).collect();
        gaps.sort_unstable();
        gaps[gaps.len() / 2]
    }

    async fn stop(&mut self) {
        self.cancel.cancel();
        (&mut self.analyzer).await.unwrap();
    }

    /// Make the analyzer panic, and wait until it has unwound.
    async fn crash(&mut self) {
        self.clock.broken.store(true, Ordering::Relaxed);
        let ended = (&mut self.analyzer).await.unwrap_err();
        assert!(ended.is_panic(), "{ended}");
    }

    /// The meter and both gauges read as they do while nothing is analysed.
    fn assert_no_rate(&self) {
        assert_eq!(self.metered(), None);
        assert_eq!(self.metrics.rate(), Some(0.0));
        assert_eq!(self.metrics.steps(), Some(0.0));
    }
}

/// Run `test` over a [`LiveCamera`] whose detector takes `delay`.
fn with_live_camera(delay: Duration, test: impl AsyncFnOnce(LiveCamera)) {
    let recorder = Arc::new(SeriesRecorder::default());
    // One thread, so the recorder local to it sees the analyzer's metrics.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    metrics::with_local_recorder(&*recorder, || {
        runtime.block_on(async { test(LiveCamera::start(recorder.clone(), delay)).await });
    });
}

/// adr/0062: a detector that stays slow has the camera's rate stepped down
/// to the floor, which reaches the detector, with lag bounded throughout;
/// once it is fast again the configured rate comes back.
#[test]
fn a_slow_detector_sheds_the_rate_until_it_recovers() {
    let delay = Duration::from_millis(400);
    with_live_camera(delay, async |mut camera| {
        camera.stream_until(|c| c.metrics.rate() == Some(2.0)).await;
        assert_eq!(camera.metrics.rates(), [16.0, 8.0, 4.0, 2.0]);
        assert_eq!(camera.metrics.steps(), Some(3.0));
        assert_eq!(camera.metered(), Some((2.0, 3)));
        assert!(camera.signal.is_degraded());
        // At 2 fps the 400 ms detector is asked every 500 ms, not at once.
        let gap = camera.median_call_gap(5).await;
        assert!(gap >= Duration::from_millis(450), "called every {gap:?}");
        assert_eq!(camera.metrics.rate(), Some(2.0), "the floor is held");

        // Seconds of 16 fps through a detector that manages 2.5: a queue
        // would have put the last results seconds behind.
        let mut lags = camera.metrics.values("falcon_vision_analysis_lag_seconds");
        lags.sort_unstable_by(f64::total_cmp);
        let p95 = lags[(lags.len() * 95).div_ceil(100) - 1];
        assert!(p95 >= delay.as_secs_f64(), "{lags:?}");
        assert!(p95 < 3.0 * delay.as_secs_f64(), "{lags:?}");

        *camera.detector.delay.lock() = Duration::ZERO;
        camera
            .stream_until(|c| c.metrics.rate() == Some(16.0))
            .await;
        assert_eq!(camera.metrics.steps(), Some(0.0));
        assert_eq!(camera.metered(), Some((16.0, 0)));
        assert!(!camera.signal.is_degraded());
        let gap = camera.median_call_gap(20).await;
        assert!(gap < Duration::from_millis(200), "called every {gap:?}");
        camera.stop().await;
    });
}

/// An analyzer stopped while shedding, as a settings change stops it, does
/// not leave the camera degraded or a rate on the metric.
#[test]
fn stopping_while_shed_leaves_nothing_behind() {
    with_live_camera(Duration::from_millis(400), async |mut camera| {
        camera.stream_until(|c| c.metrics.steps() > Some(0.0)).await;
        assert!(camera.signal.is_degraded());
        camera.stop().await;
        assert!(!camera.signal.is_degraded());
        assert_eq!(camera.metered(), None);
        assert_eq!(camera.metrics.rate(), Some(0.0));
        assert_eq!(camera.metrics.steps(), Some(0.0));
    });
}

/// #127: an analyzer that panics while shedding leaves no rate to be read
/// until supervision has made the next one.
#[test]
fn a_panicked_analyzer_leaves_no_rate() {
    with_live_camera(Duration::from_millis(400), async |mut camera| {
        camera.stream_until(|c| c.metrics.steps() > Some(0.0)).await;
        assert!(camera.metered().is_some());
        camera.crash().await;
        camera.assert_no_rate();
    });
}

/// #127: nor does one whose task is dropped where it stands.
#[test]
fn an_aborted_analyzer_leaves_no_rate() {
    with_live_camera(Duration::from_millis(400), async |mut camera| {
        camera.stream_until(|c| c.metrics.steps() > Some(0.0)).await;
        camera.analyzer.abort();
        assert!((&mut camera.analyzer).await.unwrap_err().is_cancelled());
        camera.assert_no_rate();
    });
}

/// An analyzer that outlived its chain's drain deadline may end, in any way,
/// after its replacement started: the rate read is still the replacement's.
#[test]
fn an_analyzer_that_ends_late_keeps_its_replacements_rate() {
    for crashes in [false, true] {
        with_live_camera(Duration::from_millis(400), async |mut old| {
            old.stream_until(|c| c.metrics.steps() > Some(0.0)).await;
            let mut new = old.replacement();
            new.stream_until(|c| c.metered() == Some((16.0, 0))).await;
            if crashes {
                old.crash().await;
            } else {
                old.stop().await;
            }
            assert_eq!(new.metered(), Some((16.0, 0)), "crashes: {crashes}");
            assert_eq!(new.metrics.rate(), Some(16.0), "crashes: {crashes}");
            assert_eq!(new.metrics.steps(), Some(0.0), "crashes: {crashes}");
            new.stop().await;
            new.assert_no_rate();
        });
    }
}

/// A camera whose stream analysis cannot decode is not analysed, so it has
/// no rate, though its analyzer runs.
#[test]
fn a_camera_excluded_for_its_codec_has_no_rate() {
    with_live_camera(Duration::ZERO, async |mut camera| {
        camera.codec = KeyframeCodec::H265;
        camera
            .stream_until(|c| c.signal.is_degraded() && c.metered().is_none())
            .await;
        assert_eq!(camera.metrics.rate(), Some(0.0));
        assert_eq!(camera.metrics.steps(), Some(0.0));
        camera.stop().await;
    });
}

/// A camera excluded while its rate is lowered reads no rate for as long as
/// it is excluded, even as the lowered rate is restored behind it, and reads
/// one again once its stream is H.264.
#[test]
fn an_excluded_camera_has_a_rate_again_once_its_stream_is_h264() {
    with_live_camera(Duration::from_millis(400), async |mut camera| {
        camera.stream_until(|c| c.metrics.steps() > Some(0.0)).await;
        camera.codec = KeyframeCodec::H265;
        camera.stream_until(|c| c.metered().is_none()).await;
        *camera.detector.delay.lock() = Duration::ZERO;

        // A step is restored after two prompt windows of 500 ms.
        let reported = camera.metrics.rates().len();
        let excluded = Instant::now();
        camera
            .stream_until(|_| excluded.elapsed() > Duration::from_millis(2500))
            .await;
        assert_eq!(camera.metered(), None);
        assert_eq!(camera.metrics.rates().len(), reported);
        assert_eq!(camera.metrics.rate(), Some(0.0));

        camera.codec = KeyframeCodec::H264;
        camera
            .stream_until(|c| c.metered() == Some((16.0, 0)))
            .await;
        assert_eq!(camera.metrics.rate(), Some(16.0));
        camera.stop().await;
    });
}
