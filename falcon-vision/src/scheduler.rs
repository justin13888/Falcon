//! The motion gates' keyframe decoder.
//!
//! Reads the keyframes of every motion-gated camera and, for each:
//!
//! 1. Codec gate: if the active backend cannot decode the keyframe's codec
//!    at all, excludes the camera loudly — once — and skips it; never a
//!    per-keyframe decode failure.
//! 2. Decodes it via a [`KeyframeDecoder`], degrading a camera whose
//!    keyframes keep failing.
//! 3. Hands the image to the motion gates.
//!
//! No keyframe is sampled out: a gate that missed one would miss motion on a
//! camera with short GOPs. Detection and faces run in the camera analyzers
//! (adr/0034), never here.

mod decode_health;
mod keyframe;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use falcon_core::{CameraId, HealthRegistry, HealthSignal};
use futures::{Stream, StreamExt as _};
use image::DynamicImage;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, instrument};

use crate::decoder::{KeyframeCodec, KeyframeDecoder};

/// Lightweight keyframe descriptor accepted by [`DetectionScheduler::run`].
/// Mirrors `falcon_ingest::KeyframeNotice` but avoids a dependency cycle.
#[derive(Debug, Clone)]
pub struct SchedulerKeyframe {
    pub camera_id: CameraId,
    /// The access unit's video codec, mirrored from the notice's `VideoCodec`.
    /// Consulted against `KeyframeDecoder::supports` BEFORE decode — the codec
    /// gate: a camera whose codec the active backend cannot decode is excluded
    /// loudly, once, instead of failing every keyframe.
    pub codec: KeyframeCodec,
    pub payload: bytes::Bytes,
    /// The keyframe's presentation timestamp (media time). Forwarded to the
    /// motion-gate sink, whose late-motion report and cooldown run on PTS.
    pub pts: Duration,
}

/// Consumer of every decoded keyframe.
///
/// The production implementation adapts the per-camera `LumaDeltaGate`: the
/// gate never decodes its own keyframes, this scheduler does. Defined here
/// (and mirrored, like [`SchedulerKeyframe`]) so the scheduler names no gate
/// type; the composition root bridges the two.
pub trait DecodedKeyframeSink: Send + Sync + 'static {
    /// Called for **every successfully decoded** keyframe. Runs on the
    /// scheduler task: implementations must stay cheap (the luma gate's
    /// analysis is sub-millisecond at the fixed 320x180 analysis resolution).
    fn keyframe_decoded(&self, camera_id: CameraId, pts: Duration, image: &DynamicImage);
}

/// Decodes keyframes for the motion gates; see the module docs.
pub struct DetectionScheduler {
    decoder: Arc<dyn KeyframeDecoder>,
    motion_sink: Arc<dyn DecodedKeyframeSink>,
    /// One shared `HealthSignal` per `cv:camera:{id}` component: the
    /// decode-failure path and the codec gate below, the camera analyzer and
    /// the audio analyzer (via the same wiring-supplied registry) all degrade
    /// the SAME instance, so one writer's recovery never masks another's
    /// standing degradation.
    health: Arc<HealthRegistry>,
    /// Consecutive keyframe-decode failures per camera before the
    /// `cv:camera:{id}` health component degrades
    /// (`detection.decode_failure_threshold`); first success recovers.
    /// `0` disables the signal (failures still count in metrics).
    decode_failure_threshold: u32,
    /// Per-camera consecutive decode-failure count backing the
    /// [`CAUSE_VIDEO_DECODE`] cause of `cv:camera:{id}`: a camera whose every
    /// keyframe fails to decode (wrong model of corruption, stream damage)
    /// degrades at `decode_failure_threshold`; the first successful decode
    /// recovers it.
    decode_health: Mutex<HashMap<CameraId, u32>>,
    /// Cameras excluded by the codec gate: the active backend cannot decode
    /// their codec at all (H.265 on the CPU backend). Exclusion degrades the
    /// camera's shared signal exactly once under [`CAUSE_CODEC`]; the entry
    /// recovers (and is removed) only if the camera later delivers a
    /// supported codec — the backend itself never changes in-process.
    codec_exclusions: Mutex<HashSet<CameraId>>,
}

/// Cause key for consecutive keyframe-decode failures on `cv:camera:{id}`.
const CAUSE_VIDEO_DECODE: &str = "video-decode";
/// Cause key for the codec-gate exclusion on `cv:camera:{id}`.
const CAUSE_CODEC: &str = "codec";

impl std::fmt::Debug for DetectionScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DetectionScheduler")
            .field("decoder", &self.decoder.name())
            .finish_non_exhaustive()
    }
}

impl DetectionScheduler {
    /// A scheduler decoding with `decoder` into `motion_sink`. `health` is
    /// the registry every writer of a `cv:camera:{id}` component shares; a
    /// camera degrades there after `decode_failure_threshold` consecutive
    /// decode failures, `0` for never.
    #[must_use]
    pub fn new(
        decoder: Arc<dyn KeyframeDecoder>,
        motion_sink: Arc<dyn DecodedKeyframeSink>,
        health: Arc<HealthRegistry>,
        decode_failure_threshold: u32,
    ) -> Self {
        Self {
            decoder,
            motion_sink,
            health,
            decode_failure_threshold,
            decode_health: Mutex::new(HashMap::new()),
            codec_exclusions: Mutex::new(HashSet::new()),
        }
    }

    /// The shared `cv:camera:{id}` signal for `camera_id`.
    fn camera_health(&self, camera_id: CameraId) -> Arc<HealthSignal> {
        self.health.component(format!("cv:camera:{camera_id}"))
    }

    /// Drop every per-camera entry held for `camera_id` — decode-failure
    /// count, codec exclusion — recovering any degradation this scheduler
    /// holds on its `cv:camera:{id}` component. Called by the server's camera
    /// registry when the camera's chain is stopped or rebuilt, so a
    /// long-lived process never accumulates state for removed cameras.
    pub fn forget_camera(&self, camera_id: CameraId) {
        let had_decode_failures = self.decode_health.lock().remove(&camera_id).is_some();
        let was_excluded = self.codec_exclusions.lock().remove(&camera_id);
        if had_decode_failures || was_excluded {
            let signal = self.camera_health(camera_id);
            signal.recover_cause(CAUSE_VIDEO_DECODE, "camera removed; analysis state cleared");
            signal.recover_cause(CAUSE_CODEC, "camera removed; analysis state cleared");
        }
    }

    /// Drive the scheduler until `cancel` fires or the keyframe stream ends.
    #[instrument(skip_all)]
    pub async fn run<S>(&self, mut keyframes: S, cancel: CancellationToken)
    where
        S: Stream<Item = SchedulerKeyframe> + Unpin + Send,
    {
        info!(decoder = self.decoder.name(), "keyframe scheduler started");
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    debug!("scheduler cancellation requested");
                    return;
                }
                next = keyframes.next() => match next {
                    None => {
                        info!("keyframe stream ended");
                        return;
                    }
                    Some(kf) => self.handle_one(&kf).await,
                },
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
