//! The analysis stage: decode the analysis source on the CPU, find motion
//! regions on sampled pictures, encode a JPEG still, and run one inference
//! pass, all with the server's own `falcon-vision` components.

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use falcon_core::CameraId;
use falcon_ingest::{CameraIngest, with_parameter_sets};
use falcon_media::{FrameKind, VideoCodec};
use falcon_vision::{
    BatchDetector, FrameSampler, InferenceScheduler, InferenceSchedulerConfig, MotionRegionConfig,
    MotionRegionDetector, PixelRect, RegionCrop, RegionTargets, SubstreamDecoder, YuvFrame,
};
use futures::StreamExt as _;
use image::codecs::jpeg::JpegEncoder;

use super::observe::{
    AnalysisObservation, AnalysisSource, InferenceObservation, SnapshotObservation, Stage,
};

/// Pictures a second admitted to motion detection, the server's analysis
/// rate (`CameraAnalyzerConfig::analysis_fps`).
const ANALYSIS_FPS: f32 = 5.0;
/// JPEG quality of the still.
const JPEG_QUALITY: u8 = 80;

/// The picture inference runs on, and the motion regions found in it.
#[derive(Debug)]
pub(crate) struct Candidate {
    pub(crate) frame: YuvFrame,
    pub(crate) regions: Vec<PixelRect>,
}

/// What to analyse and how.
pub(crate) struct AnalysisPlan {
    pub(crate) ingest: Arc<dyn CameraIngest>,
    pub(crate) source: AnalysisSource,
    pub(crate) codec: VideoCodec,
    pub(crate) window: Duration,
    pub(crate) connect_timeout: Duration,
    /// Smallest motion-region side: the detector's input size.
    pub(crate) min_region_side: u32,
    /// Where to write the JPEG still, when asked.
    pub(crate) snapshot: Option<PathBuf>,
}

/// Run the analysis stage.
pub(crate) async fn analyse(plan: AnalysisPlan) -> (Stage<AnalysisObservation>, Option<Candidate>) {
    let (params, mut frames) =
        match tokio::time::timeout(plan.connect_timeout, plan.ingest.start()).await {
            Err(_) => {
                return (
                    Stage::failed("analysis_source_failed", "timed out opening the stream"),
                    None,
                );
            }
            Ok(Err(err)) => return (Stage::failed("analysis_source_failed", err), None),
            Ok(Ok(started)) => started,
        };

    // Decoding is CPU-bound, so it runs on a blocking thread fed through a
    // channel while this task keeps reading the socket.
    let (tx, rx) = std::sync::mpsc::channel::<(Bytes, Duration)>();
    let source = plan.source;
    let min_side = plan.min_region_side;
    let worker = tokio::task::spawn_blocking(move || decode_loop(&rx, min_side));

    let deadline = tokio::time::Instant::now() + plan.window;
    let mut fed = 0u64;
    let mut started = false;
    while let Ok(Some(item)) = tokio::time::timeout_at(deadline, frames.next()).await {
        let Ok(frame) = item else { break };
        if !matches!(frame.kind, FrameKind::Video(_)) {
            continue;
        }
        // Units before the first keyframe reference pictures this session
        // never saw: the session joined mid-GOP, which is not the camera's
        // fault, so they are not fed.
        started |= frame.is_keyframe;
        if !started || (source == AnalysisSource::MainKeyframes && !frame.is_keyframe) {
            continue;
        }
        let payload = if frame.is_keyframe {
            with_parameter_sets(&params, &frame.payload)
        } else {
            frame.payload
        };
        fed += 1;
        if tx.send((payload, frame.pts)).is_err() {
            break;
        }
    }
    drop(tx);
    drop(frames);

    let Ok(mut decoded) = worker.await else {
        return (
            Stage::failed("decode_failed", "the decoder thread panicked"),
            None,
        );
    };
    let snapshot = match decoded.last.as_ref().map(|c| encode_jpeg(&c.frame)) {
        Some(Ok(jpeg)) => {
            let still = SnapshotObservation {
                width: decoded.last.as_ref().map_or(0, |c| c.frame.width()),
                height: decoded.last.as_ref().map_or(0, |c| c.frame.height()),
                jpeg_bytes: jpeg.len() as u64,
            };
            if let Some(path) = &plan.snapshot
                && let Err(err) = std::fs::write(path, &jpeg)
            {
                tracing::warn!(path = %path.display(), error = %err, "cannot write the snapshot");
            }
            Some(still)
        }
        Some(Err(err)) => {
            tracing::warn!(error = %err, "cannot encode the snapshot");
            None
        }
        None => None,
    };
    let candidate = decoded.best.take().or(decoded.last.take());
    let observation = AnalysisObservation {
        source,
        codec: plan.codec,
        frames_fed: fed,
        frames_decoded: decoded.decoded,
        decode_errors: decoded.errors,
        width: candidate.as_ref().map(|c| c.frame.width()),
        height: candidate.as_ref().map(|c| c.frame.height()),
        frames_sampled: decoded.sampled,
        motion_frames: decoded.motion_frames,
        max_regions: decoded.max_regions,
        snapshot,
    };
    (Stage::Done(observation), candidate)
}

/// What the decode thread produced.
#[derive(Debug, Default)]
struct Decoded {
    decoded: u64,
    errors: u64,
    sampled: u64,
    motion_frames: u64,
    max_regions: u32,
    /// The last decoded picture.
    last: Option<Candidate>,
    /// The last sampled picture that had motion regions.
    best: Option<Candidate>,
}

fn decode_loop(rx: &std::sync::mpsc::Receiver<(Bytes, Duration)>, min_side: u32) -> Decoded {
    let mut out = Decoded::default();
    let Ok(mut decoder) = SubstreamDecoder::new() else {
        // Drain so the reader is never blocked; every unit counts as an
        // error.
        out.errors = rx.iter().count() as u64;
        return out;
    };
    let mut sampler = FrameSampler::new(ANALYSIS_FPS);
    let mut motion = MotionRegionDetector::new(MotionRegionConfig {
        min_side,
        // The window may be a second long, and the question is whether
        // anything moves in it, not whether it is worth inferring.
        calibration: Duration::ZERO,
        min_frames: 1,
        ..MotionRegionConfig::default()
    });
    for (unit, pts) in rx {
        let frame = match decoder.decode(&unit, pts, true) {
            Ok(Some(frame)) => frame,
            Ok(None) => continue,
            Err(_) => {
                out.errors += 1;
                continue;
            }
        };
        out.decoded += 1;
        if sampler.admit(pts) {
            out.sampled += 1;
            let targets = RegionTargets {
                motion: &motion.detect(&frame),
                ..RegionTargets::default()
            };
            let regions = motion.regions(&targets, frame.width(), frame.height());
            if !regions.is_empty() {
                out.motion_frames += 1;
                out.max_regions = out
                    .max_regions
                    .max(u32::try_from(regions.len()).unwrap_or(u32::MAX));
                out.best = Some(Candidate {
                    frame: frame.clone(),
                    regions: regions.clone(),
                });
            }
        }
        out.last = Some(Candidate {
            frame,
            regions: Vec::new(),
        });
    }
    out
}

/// The picture as a JPEG.
fn encode_jpeg(frame: &YuvFrame) -> Result<Vec<u8>, image::ImageError> {
    let mut jpeg = Cursor::new(Vec::new());
    JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY).encode_image(&frame.to_rgb())?;
    Ok(jpeg.into_inner())
}

/// One inference pass: the candidate's motion regions, or the whole picture
/// when it had none, through the server's inference scheduler.
pub(crate) async fn infer(
    detector: Arc<dyn BatchDetector>,
    provider: Option<String>,
    candidate: &Candidate,
) -> Stage<InferenceObservation> {
    let regions: Vec<PixelRect> = if candidate.regions.is_empty() {
        vec![PixelRect::new(
            0,
            0,
            candidate.frame.width(),
            candidate.frame.height(),
        )]
    } else {
        candidate.regions.clone()
    };
    let crops = regions
        .iter()
        .map(|&rect| RegionCrop::cut(&candidate.frame, rect))
        .collect();
    let detector_name = detector.name().to_string();
    let scheduler = match InferenceScheduler::start(detector, InferenceSchedulerConfig::default()) {
        Ok(scheduler) => scheduler,
        Err(err) => return Stage::failed("inference_failed", err),
    };
    let started = Instant::now();
    let outcome = scheduler.submit(CameraId::new(), crops).await;
    let latency = started.elapsed();
    scheduler.close();
    match outcome {
        Ok(Ok(outcome)) => {
            let mut labels: Vec<String> =
                outcome.detections.iter().map(|d| d.label.clone()).collect();
            labels.sort();
            labels.dedup();
            Stage::Done(InferenceObservation {
                detector: detector_name,
                provider,
                regions: u32::try_from(regions.len()).unwrap_or(u32::MAX),
                detections: u32::try_from(outcome.detections.len()).unwrap_or(u32::MAX),
                labels,
                latency_ms: u64::try_from(latency.as_millis()).unwrap_or(u64::MAX),
            })
        }
        Ok(Err(err)) => Stage::failed("inference_failed", err),
        Err(_) => Stage::failed(
            "inference_failed",
            "the inference scheduler dropped the request",
        ),
    }
}
