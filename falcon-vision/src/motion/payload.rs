//! Motion from encoded frame sizes, without decoding.

use std::sync::atomic::{AtomicU32, Ordering};

use async_trait::async_trait;
use falcon_media::{MediaFrame, MotionDecision, MotionGate, StreamError};

/// Naive size-delta gate: emits `Record` if the payload size for the
/// current frame differs from the previous frame's by more than
/// `delta_bytes`.
///
/// **Retired to a dev/test stand-in** ([stream/recording] Design): it
/// approximates "something changed" only because keyframes and inter-frames
/// differ in size — a property of the encoder, not of the scene. It survives
/// for tests and benchmarks that need a deterministic, decode-free gate and
/// is never wired into production; [`LumaDeltaGate`](super::LumaDeltaGate) is the production gate.
#[derive(Debug)]
pub struct PayloadDeltaGate {
    delta_bytes: u32,
    last_size: AtomicU32,
}

impl PayloadDeltaGate {
    #[must_use]
    pub fn new(delta_bytes: u32) -> Self {
        Self {
            delta_bytes,
            last_size: AtomicU32::new(0),
        }
    }
}

#[async_trait]
impl MotionGate for PayloadDeltaGate {
    async fn decide(&self, frame: &MediaFrame) -> Result<MotionDecision, StreamError> {
        let size = u32::try_from(frame.payload.len()).unwrap_or(u32::MAX);
        let prev = self.last_size.swap(size, Ordering::Relaxed);
        if size.abs_diff(prev) >= self.delta_bytes {
            Ok(MotionDecision::Record)
        } else {
            Ok(MotionDecision::Skip)
        }
    }
    fn name(&self) -> &'static str {
        "payload_delta"
    }
}
