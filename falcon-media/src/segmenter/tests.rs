#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use bytes::Bytes;
use proptest::prelude::*;

use super::*;
use crate::frame::{FrameKind, VideoCodec};

fn video(pts_ms: u64, is_keyframe: bool) -> MediaFrame {
    MediaFrame {
        payload: Bytes::from_static(b"x"),
        kind: FrameKind::Video(VideoCodec::H264),
        pts: Duration::from_millis(pts_ms),
        dts: Duration::from_millis(pts_ms),
        is_keyframe,
        received_at: Timestamp::now(),
    }
}

/// Scenarios a discontinuity must survive, each one a defect found in
/// review of an earlier attempt at this code.
///
/// A hole is not evidence about how fast the camera runs, and an earlier
/// version folded the hole's own length into the interval estimate. That
/// single line made every later frame its own part (the estimate now
/// exceeded the part target on its own) and simultaneously blinded the
/// gap detector, so a second, larger hole was billed to a part verbatim —
/// the 300-second `EXT-X-PART` row this whole mechanism exists to stop.
#[test]
fn a_discontinuity_does_not_poison_what_follows_it() {
    let cfg = CutConfig {
        target: Duration::from_secs(2),
        max: Duration::from_secs(8),
        part: Some(Duration::from_millis(500)),
        ..CutConfig::default()
    };

    // A 3s hole mid-recording, then 60 ordinary 30fps frames.
    let mut buffer = SegmentCutter::new(cfg);
    let mut cuts = Vec::new();
    for i in 0..15u64 {
        if let Some(c) = buffer.push_frame(video(i * 33, i == 0)) {
            cuts.push(c);
        }
    }
    // A 3s hole: past the part target, but under `max`,
    // so it reaches the gap branch rather than the segment-overrun path.
    for i in 0..60u64 {
        let pts = 3_000 + 15 * 33 + i * 33;
        if let Some(c) = buffer.push_frame(video(pts, false)) {
            cuts.push(c);
        }
    }
    // Everything after the hole should still be cut at roughly the part
    // target. A single frame's worth is the signature of a poisoned
    // interval estimate: the predictor believes one more frame will
    // always overrun, so it cuts on every frame forever.
    let one_frame_parts = cuts
        .iter()
        .filter(|c| c.duration <= Duration::from_millis(40))
        .count();
    assert!(
        one_frame_parts <= 2,
        "a hole must not shrink every later part to a single frame; got {one_frame_parts} \
         one-frame parts out of {} ({:?})",
        cuts.len(),
        cuts.iter()
            .map(|c| c.duration.as_millis())
            .collect::<Vec<_>>(),
    );

    // Two holes: the second must still be recognised as a hole.
    let mut buffer = SegmentCutter::new(cfg);
    buffer.push_frame(video(0, true));
    for i in 1..10u64 {
        buffer.push_frame(video(i * 33, false));
    }
    buffer.push_frame(video(3_000, false));
    for i in 1..10u64 {
        buffer.push_frame(video(3_000 + i * 33, false));
    }
    let mut worst = Duration::ZERO;
    if let Some(c) = buffer.push_frame(video(20_000, false)) {
        worst = worst.max(c.duration);
    }
    assert!(
        worst < Duration::from_secs(5),
        "a second, larger hole was billed to a part: {worst:?}"
    );
}

/// A stall before any interval has been observed is still a stall.
#[test]
fn a_hole_at_the_very_start_of_a_recording_is_a_discontinuity() {
    let cfg = CutConfig {
        target: Duration::from_secs(2),
        max: Duration::from_secs(8),
        part: Some(Duration::from_millis(500)),
        ..CutConfig::default()
    };
    let mut buffer = SegmentCutter::new(cfg);
    buffer.push_frame(video(0, true));
    let cut = buffer
        .push_frame(video(300_000, false))
        .expect("a 5-minute stall must close something");
    assert!(
        cut.duration < Duration::from_secs(5),
        "the stall was billed to the part: {:?}",
        cut.duration
    );
}

/// A camera whose every frame is its own part must not emit an
/// `EXT-X-PART` row of length zero when a hole lands on a boundary.
#[test]
fn no_part_is_ever_zero_length() {
    let cfg = CutConfig {
        target: Duration::from_secs(2),
        max: Duration::from_secs(8),
        part: Some(Duration::from_millis(500)),
        ..CutConfig::default()
    };
    // 1 fps: each frame is its own part. Then a real gap.
    let mut buffer = SegmentCutter::new(cfg);
    let mut cuts = Vec::new();
    for i in 0..4u64 {
        if let Some(c) = buffer.push_frame(video(i * 1000, i == 0)) {
            cuts.push(c);
        }
    }
    if let Some(c) = buffer.push_frame(video(304_000, false)) {
        cuts.push(c);
    }
    for c in &cuts {
        assert!(
            c.duration > Duration::ZERO,
            "a zero-length part was emitted: {:?}",
            cuts.iter().map(|c| c.duration).collect::<Vec<_>>()
        );
    }
}

/// The parts of a segment must **tile** it: consecutive parts abut, and
/// their durations sum to the segment's own.
///
/// A property test rather than a fixture because the failures here are
/// rate-dependent and invisible to hand-picked numbers. An earlier cut
/// rule clamped an over-long part back to its last frame, which held a
/// ceiling but silently dropped the media time between that frame and
/// the next — on a 30 fps stream with an occasional dropped frame it lost
/// 18% of the segment. An LL-HLS player derives the live edge from parts
/// tiling their segment, so that drift is the defect, not a rounding
/// detail. `target` is deliberately short so the
/// property actually exercises segment closes; a long one made an earlier
/// version of this test step over the segment-close path entirely, which
/// is exactly where a conformance bug was hiding.
#[test]
fn a_segments_parts_tile_it_exactly() {
    proptest!(|(
        fps in 1u64..61,
        part_ms in 100u64..2001,
        frames in 4usize..300,
        keyframe_every in 2usize..40,
        // Real streams are not metronomes. Dropped frames, a rate that
        // halves under low light, and outright holes are all ordinary,
        // and each one has broken a previous version of this cutter — a
        // property that generates only uniform intervals cannot see any
        // of them.
        drop_every in 3usize..40,
        slow_after in 2usize..300,
        hole_at in 2usize..300,
    )| {
        let cfg = CutConfig {
            target: Duration::from_secs(2),
            max: Duration::from_secs(4),
            part: Some(Duration::from_millis(part_ms)),
        ..CutConfig::default()
        };
        let mut buffer = SegmentCutter::new(cfg);
        let interval_us = 1_000_000 / fps;
        let mut open = Duration::ZERO;
        let mut pts_us: u64 = 0;
        for i in 0..frames {
            if i > 0 {
                // Halve the rate partway through, drop the occasional
                // frame, and punch one real hole.
                let step = if i >= slow_after { interval_us * 2 } else { interval_us };
                pts_us += if i % drop_every == 0 { step * 2 } else { step };
                if i == hole_at {
                    pts_us += 30_000_000;
                }
            }
            let pts_ms = pts_us / 1000;
            let Some(cut) = buffer.push_frame(video(pts_ms, i % keyframe_every == 0)) else {
                continue;
            };
            // A contiguous stream never produces an empty part: one
            // frame is the floor, and a zero-length EXT-X-PART row is
            // meaningless to a player.
            prop_assert!(
                cut.duration > Duration::ZERO,
                "zero-duration part at {fps} fps with a {part_ms}ms target",
            );
            open += cut.duration;
            if let Some(segment) = cut.closes {
                prop_assert_eq!(
                    open, segment,
                    "parts summing {:?} do not tile their {:?} segment at {} fps",
                    open, segment, fps,
                );
                open = Duration::ZERO;
            }
        }
    });
}

/// `cameras.*.llhls` defaults off, and `config.rs` justifies that default
/// by promising the stored bytes do not change: "the recorder emits
/// exactly one part per segment, which is byte-identical to the
/// pre-LL-HLS output". That promise is what makes the flag safe to
/// default off and flip on later, so it is worth a test rather than a
/// comment — footage that is already written cannot be re-recorded.
#[test]
fn a_camera_not_serving_ll_hls_stores_one_fragment_per_segment() {
    // A GOP is rarely an exact multiple of the segment target: 25 fps
    // with a 60-frame GOP is 2.4 s against a 2 s target, and is an
    // ordinary surveillance setting rather than a corner case.
    for (fps, gop) in [(30u64, 45usize), (25, 60), (30, 60), (15, 45)] {
        // Exactly what `camera_registry` builds when `llhls = false`.
        let cfg = CutConfig {
            target: Duration::from_secs(2),
            part: None,
            ..CutConfig::default()
        };
        let mut buffer = SegmentCutter::new(cfg);
        let interval_us = 1_000_000 / fps;
        let mut parts_in_segment = 0usize;
        for i in 0..(fps as usize * 12) {
            let pts_ms = (i as u64 * interval_us) / 1000;
            let Some(cut) = buffer.push_frame(video(pts_ms, i % gop == 0)) else {
                continue;
            };
            parts_in_segment += 1;
            if cut.closes.is_some() {
                assert_eq!(
                    parts_in_segment, 1,
                    "a camera with LL-HLS off stored a segment of {parts_in_segment} \
                     fragments at {fps} fps with a {gop}-frame GOP; every fragment past \
                     the first is a moof+mdat the pre-LL-HLS recorder never wrote",
                );
                parts_in_segment = 0;
            }
        }
    }
}

/// `max_interval` is the cadence estimate the part cutter predicts with.
/// It only ever rises, and it spans the whole recording, so one bad
/// interval is remembered forever: every later part is cut early by that
/// much, and once the estimate reaches the part target the cutter emits
/// one part per frame for the rest of the run. That is a `moof` per frame
/// in the stored object and an `EXT-X-PART` row per frame in the
/// playlist, each far under the `PART-TARGET` the playlist advertises.
///
/// Both shapes of bad interval are covered: a stutter just under the gap
/// bar, which is absorbed into the estimate, and a real hole, which
/// [stream/hls.md] says the estimate is "never updated from".
#[test]
fn a_stutter_does_not_permanently_destroy_the_part_cadence() {
    // 30 fps with a 2 s segment target and a 0.5 s part target. The
    // nominal cadence is whatever an undisturbed run produces; what must
    // not change is that a hiccup changes it.
    let cadence = |hiccup_ms: u64| {
        let cfg = CutConfig {
            target: Duration::from_secs(2),
            part: Some(Duration::from_millis(500)),
            ..CutConfig::default()
        };
        let mut buffer = SegmentCutter::new(cfg);
        let mut pts_us: u64 = 0;
        let mut parts = 0usize;
        let mut per_segment = Vec::new();
        for i in 0..300 {
            if i > 0 {
                pts_us += 33_333;
                if i == 45 {
                    pts_us += hiccup_ms * 1000;
                }
            }
            let Some(cut) = buffer.push_frame(video(pts_us / 1000, i % 60 == 0)) else {
                continue;
            };
            parts += 1;
            if cut.closes.is_some() {
                per_segment.push(parts);
                parts = 0;
            }
        }
        per_segment
    };

    let undisturbed = cadence(0);
    let steady = *undisturbed.last().expect("the run closes segments");
    assert!(
        undisturbed[1..].iter().all(|&n| n == steady),
        "the undisturbed run must itself be steady, got {undisturbed:?}",
    );
    for hiccup_ms in [400u64, 30_000] {
        let observed = cadence(hiccup_ms);
        // A hiccup adds media time, so the run may close a different
        // number of segments. The segment holding the hiccup is also
        // allowed to be odd. What must not differ is the cadence every
        // segment after it settles at.
        assert!(
            observed[2..].iter().all(|&n| n == steady),
            "a {hiccup_ms}ms hiccup outlived its own segment: ran {observed:?}, \
             expected {steady} parts per segment after it as in {undisturbed:?}",
        );
    }
}

/// The hole bar is "three times the widest interval seen", and before any
/// interval has been seen there is no yardstick so a tighter bootstrap
/// bar of four part targets applies. Resetting the cadence estimate at
/// each segment therefore re-arms that bootstrap bar once per segment —
/// and for any camera slower than about two thirds of its part target the
/// bootstrap bar is *tighter* than the learned one, so an ordinary slow
/// frame at the head of a segment is misread as a hole: a spurious
/// discontinuity and a segment cut far short of its target.
#[test]
fn a_slow_camera_keeps_its_cadence_across_a_segment_boundary() {
    // 1 fps against a 0.5 s part target. The stuttering frame arrives
    // 2.5 s after its predecessor: two and a half times this camera's own
    // interval, inside its 3 s learned hole bar but outside the 2 s
    // bootstrap bar. It lands on the first interval of a fresh segment,
    // which is the only place the bootstrap bar can apply mid-stream.
    let cfg = CutConfig {
        target: Duration::from_secs(2),
        part: Some(Duration::from_millis(500)),
        ..CutConfig::default()
    };
    let mut buffer = SegmentCutter::new(cfg);
    let mut pts_ms: u64 = 0;
    let mut closed = Vec::new();
    for i in 0..12 {
        if i > 0 {
            pts_ms += 1_000;
            if i == 3 {
                pts_ms += 1_500;
            }
        }
        if let Some(cut) = buffer.push_frame(video(pts_ms, i % 2 == 0))
            && let Some(segment) = cut.closes
        {
            closed.push(segment);
        }
    }
    assert!(
        closed.iter().all(|d| *d >= cfg.target),
        "a slow frame was misread as a hole and cut a segment short: {closed:?}",
    );
}

/// A motion gate that closes leaves a hole in PTS. That hole is not
/// media any part contains, so it must not be billed to one — before
/// this was fixed a camera idle for five minutes published
/// `EXT-X-PART:DURATION=300.000` under a PART-TARGET of 0.5.
#[test]
fn a_gating_gap_is_not_billed_to_the_part_that_spans_it() {
    let cfg = CutConfig {
        target: Duration::from_secs(3600),
        max: Duration::from_secs(7200),
        part: Some(Duration::from_millis(500)),
        ..CutConfig::default()
    };
    let mut buffer = SegmentCutter::new(cfg);
    // Two frames, then the gate shuts for five minutes, then it reopens.
    buffer.push_frame(video(0, true));
    buffer.push_frame(video(100, false));
    let cut = buffer
        .push_frame(video(300_100, false))
        .expect("the gap must close the open part");
    assert!(
        cut.duration <= cfg.part.unwrap(),
        "a 5-minute gating gap was billed to the part: {:?}",
        cut.duration
    );
    assert_eq!(
        cut.duration,
        Duration::from_millis(200),
        "the part spans the frames it holds plus the last one's display \
         time — ending exactly on the final PTS would emit a zero-length \
         part whenever a hole landed on a part boundary"
    );
    assert!(
        cut.closes.is_some(),
        "a discontinuity closes the segment, not just the part: an EXTINF \
         spanning the hole could not be tiled by parts that exclude it"
    );
}
/// A cut carries the motion of the frames it holds, never of the frame
/// that triggered it, which opens the next part.
#[test]
fn a_cut_carries_the_motion_of_its_own_frames() {
    let cfg = CutConfig {
        target: Duration::from_millis(40),
        ..CutConfig::default()
    };
    let mut buffer = SegmentCutter::new(cfg);
    // Segment 0: frames 0..40 ms, motion on the 20 ms frame.
    for (pts, motion) in [(0, false), (10, false), (20, true), (30, false)] {
        assert!(buffer.push(video(pts, pts == 0), motion).is_none());
    }
    // The 40 ms keyframe cuts segment 0 and opens segment 1 with motion.
    let cut = buffer.push(video(40, true), true).unwrap();
    assert!(cut.motion, "segment 0 held the 20 ms frame's motion");
    for pts in [50, 60, 70] {
        assert!(buffer.push(video(pts, false), false).is_none());
    }
    let cut = buffer.push(video(80, true), false).unwrap();
    assert!(cut.motion, "segment 1 opened on the motion frame");
    let tail = buffer.drain().unwrap();
    assert!(!tail.motion, "segment 2 saw no motion");
}
