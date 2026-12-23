//! The CPU-first analysis pipeline end to end, on one camera.
//!
//! ```text
//! cargo run -p falcon-vision --example analysis_pipeline
//! ```
//!
//! A camera's substream reaches its [`CameraAnalyzer`] as H.264 access
//! units (`adr/0011-cpu-only-analysis.pkl`). The analyzer decodes every
//! one with a persistent decoder, samples at `analysis_fps`, finds motion on
//! the Y plane, and sends only the regions around that motion and around
//! the objects it already tracks to the one [`InferenceScheduler`] that
//! every camera shares. A tracker turns per-frame detections into tracks,
//! and a track becomes **one** detection event once enough frames agree on
//! it (adr/0059), not one per frame.
//!
//! The tracked objects are grouped into one **review item** (adr/0038). The
//! camera's `porch` zone counts only people standing in the lower half of
//! the frame, so the item is an alert; drop the zone's `person` label and
//! it stays a detection. A mask over the top-left corner blanks those
//! pixels before motion detection and inference ever see them.
//!
//! The same decoded frames become **stills** (adr/0065): a snapshot of the
//! frame the item opened on, a thumbnail of its best object and a preview
//! sheet for the timeline, with no decode of their own.
//!
//! Here the "camera" is a person-sized white square crossing a still
//! scene, encoded in-process, and the detector is a stand-in that reports a
//! `person` wherever a crop has white pixels, so the example needs no
//! model. Swap in `OrtYoloDetector` and a real substream and nothing else
//! changes.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{
    ActivityBucketRow, AudioEventRow, BroadcastEventBus, CameraId, DetectionEventRow,
    DetectionSink, EventBus, FaceEnrollment, FaceGallery, FaceIdentity, FaceIdentityId,
    FaceMatchRow, FaceSightingRow, HealthRegistry, MaskConfig, PortError, ReviewItemId,
    ReviewItemRow, ReviewSink, StillRow, StillStore, WallClock, ZoneConfig,
};
use falcon_vision::{
    AnalysisAccessUnit, AnalysisOutputs, BatchDetector, BoundingBox, CameraAnalyzer,
    CameraAnalyzerConfig, CvError, Detection, InferenceScheduler, InferenceSchedulerConfig,
    KeyframeCodec, MotionRegionConfig, SheddingConfig, TrackerConfig,
};
use image::RgbImage;
use openh264::OpenH264API;
use openh264::encoder::{Encoder, EncoderConfig};
use openh264::formats::YUVBuffer;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

const WIDTH: usize = 320;
const HEIGHT: usize = 192;
const SIDE: usize = 24;

/// A stand-in detector: a `person` box around a crop's white pixels.
struct WhitePixelDetector;

impl BatchDetector for WhitePixelDetector {
    fn detect_batch(&self, crops: &[RgbImage]) -> Result<Vec<Vec<Detection>>, CvError> {
        Ok(crops
            .iter()
            .map(|crop| {
                let white: Vec<(u32, u32)> = crop
                    .enumerate_pixels()
                    .filter(|(_, _, p)| p.0.iter().all(|c| *c > 220))
                    .map(|(x, y, _)| (x, y))
                    .collect();
                let (Some(x0), Some(y0), Some(x1), Some(y1)) = (
                    white.iter().map(|p| p.0).min(),
                    white.iter().map(|p| p.1).min(),
                    white.iter().map(|p| p.0).max(),
                    white.iter().map(|p| p.1).max(),
                ) else {
                    return Vec::new();
                };
                vec![Detection {
                    label: "person".into(),
                    confidence: 0.9,
                    bbox: BoundingBox {
                        xmin: x0 as f32,
                        ymin: y0 as f32,
                        xmax: (x1 + 1) as f32,
                        ymax: (y1 + 1) as f32,
                    },
                }]
            })
            .collect())
    }
    fn input_size(&self) -> u32 {
        160
    }
    fn name(&self) -> &'static str {
        "white-pixels"
    }
}

/// Where detection rows land: in memory here, the database in falcon.
#[derive(Default)]
struct PrintingSink {
    rows: Mutex<Vec<DetectionEventRow>>,
    reviews: Mutex<Vec<ReviewItemRow>>,
}

#[async_trait]
impl DetectionSink for PrintingSink {
    async fn insert_detection(&self, row: &DetectionEventRow) -> Result<(), PortError> {
        println!(
            "detection event: {} at {:?} (confidence {:.2})",
            row.label, row.bbox, row.confidence
        );
        self.rows.lock().push(row.clone());
        Ok(())
    }
    async fn record_face_match(&self, _row: &FaceMatchRow) -> Result<(), PortError> {
        Ok(())
    }
    async fn record_face_sighting(&self, _row: &FaceSightingRow) -> Result<(), PortError> {
        Ok(())
    }
    async fn insert_sound_event(&self, _row: &AudioEventRow) -> Result<(), PortError> {
        Ok(())
    }
    async fn record_activity(&self, row: &ActivityBucketRow) -> Result<(), PortError> {
        println!(
            "activity from {}: {:.1}% of the frame moved, {:?} active",
            row.started_at,
            row.motion_area * 100.0,
            row.labels
        );
        Ok(())
    }
}

/// Review items are upserted as they open, grow and close (adr/0038).
#[async_trait]
impl ReviewSink for PrintingSink {
    async fn upsert_review_item(&self, row: &ReviewItemRow) -> Result<(), PortError> {
        let state = if row.ended_at.is_some() {
            "closed"
        } else {
            "open"
        };
        println!(
            "review item {state}: {} with {:?} in zones {:?}",
            row.severity.as_str(),
            row.labels,
            row.zones
        );
        self.reviews.lock().retain(|r| r.id != row.id);
        self.reviews.lock().push(row.clone());
        Ok(())
    }

    async fn close_open_review_items(
        &self,
        _camera_id: Option<CameraId>,
        _keep: Option<ReviewItemId>,
    ) -> Result<u64, PortError> {
        Ok(0)
    }
}

/// Stills are sealed and stored beside the footage in falcon (adr/0065).
#[async_trait]
impl StillStore for PrintingSink {
    async fn put(&self, still: &StillRow, jpeg: Bytes) -> Result<(), PortError> {
        println!(
            "{} still: {}x{}, {} bytes, {}",
            still.kind.as_str(),
            still.width,
            still.height,
            jpeg.len(),
            still.label.as_deref().unwrap_or("no object")
        );
        Ok(())
    }
    async fn open(&self, _still: &StillRow) -> Result<Option<Bytes>, PortError> {
        Ok(None)
    }
}

/// No enrolled faces: faces are off in this example.
struct NoFaces;

#[async_trait]
impl FaceGallery for NoFaces {
    async fn list_enrollments(&self) -> Result<Vec<FaceEnrollment>, PortError> {
        Ok(Vec::new())
    }
    async fn get_identity(&self, _id: FaceIdentityId) -> Result<Option<FaceIdentity>, PortError> {
        Ok(None)
    }
}

/// Frames before the person walks in: motion detection spends the first
/// second learning what the scene looks like without anything new in it.
const STILL: usize = 11;

/// `frames` access units of a still, textured scene that a white square
/// crosses from left to right after [`STILL`] of them.
fn substream(frames: usize) -> Result<Vec<Vec<u8>>, Box<dyn std::error::Error>> {
    let config = EncoderConfig::new().skip_frames(false);
    let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config)?;
    let mut units = Vec::with_capacity(frames);
    for i in 0..frames {
        let mut yuv = vec![128u8; WIDTH * HEIGHT * 3 / 2];
        for (row, line) in yuv.chunks_mut(WIDTH).take(HEIGHT).enumerate() {
            for (col, px) in line.iter_mut().enumerate() {
                *px = 60 + ((row / 8 + col / 8) % 2) as u8 * 40;
            }
        }
        if i >= STILL {
            let x = 20 + (i - STILL) * 3;
            for row in yuv.chunks_mut(WIDTH).skip(80).take(SIDE) {
                for px in row.iter_mut().skip(x).take(SIDE) {
                    *px = 235;
                }
            }
        }
        let frame = YUVBuffer::from_vec(yuv, WIDTH, HEIGHT);
        units.push(encoder.encode(&frame)?.to_vec());
    }
    Ok(units)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // One scheduler for the whole process; every camera's analyzer submits
    // its regions to it.
    let scheduler = Arc::new(InferenceScheduler::start(
        Arc::new(WhitePixelDetector),
        InferenceSchedulerConfig::default(),
    )?);
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let sink = Arc::new(PrintingSink::default());
    let outputs = AnalysisOutputs {
        sink: sink.clone(),
        reviews: sink.clone(),
        gallery: Arc::new(NoFaces),
        event_bus: bus.clone(),
        clock: WallClock::shared(),
        cursors: None,
        deferred: None,
        stills: Some(sink.clone()),
    };
    let config = CameraAnalyzerConfig {
        analysis_fps: 10.0,
        // Halve the rate, to 1 fps at least, while results come over a
        // second late (adr/0062).
        shedding: SheddingConfig::default(),
        regions: MotionRegionConfig::default(),
        tracker: TrackerConfig::default(),
        event_debounce: Duration::from_secs(10),
        faces: None,
        max_face_attempts: 0,
        decode_failure_threshold: 3,
        motion: falcon_vision::AnalysisMotion::Luma,
        masks: vec![MaskConfig {
            name: "neighbour".into(),
            polygon: vec![[0.0, 0.0], [0.25, 0.0], [0.25, 0.25], [0.0, 0.25]],
        }],
        zones: vec![ZoneConfig {
            name: "porch".into(),
            polygon: vec![[0.0, 0.5], [1.0, 0.5], [1.0, 1.0], [0.0, 1.0]],
            objects: vec!["person".into()],
            ..ZoneConfig::default()
        }],
        review_gap: Duration::from_secs(30),
    };
    let camera = CameraId::new();
    let analyzer = CameraAnalyzer::new(
        camera,
        config,
        scheduler.clone(),
        outputs,
        &HealthRegistry::new(bus),
    );

    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let task = tokio::spawn(async move { analyzer.run(&mut rx, CancellationToken::new()).await });
    let units = substream(STILL + 12)?;
    println!("feeding {} access units of camera {camera}", units.len());
    for (i, au) in units.into_iter().enumerate() {
        tx.send(AnalysisAccessUnit {
            codec: KeyframeCodec::H264,
            payload: Bytes::from(au),
            pts: Duration::from_millis(i as u64 * 100),
            keyframe: i == 0,
            received_at: jiff::Timestamp::now(),
        })
        .await?;
        // Real streams arrive in real time; pacing lets each inference
        // finish before the next sample, as it would on a quiet pool.
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    drop(tx);
    task.await?;

    let events = sink.rows.lock().len();
    println!("{events} detection event(s) for 12 frames of one person walking");
    let items = sink.reviews.lock().len();
    println!("{items} review item(s), closed when analysis stopped");
    Ok(())
}
