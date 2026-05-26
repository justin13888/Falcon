//! Motion gating.
//!
//! The recorder optionally gates writes on whether anything is "happening"
//! in the scene. The default is to always record; configuring `motion_gating`
//! on a camera turns this on.

use async_trait::async_trait;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::error::StreamError;
use crate::frame::MediaFrame;

/// Verdict from a motion detector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionDecision {
    /// Record this frame.
    Record,
    /// Skip this frame.
    Skip,
}

/// Per-camera motion decision maker.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait MotionGate: Send + Sync + 'static {
    /// Inspect `frame`; return whether the recorder should keep it.
    async fn decide(&self, frame: &MediaFrame) -> Result<MotionDecision, StreamError>;
    fn name(&self) -> &'static str;
}

/// Always returns `Record`. The neutral element for compositions.
#[derive(Debug, Clone, Default)]
pub struct AlwaysRecord;

#[async_trait]
impl MotionGate for AlwaysRecord {
    async fn decide(&self, _frame: &MediaFrame) -> Result<MotionDecision, StreamError> {
        Ok(MotionDecision::Record)
    }
    fn name(&self) -> &'static str {
        "always_record"
    }
}

/// Naive size-delta gate: emits `Record` if the payload size for the
/// current frame differs from the previous frame's by more than
/// `delta_bytes`. This is a stand-in for a real diff-based detector and
/// happens to be very effective at distinguishing keyframes (large)
/// from inter-frames (small) in low-motion scenes.
///
/// Intended for the synthetic ingest test path; a real implementation
/// (SSIM on downscaled luma) goes here in a future iteration but is not
/// MVP.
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use chrono::Utc;

    use super::*;
    use crate::frame::{FrameKind, VideoCodec};

    fn frame(size: usize) -> MediaFrame {
        MediaFrame {
            payload: Bytes::from(vec![0u8; size]),
            kind: FrameKind::Video(VideoCodec::H264),
            pts: Duration::ZERO,
            dts: Duration::ZERO,
            is_keyframe: false,
            received_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn always_record_returns_record() {
        let g = AlwaysRecord;
        assert_eq!(g.decide(&frame(10)).await.unwrap(), MotionDecision::Record);
    }

    #[tokio::test]
    async fn payload_delta_skips_steady_state() {
        let g = PayloadDeltaGate::new(50);
        // first frame seeds; second is the same size -> skip
        assert_eq!(g.decide(&frame(100)).await.unwrap(), MotionDecision::Record); // first vs 0 -> 100 delta
        assert_eq!(g.decide(&frame(100)).await.unwrap(), MotionDecision::Skip);
        assert_eq!(g.decide(&frame(200)).await.unwrap(), MotionDecision::Record); // 100 delta
    }
}
