//! Where each camera's recording currently is, shared with the analysis path.
//!
//! Detection, face and audio events are written by the CV pipeline, which is
//! **strictly decoupled** from recording (architecture.md dataflow 2). That
//! decoupling is why every such event historically carried
//! `recording_id: None, segment_id: None`: the analyzer simply had no way to
//! name the footage a keyframe came from, so the columns that have existed
//! since migration 0001 were always null and the GraphQL fields that expose
//! them could never be anything else.
//!
//! This module is the one-way, non-blocking edge that closes that gap. The
//! recorder publishes its position; the analyzers read it. Three properties
//! make it safe to cross the recording/analysis boundary at all, and none of
//! them may be given up:
//!
//! 1. **Reads never block the recorder and writes never block an analyzer.**
//!    The critical section is a map lookup and a pointer copy.
//! 2. **The analysis path can only read.** Nothing here lets an analyzer
//!    influence recording, so architecture.md D4's "recording never waits
//!    for analysis" is untouched.
//! 3. **Absence is always a legal answer.** A camera that is not recording,
//!    or whose cursor was never wired, yields `None`, and the event is
//!    written unlinked exactly as before. Linkage is an enrichment, never a
//!    precondition.
//!
//! ## Why the segment id is allocated early
//!
//! A keyframe is analyzed while the segment containing it is still being
//! buffered — its row does not exist yet, and would not until the cut. So
//! the recorder allocates each segment's [`SegmentId`] when the segment
//! *starts accumulating* rather than when it is written, and publishes it
//! here. The analyzer therefore names the segment that will contain the
//! frame, and the recorder writes the row under that same id.
//!
//! The cost is honest and bounded: if the process dies, or a cut is
//! discarded, an event can reference a segment row that never lands. That is
//! already the schema's world — `detection_events` and `audio_events` carry
//! no foreign keys precisely because metadata and bytes are two planes that
//! tolerate one leading the other (db/schema.md) — so consumers must treat a
//! segment id as a hint to resolve, never as a guarantee of existence.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::RwLock;

use crate::ids::{CameraId, RecordingId, SegmentId};

/// The recording and segment a camera is writing into right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordingPosition {
    pub recording_id: RecordingId,
    /// The segment currently accumulating. Allocated at cut start, so it
    /// names footage that is not yet durable — resolve it, do not assume it.
    pub segment_id: SegmentId,
}

/// Per-camera recording positions, shared between the recorder and the
/// analysis path.
///
/// Cloning shares the underlying map; the composition root creates one and
/// hands clones to each side.
#[derive(Debug, Clone, Default)]
pub struct RecordingCursors {
    inner: Arc<RwLock<HashMap<CameraId, RecordingPosition>>>,
}

impl RecordingCursors {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Begin (or roll over to) a recording, with the first segment's
    /// pre-allocated id.
    pub fn open(&self, camera_id: CameraId, recording_id: RecordingId, segment_id: SegmentId) {
        self.inner.write().insert(
            camera_id,
            RecordingPosition {
                recording_id,
                segment_id,
            },
        );
    }

    /// Publish `next` as the segment now accumulating and return the id of
    /// the one just finished — the id the recorder must write its row under.
    ///
    /// When no cursor is open, or the open one belongs to a *different*
    /// recording (a rollover the recorder has not announced yet), `next` is
    /// returned and becomes the new position. That keeps the recorder
    /// correct without making it depend on cursor bookkeeping: it always
    /// gets a usable id, and the published position never names a segment
    /// under the wrong recording.
    pub fn advance(
        &self,
        camera_id: CameraId,
        recording_id: RecordingId,
        next: SegmentId,
    ) -> SegmentId {
        let mut guard = self.inner.write();
        let finished = guard
            .get(&camera_id)
            .filter(|p| p.recording_id == recording_id)
            .map_or(next, |p| p.segment_id);
        guard.insert(
            camera_id,
            RecordingPosition {
                recording_id,
                segment_id: next,
            },
        );
        finished
    }

    /// The camera's current position, or `None` when it is not recording.
    #[must_use]
    pub fn get(&self, camera_id: CameraId) -> Option<RecordingPosition> {
        self.inner.read().get(&camera_id).copied()
    }

    /// Stop reporting a position for this camera. Called when a recording
    /// ends, so events analyzed afterwards are honestly unlinked rather than
    /// attributed to footage that is no longer being written.
    pub fn close(&self, camera_id: CameraId) {
        self.inner.write().remove(&camera_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> (CameraId, RecordingId, SegmentId) {
        (CameraId::new(), RecordingId::new(), SegmentId::new())
    }

    #[test]
    fn a_camera_with_no_recording_has_no_position() {
        let cursors = RecordingCursors::new();
        assert_eq!(cursors.get(CameraId::new()), None);
    }

    #[test]
    fn open_then_get_returns_the_published_position() {
        let (cam, rec, seg) = ids();
        let cursors = RecordingCursors::new();
        cursors.open(cam, rec, seg);
        let pos = cursors.get(cam).expect("position");
        assert_eq!(pos.recording_id, rec);
        assert_eq!(pos.segment_id, seg);
    }

    /// The contract the recorder depends on: `advance` hands back the id
    /// that was published (the segment just cut) and publishes the next one.
    #[test]
    fn advance_returns_the_finished_segment_and_publishes_the_next() {
        let (cam, rec, first) = ids();
        let second = SegmentId::new();
        let cursors = RecordingCursors::new();
        cursors.open(cam, rec, first);

        assert_eq!(cursors.advance(cam, rec, second), first);
        assert_eq!(cursors.get(cam).expect("position").segment_id, second);
    }

    /// An analyzer reading between two cuts must see the segment that is
    /// accumulating, not the one already written.
    #[test]
    fn the_published_segment_is_the_one_still_accumulating() {
        let (cam, rec, first) = ids();
        let second = SegmentId::new();
        let cursors = RecordingCursors::new();
        cursors.open(cam, rec, first);

        let written = cursors.advance(cam, rec, second);
        let observed = cursors.get(cam).expect("position").segment_id;
        assert_ne!(
            observed, written,
            "a reader must not be handed the segment that was just finalized"
        );
        assert_eq!(observed, second);
    }

    #[test]
    fn advance_without_an_open_cursor_yields_the_supplied_id() {
        let (cam, rec, next) = ids();
        let cursors = RecordingCursors::new();
        assert_eq!(cursors.advance(cam, rec, next), next);
        assert_eq!(cursors.get(cam).expect("position").segment_id, next);
    }

    /// A rollover the recorder has not announced must not make `advance`
    /// return a segment id belonging to the previous recording — that would
    /// write a segment row under a recording it does not belong to.
    #[test]
    fn advance_under_a_different_recording_does_not_reuse_the_stale_id() {
        let (cam, old_rec, old_seg) = ids();
        let new_rec = RecordingId::new();
        let next = SegmentId::new();
        let cursors = RecordingCursors::new();
        cursors.open(cam, old_rec, old_seg);

        assert_eq!(cursors.advance(cam, new_rec, next), next);
        let pos = cursors.get(cam).expect("position");
        assert_eq!(pos.recording_id, new_rec);
        assert_eq!(pos.segment_id, next);
    }

    #[test]
    fn close_stops_reporting_a_position() {
        let (cam, rec, seg) = ids();
        let cursors = RecordingCursors::new();
        cursors.open(cam, rec, seg);
        cursors.close(cam);
        assert_eq!(cursors.get(cam), None);
    }

    #[test]
    fn cameras_do_not_observe_each_others_positions() {
        let (cam_a, rec_a, seg_a) = ids();
        let (cam_b, rec_b, seg_b) = ids();
        let cursors = RecordingCursors::new();
        cursors.open(cam_a, rec_a, seg_a);
        cursors.open(cam_b, rec_b, seg_b);

        assert_eq!(cursors.get(cam_a).expect("a").segment_id, seg_a);
        assert_eq!(cursors.get(cam_b).expect("b").segment_id, seg_b);
        cursors.close(cam_a);
        assert_eq!(cursors.get(cam_a), None);
        assert_eq!(cursors.get(cam_b).expect("b still open").segment_id, seg_b);
    }

    /// Clones share one map — the composition root hands a clone to the
    /// recorder and another to the analyzers, and they must see each other.
    #[test]
    fn clones_share_the_same_map() {
        let (cam, rec, seg) = ids();
        let writer = RecordingCursors::new();
        let reader = writer.clone();
        writer.open(cam, rec, seg);
        assert_eq!(reader.get(cam).expect("position").segment_id, seg);
    }
}
