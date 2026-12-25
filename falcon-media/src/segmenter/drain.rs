//! Closing segments: at a cut, ahead of a gap, and at the stream's end.

use std::time::Duration;

use super::{PartCut, SegmentCutter};

impl SegmentCutter {
    /// Close the open segment at `boundary`, emitting its final part.
    pub(super) fn close_segment(
        &mut self,
        segment_elapsed: Duration,
        part_elapsed: Duration,
        boundary: Duration,
        first_part: bool,
    ) -> PartCut {
        let audio_out = self.take_audio_before(boundary);
        let mut frames_out = std::mem::take(&mut self.frames);
        frames_out.extend(audio_out);
        frames_out.shrink_to_fit();
        let cut = PartCut {
            frames: frames_out,
            duration: part_elapsed,
            independent: self.part_independent,
            opens: self.take_open(first_part),
            closes: Some(segment_elapsed),
            motion: false,
        };
        self.segment_open = false;
        cut
    }

    /// [`Self::drain`] for a parameter rollover: the buffered video drains
    /// wholesale (it all precedes the changed keyframe in stream order), but
    /// audio is partitioned at the rollover boundary exactly like a normal
    /// cut — frames with `pts < boundary` ride out with the old recording's
    /// final segment, frames at or past it stay buffered for the NEW
    /// recording's first segment (stream/recording.md "Audio track": an
    /// audio frame belongs to the segment containing its `pts`).
    pub fn drain_before(&mut self, boundary: Duration) -> Option<PartCut> {
        if !self.segment_open {
            // No open segment: any buffered audio has nowhere durable in the
            // old recording; whatever is at/past the boundary still opens
            // the new recording's first segment. (Reachable only when the
            // rollover keyframe is the recording's very first video frame.)
            self.audio.retain(|a| a.pts >= boundary);
            return None;
        }
        Some(self.close_final(Some(boundary)))
    }

    pub fn drain(&mut self) -> Option<PartCut> {
        if !self.segment_open {
            self.audio.clear();
            return None;
        }
        Some(self.close_final(None))
    }

    /// Close the open segment at end-of-stream or rollover. `boundary`
    /// partitions audio when one is given; without one the final segment
    /// takes whatever audio is still buffered.
    fn close_final(&mut self, boundary: Option<Duration>) -> PartCut {
        let first_part = self.first_pts == self.part_first_pts;
        let last_pts = self.frames.last().map(|f| f.pts).unwrap_or_default();
        let segment_elapsed = self
            .first_pts
            .take()
            .map(|first| last_pts.saturating_sub(first))
            .unwrap_or_default();
        let part_elapsed = self
            .part_first_pts
            .take()
            .map(|first| last_pts.saturating_sub(first))
            .unwrap_or_default();
        let mut frames = std::mem::take(&mut self.frames);
        match boundary {
            Some(boundary) => {
                let mut audio_out = self.take_audio_before(boundary);
                frames.append(&mut audio_out);
            }
            None => frames.append(&mut self.audio),
        }
        let opens = self.take_open(first_part);
        self.started_at = None;
        self.segment_open = false;
        PartCut {
            frames,
            duration: part_elapsed,
            independent: self.part_independent,
            opens,
            closes: Some(segment_elapsed),
            motion: std::mem::take(&mut self.motion),
        }
    }
}
