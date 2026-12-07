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
///
/// The recorder asks it about every frame and marks the chunk holding a
/// `Record` frame as having motion (adr/0052). A gate never waits for
/// analysis to answer: it answers with the verdict it holds, and reports
/// motion analysis confirms afterwards through [`Self::take_late_motion`].
#[async_trait]
pub trait MotionGate: Send + Sync + 'static {
    /// Inspect `frame`; return whether it shows motion. Must not wait on
    /// analysis.
    async fn decide(&self, frame: &MediaFrame) -> Result<MotionDecision, StreamError>;

    /// The PTS from which motion was confirmed after this gate had already
    /// answered `Skip` for frames at or past it, if any since the last
    /// call; the recorder marks its footage from there. Taking it clears
    /// it. A gate whose verdicts are never late keeps the default.
    fn take_late_motion(&self) -> Option<std::time::Duration> {
        None
    }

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
