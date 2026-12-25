//! Which stream errors end a session, and how each is reported.

use std::time::Duration;

use falcon_core::CameraId;
use falcon_media::StreamError;
use metrics::counter;
use tracing::warn;

/// Verdict of [`InvalidFrameGate::on_invalid`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum InvalidFrameVerdict {
    /// Drop the frame and keep the session alive.
    Skip,
    /// Consecutive-failure budget exhausted: tear the session down so the
    /// supervisor reconnects with backoff.
    Teardown,
}

/// Bounded tolerance for malformed access units ([stream/ingest] Design).
///
/// A single corrupt frame (RTP loss, camera glitch) is not worth a full
/// session teardown + reconnect; a stream that is *only* corrupt frames is
/// dead and must restart. The gate skips invalid frames until `max`
/// consecutive failures, and any valid frame resets the run.
pub(super) struct InvalidFrameGate {
    max: u32,
    pub(super) consecutive: u32,
}

impl InvalidFrameGate {
    pub(super) fn new(max: u32) -> Self {
        Self {
            max,
            consecutive: 0,
        }
    }

    pub(super) fn on_invalid(&mut self) -> InvalidFrameVerdict {
        self.consecutive = self.consecutive.saturating_add(1);
        if self.consecutive >= self.max {
            InvalidFrameVerdict::Teardown
        } else {
            InvalidFrameVerdict::Skip
        }
    }

    pub(super) fn on_valid(&mut self) {
        self.consecutive = 0;
    }
}

/// Construct a `StreamError::Timeout` and count it under
/// `falcon_ingest_timeouts_total{camera, phase}` — every ingest timeout is
/// observable, whichever phase it hit.
pub(super) fn timeout_error(
    camera_id: CameraId,
    phase: &'static str,
    after: Duration,
) -> StreamError {
    counter!("falcon_ingest_timeouts_total",
        "camera" => camera_id.to_string(), "phase" => phase)
    .increment(1);
    warn!(camera_id = %camera_id, phase, ?after,
        "rtsp ingest timed out (tune ingest.connect_timeout / ingest.read_timeout)");
    StreamError::Timeout { phase, after }
}

/// Map a retina error to the crate error taxonomy. Connection-loss shapes
/// become `Disconnected`; everything else `Rtsp`. The supervisor treats both
/// as "reconnect with backoff", so this split is diagnostic only.
///
/// Classification prefers structure over prose: the error's `source()` chain
/// is walked for an `std::io::Error` first (transport-level loss), and only
/// when no io source exists does it fall back to substring-matching the
/// rendered message (retina hides its error internals).
pub(crate) fn map_stream_error(err: &retina::Error) -> StreamError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(s) = source {
        if let Some(io) = s.downcast_ref::<std::io::Error>() {
            return StreamError::Disconnected(format!("io error ({:?}): {err}", io.kind()));
        }
        source = s.source();
    }
    let msg = err.to_string();
    if message_indicates_disconnect(&msg) {
        StreamError::Disconnected(msg)
    } else {
        StreamError::Rtsp(msg)
    }
}

/// Substring fallback for [`map_stream_error`] when no io source is exposed.
pub(super) fn message_indicates_disconnect(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("timeout")
        || lower.contains("reset")
        || lower.contains("closed")
        || lower.contains("broken pipe")
        || lower.contains("eof")
        || lower.contains("end of file")
        || lower.contains("connection")
}
