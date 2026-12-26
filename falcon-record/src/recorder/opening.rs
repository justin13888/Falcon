//! Where a session's recording starts (adr/0090).
//!
//! A session opens wherever the camera is in a group of pictures, and
//! nothing before the first keyframe decodes. [`Opening`] holds those frames
//! back until it is known whether they are worth keeping: a keyframe makes
//! them useless, and a camera that sends none is recorded with them.

use std::time::Duration;

use falcon_media::{FrameKind, MediaFrame};
use tracing::{info, warn};

/// A frame, and whether the gate saw motion in it.
#[derive(Debug)]
pub(super) struct Judged {
    pub(super) frame: MediaFrame,
    pub(super) motion: bool,
}

/// Holds a session's frames until its recording starts.
#[derive(Debug)]
pub(super) struct Opening {
    /// How much media to hold for a keyframe.
    longest: Duration,
    /// Frames from the session's first video frame on, in arrival order.
    held: Vec<Judged>,
    /// PTS of the first video frame held.
    held_from: Option<Duration>,
    /// PTS the recording starts at, once it has started.
    start: Option<Duration>,
    /// Whether the gate saw motion in video discarded at the keyframe.
    motion_before: bool,
    /// Whether [`begin`](Self::begin) was called.
    begun: bool,
}

impl Opening {
    /// Wait for a keyframe for `longest` of media.
    pub(super) fn new(longest: Duration) -> Self {
        Self {
            longest,
            held: Vec::new(),
            held_from: None,
            start: None,
            motion_before: false,
            begun: false,
        }
    }

    /// Take the session's next frame and return those to record now, in
    /// order. The first returned is the video frame the recording starts at.
    pub(super) fn admit(&mut self, frame: MediaFrame, motion: bool) -> Vec<Judged> {
        let is_video = matches!(frame.kind, FrameKind::Video(_));
        let mut judged = Judged { frame, motion };
        if is_video && judged.frame.is_keyframe {
            self.reach_keyframe(judged.frame.pts);
        }
        if let Some(start) = self.start {
            if is_video {
                // Motion seen while waiting is carried onto the keyframe, so
                // that retention keeps the footage that follows.
                judged.motion |= std::mem::take(&mut self.motion_before);
                let audio = std::mem::take(&mut self.held);
                return std::iter::once(judged).chain(audio).collect();
            }
            // Audio that plays before the video has no place on the
            // recording's clock, which starts with it.
            let plays = judged.frame.pts >= start;
            return plays.then_some(judged).into_iter().collect();
        }
        let Some(from) = self
            .held_from
            .or_else(|| is_video.then_some(judged.frame.pts))
        else {
            return Vec::new();
        };
        self.held_from = Some(from);
        let waited = judged.frame.pts.saturating_sub(from);
        self.held.push(judged);
        if waited < self.longest {
            return Vec::new();
        }
        warn!(
            waited_seconds = waited.as_secs_f64(),
            "the camera sent no keyframe; recording from its first frame"
        );
        self.release()
    }

    /// Whether this is the first call: the recording begins with it.
    pub(super) fn begin(&mut self) -> bool {
        !std::mem::replace(&mut self.begun, true)
    }

    /// The session is over: whatever is still held is all there is of it.
    pub(super) fn finish(&mut self) -> Vec<Judged> {
        self.release()
    }

    /// A video keyframe that plays at `pts` has come, and is the next frame
    /// to admit. Returns whether the recording starts at it: the video held
    /// is then discarded, whatever becomes of the keyframe, and audio that
    /// plays from it on waits to follow it.
    pub(super) fn reach_keyframe(&mut self, pts: Duration) -> bool {
        if self.start.is_some() {
            return false;
        }
        self.start = Some(pts);
        if let Some(from) = self.held_from {
            info!(
                frames = self.held.len(),
                seconds = pts.saturating_sub(from).as_secs_f64(),
                "recording starts at the first keyframe; what came before it does not decode"
            );
        }
        self.motion_before = self.held.iter().any(|h| h.motion);
        self.held
            .retain(|h| matches!(h.frame.kind, FrameKind::Audio(_)) && h.frame.pts >= pts);
        true
    }

    /// Start at the first video frame held, with every one.
    fn release(&mut self) -> Vec<Judged> {
        let Some(start) = self.held_from.filter(|_| self.start.is_none()) else {
            return Vec::new();
        };
        self.start = Some(start);
        let mut held = std::mem::take(&mut self.held);
        held.retain(|h| matches!(h.frame.kind, FrameKind::Video(_)) || h.frame.pts >= start);
        held
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use bytes::Bytes;
    use falcon_media::{AudioCodec, VideoCodec};
    use jiff::Timestamp;
    use proptest::prelude::*;

    use super::*;

    const LONGEST: Duration = Duration::from_secs(8);

    fn frame(kind: FrameKind, pts_ms: u64, is_keyframe: bool) -> MediaFrame {
        let pts = Duration::from_millis(pts_ms);
        MediaFrame {
            payload: Bytes::new(),
            kind,
            pts,
            dts: pts,
            is_keyframe,
            received_at: Timestamp::now(),
        }
    }

    const VIDEO: FrameKind = FrameKind::Video(VideoCodec::H264);
    const AUDIO: FrameKind = FrameKind::Audio(AudioCodec::Aac);

    /// Audio alone is not held: a camera whose video never comes must not
    /// fill memory with it.
    #[test]
    fn audio_before_any_video_is_not_held() {
        let mut opening = Opening::new(LONGEST);
        for ms in (0..60_000).step_by(20) {
            assert!(opening.admit(frame(AUDIO, ms, false), false).is_empty());
        }
        assert!(opening.held.is_empty());
        assert!(opening.finish().is_empty());
    }

    /// Video that stops while audio goes on ends the wait too.
    #[test]
    fn a_wait_ends_on_the_clock_of_whatever_still_arrives() {
        let mut opening = Opening::new(LONGEST);
        assert!(opening.admit(frame(VIDEO, 0, false), false).is_empty());
        let released = (20..=8000)
            .step_by(20)
            .map(|ms| opening.admit(frame(AUDIO, ms, false), false).len())
            .find(|n| *n > 0);
        assert_eq!(released, Some(401));
        assert_eq!(opening.admit(frame(AUDIO, 8020, false), false).len(), 1);
    }

    proptest! {
        /// Whatever the cadence, the keyframe interval and where the session
        /// opens: every video frame from the keyframe on is recorded, in
        /// order; none is lost without one; and no audio plays before the
        /// video does.
        #[test]
        fn nothing_that_plays_is_lost(
            frame_ms in 10u64..1500,
            gop in 1u64..400,
            opened_at in 0u64..400,
            count in 1u64..600,
            audio_lead_ms in 0u64..500,
            motion_at in 0u64..600,
        ) {
            let mut opening = Opening::new(LONGEST);
            let mut out = Vec::new();
            let mut key = None;
            for n in 0..count {
                let is_key = (n + opened_at) % gop == 0;
                if is_key && key.is_none() {
                    key = Some(n);
                }
                let ms = n * frame_ms;
                out.extend(opening.admit(frame(AUDIO, ms + audio_lead_ms, false), false));
                out.extend(opening.admit(frame(VIDEO, ms, is_key), n == motion_at));
            }
            out.extend(opening.finish());

            let waited_out = |n: u64| Duration::from_millis(n * frame_ms) >= LONGEST;
            let first = key.filter(|n| {
                // The frame or audio before the keyframe had not run out the wait.
                *n == 0
                    || !(waited_out(n - 1)
                        || Duration::from_millis(n * frame_ms + audio_lead_ms) >= LONGEST)
            });
            let from = first.unwrap_or(0) * frame_ms;
            let video: Vec<u128> = out
                .iter()
                .filter(|j| j.frame.kind == VIDEO)
                .map(|j| j.frame.pts.as_millis())
                .collect();
            let wanted: Vec<u128> = (0..count)
                .map(|n| n * frame_ms)
                .filter(|ms| *ms >= from)
                .map(u128::from)
                .collect();
            prop_assert_eq!(video, wanted);
            prop_assert_eq!(out[0].frame.kind, VIDEO);
            let audio = out.iter().filter(|j| j.frame.kind == AUDIO);
            prop_assert!(audio.clone().all(|j| j.frame.pts.as_millis() >= u128::from(from)));
            prop_assert_eq!(out.iter().any(|j| j.motion), motion_at < count);
        }
    }
}
