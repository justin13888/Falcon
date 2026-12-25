//! Joining the ONVIF gate to another, and one feed to several sinks.

use std::sync::Arc;

use async_trait::async_trait;
use falcon_media::{MediaFrame, MotionDecision, MotionGate, StreamError};
use jiff::Timestamp;

use super::OnvifMotionSink;
use super::gate::OnvifMotionGate;
use crate::motion::LumaDeltaGate;

/// A gate that prefers Falcon's own visual analysis and falls back to the
/// camera's detector once that analysis is known blind.
///
/// This is the case [stream/recording.md] D11's fail-open latch exists for,
/// improved rather than replaced: when `LumaDeltaGate` latches — the codec
/// is undecodable on the selected backend, or verdicts never arrive — it
/// records unconditionally because it has no other information. With a
/// pull-point subscription there *is* other information, so an H.265 camera
/// on a CPU-only host stops recording 24/7 and starts gating on what the
/// device reports.
///
/// The latch is still taken, once and loudly, by the inner gate: the
/// operator is told analysis is unavailable even though the outcome is no
/// longer "record everything". Codec support is only knowable after connect
/// (D11), which is why this is a runtime handover rather than a wiring-time
/// choice between two gates.
#[derive(Debug)]
pub struct OnvifBackedGate {
    luma: Arc<LumaDeltaGate>,
    onvif: Arc<OnvifMotionGate>,
}

impl OnvifBackedGate {
    /// Pair a visual gate with the device-backed one that covers for it.
    #[must_use]
    pub fn new(luma: Arc<LumaDeltaGate>, onvif: Arc<OnvifMotionGate>) -> Self {
        Self { luma, onvif }
    }
}

#[async_trait]
impl MotionGate for OnvifBackedGate {
    async fn decide(&self, frame: &MediaFrame) -> Result<MotionDecision, StreamError> {
        // The inner gate runs first even when it is expected to be blind:
        // its `decide` is what detects and latches the unsupported codec,
        // and skipping it would lose the operator-facing warning.
        let visual = self.luma.decide(frame).await?;
        if self.luma.analysis_unavailable() {
            return self.onvif.decide(frame).await;
        }
        Ok(visual)
    }

    fn take_late_motion(&self) -> Option<std::time::Duration> {
        self.luma.take_late_motion()
    }

    fn name(&self) -> &'static str {
        "onvif_backed_luma"
    }
}

/// Fans one subscription's notifications out to several sinks.
///
/// Used where the events feed does two jobs at once: forcing the visual gate
/// open while it works, and driving [`OnvifMotionGate`] for the moment it
/// stops working.
pub struct OnvifMotionFanout {
    sinks: Vec<Arc<dyn OnvifMotionSink>>,
}

impl std::fmt::Debug for OnvifMotionFanout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnvifMotionFanout")
            .field("sinks", &self.sinks.len())
            .finish()
    }
}

impl OnvifMotionFanout {
    /// Deliver to every sink, in order.
    #[must_use]
    pub fn new(sinks: Vec<Arc<dyn OnvifMotionSink>>) -> Self {
        Self { sinks }
    }
}

impl OnvifMotionSink for OnvifMotionFanout {
    fn motion(&self, active: bool, at: Timestamp) {
        for sink in &self.sinks {
            sink.motion(active, at);
        }
    }
    fn feed_lost(&self) {
        for sink in &self.sinks {
            sink.feed_lost();
        }
    }
    fn feed_restored(&self) {
        for sink in &self.sinks {
            sink.feed_restored();
        }
    }
}
