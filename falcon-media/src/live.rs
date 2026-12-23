//! The live-frame port: where ingest hands a stream's frames for live
//! viewing, beside the recorder rather than through it. Ingest depends only
//! on this trait; `falcon-live` implements it (adr/0068).

use crate::frame::{MediaFrame, StreamParameters};

/// Takes a copy of one camera stream's frames as they arrive.
///
/// Both methods run on the path that feeds the recorder, so neither may
/// block or fail: an implementation that cannot keep up drops frames.
pub trait LiveFrameSink: Send + Sync + 'static {
    /// A session with the camera opened: the frames that follow are coded
    /// with `params` and count their timestamps from a new origin.
    fn session_started(&self, params: &StreamParameters);

    /// One frame of the current session, in decode order.
    fn frame(&self, frame: &MediaFrame);
}
