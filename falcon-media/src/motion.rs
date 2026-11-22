//! The motion-gate port: how the recorder asks whether a frame is worth
//! keeping. The recorder depends only on this trait; the gates that
//! implement it live in `falcon-vision` (adr/0029-crate-topology.pkl).

use async_trait::async_trait;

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
