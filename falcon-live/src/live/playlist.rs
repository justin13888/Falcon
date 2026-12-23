//! The live stream's playlists, and the blocking reload LL-HLS holds one
//! with (RFC 8216bis §6.2.5.2).

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use falcon_media::CutConfig;

use super::{HOLD, LivePart, LiveSegment, LiveStream, START, State, WINDOW_SEGMENTS};

/// Complete segments whose parts are listed beside them. RFC 8216bis wants
/// parts listed for three target durations behind the live edge.
const PART_SEGMENTS: usize = 3;

/// How far past the current part a blocking reload may point, in parts of
/// the target length over the longest segment, doubled for parts a slow or
/// uneven camera cuts short.
fn max_part_index(part: Duration) -> u64 {
    let parts = CutConfig::default().max.as_millis() / part.as_millis().max(1);
    u64::try_from(parts)
        .unwrap_or(u64::MAX)
        .saturating_mul(2)
        .max(4)
}

/// The outcome of a media playlist request.
#[derive(Debug, PartialEq, Eq)]
pub enum Reload {
    Playlist(String),
    /// The request's directives are not ones this playlist can meet.
    Invalid(&'static str),
    /// The media asked for did not arrive in time.
    TimedOut,
}

impl LiveStream {
    /// The media playlist, once it holds what `_HLS_msn` and `_HLS_part`
    /// ask for, or without them once it holds anything to play.
    pub async fn media_playlist(&self, msn: Option<u64>, part: Option<u64>) -> Reload {
        let Some(msn) = msn else {
            if part.is_some() {
                return Reload::Invalid("_HLS_part requires _HLS_msn");
            }
            return self.first_playlist().await;
        };
        let Some(part_target) = self.config.part else {
            return Reload::Invalid("this stream is not low-latency HLS");
        };
        if part.is_some_and(|p| p > max_part_index(part_target)) {
            return Reload::Invalid("_HLS_part is beyond the parts a segment can hold");
        }
        // Up to the segment after the one being cut; naming a later one
        // would park the request for the whole hold.
        if msn > self.state.lock().next_msn.saturating_add(1) {
            return Reload::Invalid("_HLS_msn is beyond the next segment");
        }
        let reached = |s: &State| match s.segment(msn) {
            // A part past a complete segment's last is the next segment's
            // first, and asking for the segment alone means all of it.
            Some(segment) => {
                segment.duration.is_some() || part.is_some_and(|p| (segment.parts.len() as u64) > p)
            }
            // Not cut yet, or already gone.
            None => msn < s.next_msn && !s.segments.is_empty(),
        };
        self.wait(HOLD, |s| reached(s).then(|| self.render(s)))
            .await
            .map_or(Reload::TimedOut, Reload::Playlist)
    }

    async fn first_playlist(&self) -> Reload {
        self.wait(START, |s| {
            let playable = s
                .segments
                .iter()
                .any(|seg| seg.duration.is_some() || self.low_latency());
            playable.then(|| self.render(s))
        })
        .await
        .map_or(Reload::TimedOut, Reload::Playlist)
    }

    fn render(&self, state: &State) -> String {
        let complete = state
            .segments
            .iter()
            .filter(|s| s.duration.is_some())
            .count();
        let listed: Vec<&LiveSegment> = state
            .segments
            .iter()
            .skip(complete.saturating_sub(WINDOW_SEGMENTS))
            .filter(|s| s.duration.is_some() || self.low_latency())
            .collect();
        // The oldest segment whose parts are listed.
        let parts_from = listed.len().saturating_sub(
            PART_SEGMENTS + usize::from(state.open().is_some() && self.low_latency()),
        );
        let with_parts = |i: usize| -> &[LivePart] {
            match listed.get(i) {
                Some(segment) if self.low_latency() && i >= parts_from => &segment.parts,
                _ => &[],
            }
        };

        let mut out = String::with_capacity(2048);
        out.push_str("#EXTM3U\n#EXT-X-VERSION:6\n");
        // Untrue only for a camera whose keyframes are so far apart that a
        // segment had to end without one.
        if listed.iter().all(|s| s.independent) {
            out.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
        }
        let _ = writeln!(out, "#EXT-X-TARGETDURATION:{}", state.target_seconds);
        if let Some(configured) = self.config.part {
            // A part may not exceed PART-TARGET, and a camera slower than
            // the configured length cannot cut one that short.
            let widest = (0..listed.len())
                .flat_map(with_parts)
                .map(|p| p.duration)
                .max()
                .unwrap_or_default();
            let target = configured.max(widest).as_secs_f64();
            let _ = writeln!(
                out,
                "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK={:.3}",
                target * 3.0
            );
            let _ = writeln!(out, "#EXT-X-PART-INF:PART-TARGET={target:.3}");
        }
        let first = listed.first();
        let _ = writeln!(
            out,
            "#EXT-X-MEDIA-SEQUENCE:{}",
            first.map_or(state.next_msn, |s| s.msn)
        );
        let _ = writeln!(
            out,
            "#EXT-X-DISCONTINUITY-SEQUENCE:{}",
            first.map_or(state.discontinuities, |s| s.discontinuities)
        );

        let mut epoch = None;
        for (i, segment) in listed.iter().enumerate() {
            if !epoch.is_some_and(|e| Arc::ptr_eq(e, &segment.epoch)) {
                if epoch.is_some() {
                    out.push_str("#EXT-X-DISCONTINUITY\n");
                }
                let _ = writeln!(out, "#EXT-X-MAP:URI=\"init/{}.mp4\"", segment.epoch.id);
                epoch = Some(&segment.epoch);
            }
            let _ = writeln!(out, "#EXT-X-PROGRAM-DATE-TIME:{:.3}", segment.started_at);
            for (index, part) in with_parts(i).iter().enumerate() {
                let _ = writeln!(
                    out,
                    "#EXT-X-PART:DURATION={:.3},URI=\"parts/{}.{index}.m4s\"{}",
                    part.duration.as_secs_f64(),
                    segment.msn,
                    if part.independent {
                        ",INDEPENDENT=YES"
                    } else {
                        ""
                    },
                );
            }
            if let Some(duration) = segment.duration {
                let _ = writeln!(
                    out,
                    "#EXTINF:{:.3},\nsegments/{}.m4s",
                    duration.as_secs_f64(),
                    segment.msn
                );
            }
        }
        if self.low_latency() {
            let (msn, index) = state.next_part();
            let _ = writeln!(
                out,
                "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"parts/{msn}.{index}.m4s\""
            );
        }
        out
    }
}
