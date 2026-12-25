//! The segments and parts a live stream still holds.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use jiff::Timestamp;

use super::{MAX_STREAM_BYTES, MIN_SEGMENTS, RETAINED_SEGMENTS};

/// One initialization of the stream's decoder. A new one starts whenever
/// timestamps restart or the codec configuration changes.
pub(super) struct Epoch {
    pub(super) id: u64,
    pub(super) init: Bytes,
}

pub(super) struct LivePart {
    pub(super) bytes: Bytes,
    pub(super) duration: Duration,
    /// Begins with a keyframe.
    pub(super) independent: bool,
}

pub(super) struct LiveSegment {
    /// Media sequence number.
    pub(super) msn: u64,
    pub(super) epoch: Arc<Epoch>,
    /// How many decoder changes came before this segment
    /// (`EXT-X-DISCONTINUITY-SEQUENCE`).
    pub(super) discontinuities: u64,
    pub(super) started_at: Timestamp,
    pub(super) independent: bool,
    pub(super) parts: Vec<LivePart>,
    /// Set once the segment is complete.
    pub(super) duration: Option<Duration>,
}

impl LiveSegment {
    pub(super) fn bytes(&self) -> usize {
        self.parts.iter().map(|p| p.bytes.len()).sum()
    }
}

pub(super) struct State {
    /// The decoder configuration new segments use; `None` until the stream
    /// starts, and after it went idle.
    pub(super) epoch: Option<Arc<Epoch>>,
    /// Oldest first. Only the last may be incomplete.
    pub(super) segments: VecDeque<LiveSegment>,
    pub(super) next_msn: u64,
    pub(super) next_epoch: u64,
    /// The epoch of the newest segment ever opened.
    pub(super) last_epoch: Option<u64>,
    pub(super) discontinuities: u64,
    /// `EXT-X-TARGETDURATION`: the cut target, raised for good by a longer
    /// segment.
    pub(super) target_seconds: u64,
}

impl State {
    pub(super) fn segment(&self, msn: u64) -> Option<&LiveSegment> {
        self.segments.iter().rev().find(|s| s.msn == msn)
    }

    pub(super) fn open(&self) -> Option<&LiveSegment> {
        self.segments.back().filter(|s| s.duration.is_none())
    }

    /// The next part to be cut, as `(msn, index)`.
    pub(super) fn next_part(&self) -> (u64, usize) {
        self.open()
            .map_or((self.next_msn, 0), |s| (s.msn, s.parts.len()))
    }

    /// Complete the open segment, if there is one, at `duration`, or at that
    /// of the parts it has.
    pub(super) fn complete(&mut self, duration: Option<Duration>) {
        let Some(open) = self.segments.back_mut().filter(|s| s.duration.is_none()) else {
            return;
        };
        let duration = duration.unwrap_or_else(|| open.parts.iter().map(|p| p.duration).sum());
        open.duration = Some(duration);
        // RFC 8216 §4.4.3.1 compares the rounded duration.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let rounded = duration.as_secs_f64().round() as u64;
        self.target_seconds = self.target_seconds.max(rounded);
    }

    pub(super) fn evict(&mut self) {
        let mut bytes: usize = self.segments.iter().map(LiveSegment::bytes).sum();
        loop {
            let complete = self
                .segments
                .iter()
                .filter(|s| s.duration.is_some())
                .count();
            let over = complete > RETAINED_SEGMENTS
                || (bytes > MAX_STREAM_BYTES && complete > MIN_SEGMENTS);
            if !over {
                break;
            }
            let Some(gone) = self.segments.pop_front() else {
                break;
            };
            bytes -= gone.bytes();
        }
    }
}
