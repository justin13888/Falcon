//! A camera's analysis substream (adr/0011-cpu-only-analysis.pkl): a second
//! RTSP session, never recorded, whose video feeds analysis.
//!
//! The runner owns the session's whole life: it reconnects with a jittered
//! exponential backoff whenever the session fails or ends, and hands every
//! video frame to a callback with the parameter sets prepended to each
//! keyframe. Cameras usually send SPS and PPS only in the SDP, and a
//! decoder joining at a keyframe needs them in-band.

use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures::StreamExt as _;
use metrics::counter;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use falcon_media::{FrameKind, MediaFrame, StreamParameters};

use crate::ingest::CameraIngest;

/// Reconnect pacing for a substream session.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SubstreamBackoff {
    pub initial: Duration,
    pub max: Duration,
}

impl Default for SubstreamBackoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(30),
        }
    }
}

impl SubstreamBackoff {
    /// The delay before reconnect attempt `failures` (1-based): doubling from
    /// `initial`, capped at `max`, then jittered down by up to a half so a
    /// fleet of cameras behind one outage does not reconnect in lockstep.
    #[must_use]
    pub fn delay(&self, failures: u32, jitter: f64) -> Duration {
        let exp = failures.saturating_sub(1).min(16);
        let base = self
            .initial
            .saturating_mul(1u32 << exp)
            .min(self.max)
            .max(self.initial.min(self.max));
        base.mul_f64(1.0 - jitter.clamp(0.0, 1.0) / 2.0)
    }
}

/// Prepend the stream's parameter sets to a keyframe's Annex-B payload.
#[must_use]
pub fn with_parameter_sets(params: &StreamParameters, payload: &Bytes) -> Bytes {
    let sets = params.vps.iter().chain(&params.sps).chain(&params.pps);
    let extra: usize = sets.clone().map(Bytes::len).sum();
    if extra == 0 {
        return payload.clone();
    }
    let mut out = BytesMut::with_capacity(extra + payload.len());
    for set in sets {
        out.extend_from_slice(set);
    }
    out.extend_from_slice(payload);
    out.freeze()
}

/// Run `ingest` until `cancel` fires, handing each video frame to
/// `on_frame`. Keyframes carry the session's parameter sets in-band.
pub async fn run_substream(
    ingest: Arc<dyn CameraIngest>,
    backoff: SubstreamBackoff,
    cancel: CancellationToken,
    mut on_frame: impl FnMut(MediaFrame) + Send,
) {
    let camera = ingest.camera_id().to_string();
    let mut failures: u32 = 0;
    while !cancel.is_cancelled() {
        let started = tokio::select! {
            () = cancel.cancelled() => break,
            started = ingest.start() => started,
        };
        match started {
            Ok((params, mut frames)) => {
                info!(camera_id = %camera, "analysis substream connected");
                loop {
                    let next = tokio::select! {
                        () = cancel.cancelled() => return,
                        next = frames.next() => next,
                    };
                    match next {
                        Some(Ok(mut frame)) => {
                            if !matches!(frame.kind, FrameKind::Video(_)) {
                                continue;
                            }
                            failures = 0;
                            if frame.is_keyframe {
                                frame.payload = with_parameter_sets(&params, &frame.payload);
                            }
                            on_frame(frame);
                        }
                        Some(Err(e)) => {
                            warn!(camera_id = %camera, error = %e, "analysis substream failed");
                            break;
                        }
                        None => {
                            debug!(camera_id = %camera, "analysis substream ended");
                            break;
                        }
                    }
                }
            }
            Err(e) => warn!(camera_id = %camera, error = %e, "analysis substream connect failed"),
        }
        counter!("falcon_ingest_substream_reconnects_total", "camera" => camera.clone())
            .increment(1);
        failures = failures.saturating_add(1);
        let delay = backoff.delay(failures, rand::random::<f64>());
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(delay) => {}
        }
    }
}

#[cfg(test)]
mod tests;
