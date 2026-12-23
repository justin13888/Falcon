//! Cuts one camera's frames into segments on keyframe boundaries, and a
//! segment into parts when asked. The recorder cuts whole segments with it
//! and the live path cuts LL-HLS parts, each with its own [`CutConfig`].

use std::time::Duration;

use jiff::Timestamp;
use tracing::warn;

use crate::frame::MediaFrame;

/// How long the segments and parts a [`SegmentCutter`] cuts are.
#[derive(Debug, Clone, Copy)]
pub struct CutConfig {
    /// Target segment length, measured in media time (PTS delta, not wall
    /// clock): a segment ends at the first keyframe once it reaches this.
    pub target: Duration,
    /// Longest a segment gets before it is cut without a keyframe.
    pub max: Duration,
    /// Target length of one part, or `None` to cut whole segments only.
    pub part: Option<Duration>,
}

impl Default for CutConfig {
    fn default() -> Self {
        Self {
            target: Duration::from_secs(2),
            max: Duration::from_secs(8),
            part: None,
        }
    }
}

/// Buffers a camera's frames and says when a segment, or a part of one,
/// ends.
#[derive(Debug)]
pub struct SegmentCutter {
    cfg: CutConfig,
    frames: Vec<MediaFrame>,
    /// Parallel audio buffer (stream/recording.md "Audio track"): audio
    /// frames accumulate here and, at a cut, whichever fall inside the
    /// emitted segment's PTS span ride out with it. Audio never influences
    /// the cut decision.
    audio: Vec<MediaFrame>,
    started_at: Option<Timestamp>,
    started_on_keyframe: bool,
    /// PTS of the open segment's first video frame.
    first_pts: Option<Duration>,
    /// PTS of the open *part*'s first video frame.
    part_first_pts: Option<Duration>,
    /// The open part starts on a keyframe.
    part_independent: bool,
    /// PTS of the last video frame accepted into the open segment.
    ///
    /// Two things need it, both of them about the part row Falcon publishes.
    /// A part's media duration runs to where the *next* part begins, so the
    /// cut has to be taken one frame early to keep that span inside
    /// `PART-TARGET` ([stream/hls.md] `EXT-X-PART-INF`, RFC 8216bis
    /// §4.4.4.9); predicting where the next frame lands needs the previous
    /// interval. And a motion gate that skips frames leaves a hole in PTS
    /// that is not media this part contains, so a part must be closed at the
    /// last frame it actually holds rather than stretched across the gap.
    last_pts: Option<Duration>,
    /// Largest inter-frame interval seen so far in this recording.
    ///
    /// Two jobs, and both need it to span the whole recording rather than
    /// reset per part. It is the predictor for "would one more frame carry
    /// this part past `PART-TARGET`", which has to use the *worst* interval:
    /// integer-millisecond PTS makes a nominally constant rate alternate —
    /// 28 fps lands on 35, 36, 36, 35 — so a predictor holding the last
    /// value picks 35 exactly when the next gap is 36. A per-part estimate
    /// restarts at zero every few frames and is wrong precisely when a cut
    /// is imminent.
    ///
    /// It is also the yardstick for what counts as a *discontinuity*. A
    /// slow camera is not a gap: at 1 fps every interval exceeds a 0.5 s
    /// part target, and treating those as holes emitted one zero-duration
    /// part per frame.
    max_interval: Duration,
    /// The most recent ordinary (non-hole) interval, carried across segment
    /// boundaries so a fresh segment starts from this camera's known cadence
    /// rather than from no yardstick at all.
    last_interval: Duration,
    /// A segment is accumulating. Distinct from `frames.is_empty()`, which
    /// is momentarily true mid-segment right after a part boundary.
    segment_open: bool,
    /// The gate saw motion in one of `frames`.
    motion: bool,
}

/// One fragment to mux: the frames accumulated since the previous part
/// boundary, and where the part sits in its segment ([stream/hls.md]
/// `EXT-X-PART`). Without a part target every cut is a whole segment, which
/// both opens and closes.
#[derive(Debug)]
pub struct PartCut {
    pub frames: Vec<MediaFrame>,
    /// This part's own media duration.
    pub duration: Duration,
    /// The part starts on a keyframe and is therefore independently
    /// decodable (`INDEPENDENT=YES`).
    pub independent: bool,
    /// Set when this part opens a segment.
    pub opens: Option<SegmentOpen>,
    /// Set when this part closes its segment, carrying the segment's
    /// total media duration.
    pub closes: Option<Duration>,
    /// The gate saw motion in one of its frames.
    pub motion: bool,
}

/// The segment-level facts fixed at the moment its first part opens.
#[derive(Debug, Clone, Copy)]
pub struct SegmentOpen {
    pub started_at: Timestamp,
    pub starts_on_keyframe: bool,
}

impl SegmentCutter {
    #[must_use]
    pub fn new(cfg: CutConfig) -> Self {
        Self {
            cfg,
            frames: Vec::with_capacity(120),
            audio: Vec::new(),
            started_at: None,
            started_on_keyframe: false,
            first_pts: None,
            part_first_pts: None,
            part_independent: false,
            last_pts: None,
            max_interval: Duration::ZERO,
            last_interval: Duration::ZERO,
            segment_open: false,
            motion: false,
        }
    }

    /// Buffer an audio frame alongside the open video segment. Audio is
    /// carried by video segments; while no segment is open (before the first
    /// video frame of a recording, or after a stall closed one) the frame is
    /// dropped — there is nowhere durable for it (stream/recording.md
    /// "Audio track").
    pub fn push_audio(&mut self, frame: MediaFrame) {
        if !self.segment_open {
            return;
        }
        self.audio.push(frame);
    }

    /// Split the audio buffer at the cut boundary: frames with `pts <
    /// boundary` belong to the emitted fragment, the rest to the next one. An
    /// audio frame straddling the boundary belongs to the fragment containing
    /// its `pts` (stream/recording.md "Audio track"). Parts partition audio
    /// by the same rule segments do, only at a finer boundary.
    fn take_audio_before(&mut self, boundary: Duration) -> Vec<MediaFrame> {
        let (out, keep) = std::mem::take(&mut self.audio)
            .into_iter()
            .partition(|a| a.pts < boundary);
        self.audio = keep;
        out
    }

    /// Begin a segment (and its first part) at `frame`.
    fn open_segment(&mut self, frame: &MediaFrame) {
        // The cadence estimate describes the segment being cut, not the
        // recording: carrying the running maximum across segments meant one
        // stutter was remembered until the stream ended. It is re-seeded from
        // this camera's most recent ordinary interval rather than zeroed,
        // because zero is not "no stutter", it is "no yardstick" — and the
        // bootstrap bar that stands in for a missing yardstick is the tighter
        // of the two for any camera slower than about two thirds of its part
        // target, which turned an ordinary slow frame into a hole once per
        // segment.
        self.max_interval = self.last_interval;
        self.started_at = Some(frame.received_at);
        self.started_on_keyframe = frame.is_keyframe;
        self.first_pts = Some(frame.pts);
        self.part_first_pts = Some(frame.pts);
        self.part_independent = frame.is_keyframe;
        self.last_pts = Some(frame.pts);
        self.segment_open = true;
    }

    /// The segment-open facts, consumed by whichever part opens the segment.
    fn take_open(&mut self, first_part: bool) -> Option<SegmentOpen> {
        first_part.then(|| SegmentOpen {
            started_at: self.started_at.unwrap_or_else(Timestamp::now),
            starts_on_keyframe: self.started_on_keyframe,
        })
    }

    /// Mark the part being cut as holding motion.
    pub fn mark_motion(&mut self) {
        self.motion = true;
    }

    /// Buffer a video frame the gate judged (`motion`). A cut never holds
    /// the frame that triggers it, which opens the next part, so the cut
    /// carries the motion of the frames before it.
    pub fn push(&mut self, frame: MediaFrame, motion: bool) -> Option<PartCut> {
        let before = self.motion;
        match self.push_frame(frame) {
            Some(mut cut) => {
                cut.motion = before;
                self.motion = motion;
                Some(cut)
            }
            None => {
                self.motion |= motion;
                None
            }
        }
    }

    fn push_frame(&mut self, frame: MediaFrame) -> Option<PartCut> {
        if !self.segment_open {
            self.open_segment(&frame);
            self.frames.push(frame);
            return None;
        }

        let segment_elapsed = self
            .first_pts
            .map(|first| frame.pts.saturating_sub(first))
            .unwrap_or_default();
        let interval = self
            .last_pts
            .map(|last| frame.pts.saturating_sub(last))
            .unwrap_or_default();
        // A discontinuity — a motion gate that was closed, or a stream that
        // stalled — is media that does not exist, so it belongs to no part:
        // the open part ends at the last frame it actually holds. Without
        // this a camera idle for five minutes publishes
        // `EXT-X-PART:DURATION=300.000`.
        //
        // Measured against how fast this camera actually runs, never against
        // the part target: at 1 fps every interval exceeds a 0.5 s target,
        // and calling those holes emitted one zero-duration part per frame.
        // A hole is three times the worst interval seen *and* longer than a
        // part. Until an interval has been seen at all there is no yardstick
        // and nothing is a gap.
        // Three times the widest interval seen, floored at a whole part. Before
        // any interval has been seen there is no yardstick, so a hole has to
        // clear four part targets to count — enough that a camera slower than
        // its part target is not mistaken for a stalled one on its very first
        // interval, while a genuine stall at the head of a recording still
        // registers.
        // With LL-HLS off there is no part target, but a hole is still a
        // hole: a gated camera's idle period must not be billed to the
        // segment's only fragment. The segment target stands in as the
        // yardstick there.
        let gap_yardstick = self.cfg.part.unwrap_or(self.cfg.target);
        let gap = if self.max_interval.is_zero() {
            interval > gap_yardstick * 4
        } else {
            interval > gap_yardstick.max(self.max_interval * 3)
        };
        // The hole ends the last frame's display, one typical interval after
        // its PTS — not at the PTS itself, which would emit a zero-length
        // `EXT-X-PART` row whenever the hole landed on a part boundary.
        let frame_display = if self.max_interval.is_zero() {
            interval.min(gap_yardstick)
        } else {
            self.max_interval
        };
        let part_boundary = if gap {
            self.last_pts
                .map_or(frame.pts, |last| last.saturating_add(frame_display))
        } else {
            frame.pts
        };
        let part_elapsed = self
            .part_first_pts
            .map(|first| part_boundary.saturating_sub(first))
            .unwrap_or_default();
        // The part currently accumulating is the segment's first iff no
        // earlier part has been emitted, which is exactly "the segment's
        // start is still this part's start".
        let first_part = self.first_pts == self.part_first_pts;

        // A discontinuity ends the segment, not merely the open part. A
        // segment whose `EXTINF` spans a hole cannot be tiled by parts that
        // exclude it, and it reports a duration no player can reconcile with
        // `TARGETDURATION`. Closing here is what `EXT-X-DISCONTINUITY` is
        // for, and it leaves every segment's parts summing to its own length.
        if gap && !self.frames.is_empty() {
            let segment_elapsed = self
                .first_pts
                .map(|first| part_boundary.saturating_sub(first))
                .unwrap_or_default();
            let cut = self.close_segment(segment_elapsed, part_elapsed, part_boundary, first_part);
            self.open_segment(&frame);
            self.frames.push(frame);
            return Some(cut);
        }

        // The cut decision: we want to cut on a keyframe BOUNDARY, so we
        // cut BEFORE adding the keyframe if the segment has reached target.
        if segment_elapsed >= self.cfg.target && frame.is_keyframe {
            let cut = self.close_segment(segment_elapsed, part_elapsed, frame.pts, first_part);
            self.open_segment(&frame);
            self.frames.push(frame);
            return Some(cut);
        }

        // Safety: also cut if max duration exceeded, even without a keyframe.
        if segment_elapsed >= self.cfg.max {
            warn!(
                "cutting segment without keyframe after {:.1}s",
                segment_elapsed.as_secs_f32()
            );
            let cut = self.close_segment(segment_elapsed, part_elapsed, frame.pts, first_part);
            self.open_segment(&frame);
            self.frames.push(frame);
            return Some(cut);
        }

        // Part boundary: the same cut-before-the-frame rule, one level down.
        // A part never re-seeds with the frame that triggered it; that frame
        // simply opens the next part.
        //
        // Where this differs from the segment rule is that the emitted
        // duration is a *promise*: `PART-TARGET` advertises a ceiling every
        // `EXT-X-PART` row must honour (RFC 8216bis §4.4.4.9, "MUST be less
        // than or equal to"). A part's span runs to where the next part
        // starts, so cutting once the span has already reached the target
        // always overshoots by whatever the frame interval is — invisible at
        // 20/25/30 fps where 0.5 s divides evenly, a violation at 15 fps
        // (0.533) or 12.5 fps (0.560). So the cut is taken one frame early:
        // if landing another frame would carry the span past the target,
        // this part ends here instead.
        // Outside a discontinuity the cut always lands on `frame.pts`, so
        // consecutive parts abut and their durations sum to the segment's.
        // Clamping a contiguous part back to its last frame would keep the
        // ceiling but silently drop the media time between them, and an
        // LL-HLS player derives the live edge from parts tiling the segment.
        // Conformance is not this function's to guarantee alone: the
        // assembler advertises a `PART-TARGET` that covers what was actually
        // published ([stream/hls.md] `EXT-X-PART-INF`), so an interval that
        // outruns the estimate widens the promise instead of breaking it.
        if let Some(part_target) = self.cfg.part {
            // Clamped to the target: an estimate at or above it makes
            // `predicted` exceed the target for every frame past the first,
            // which is one part per frame. A camera genuinely slower than its
            // part target still gets one frame per part — that is honest —
            // but a hiccup must not put a fast camera there.
            let estimate = self.max_interval.max(interval).min(part_target);
            let predicted = part_elapsed + estimate;
            if !self.frames.is_empty() && predicted > part_target {
                let audio_out = self.take_audio_before(part_boundary);
                let mut frames_out = std::mem::take(&mut self.frames);
                frames_out.extend(audio_out);
                let cut = PartCut {
                    frames: frames_out,
                    duration: part_elapsed,
                    independent: self.part_independent,
                    opens: self.take_open(first_part),
                    closes: None,
                    motion: false,
                };
                self.part_first_pts = Some(frame.pts);
                self.part_independent = frame.is_keyframe;
                self.last_pts = Some(frame.pts);
                self.last_interval = interval;
                self.max_interval = self.max_interval.max(interval);
                self.frames.push(frame);
                return Some(cut);
            }
        }

        self.last_pts = Some(frame.pts);
        // Both sites are reached only when this frame is not a hole — a hole
        // returns above, having closed the segment — so the estimate is
        // already never learned from one, as [stream/hls.md] says.
        self.last_interval = interval;
        self.max_interval = self.max_interval.max(interval);
        self.frames.push(frame);
        None
    }

    /// Close the open segment at `boundary`, emitting its final part.
    fn close_segment(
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

#[cfg(test)]
mod tests;
