#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::time::Duration;

use proptest::prelude::*;

use super::*;
use crate::analysis::test_stream::moving_square_stream;

fn pts(frame: usize, fps: u64) -> Duration {
    Duration::from_millis(frame as u64 * 1000 / fps)
}

/// One decoder carries reference state across access units: every P-frame
/// after the first IDR decodes, which a decoder rebuilt per access unit
/// cannot do.
#[test]
fn one_decoder_decodes_every_p_frame() {
    let stream = moving_square_stream(64, 48, 12, 8, |i| Some((i * 4, 8)));
    let mut decoder = SubstreamDecoder::new().unwrap();
    let mut decoded = 0;
    for (i, au) in stream.iter().enumerate() {
        if let Some(frame) = decoder.decode(au, pts(i, 10), true).unwrap() {
            assert_eq!((frame.width(), frame.height()), (64, 48));
            assert_eq!(frame.pts(), pts(i, 10));
            decoded += 1;
        }
    }
    assert_eq!(decoded, stream.len());
}

/// The decoded luma tracks the encoded square: the bright block is where the
/// stream put it in that frame.
#[test]
fn decoded_luma_follows_the_moving_square() {
    let stream = moving_square_stream(64, 48, 6, 8, |i| Some((i * 8, 16)));
    let mut decoder = SubstreamDecoder::new().unwrap();
    for (i, au) in stream.iter().enumerate() {
        let frame = decoder.decode(au, pts(i, 10), true).unwrap().unwrap();
        let centre = (16 + 4) * 64 + i * 8 + 4;
        assert!(
            frame.luma()[centre] > 200,
            "frame {i}: square centre luma {}",
            frame.luma()[centre]
        );
    }
}

/// Skipped frames still advance the decoder: keeping only every third frame
/// decodes the kept ones correctly.
#[test]
fn unkept_access_units_still_advance_the_decoder() {
    let stream = moving_square_stream(64, 48, 9, 8, |i| Some((i * 6, 16)));
    let mut decoder = SubstreamDecoder::new().unwrap();
    for (i, au) in stream.iter().enumerate() {
        let keep = i % 3 == 2;
        let out = decoder.decode(au, pts(i, 10), keep).unwrap();
        assert_eq!(out.is_some(), keep, "frame {i}");
        if let Some(frame) = out {
            let centre = (16 + 4) * 64 + i * 6 + 4;
            assert!(frame.luma()[centre] > 200, "frame {i}");
        }
    }
}

#[test]
fn corrupt_input_is_an_error_not_a_panic() {
    let mut decoder = SubstreamDecoder::new().unwrap();
    let err = decoder
        .decode(&[0, 0, 0, 1, 0xff, 0xde, 0xad], Duration::ZERO, true)
        .unwrap_err();
    assert!(matches!(err, CvError::NalDecode(_)), "{err:?}");
}

#[test]
fn sampler_admits_the_target_rate_from_a_faster_stream() {
    let mut sampler = FrameSampler::new(5.0);
    let admitted = (0..300).filter(|&i| sampler.admit(pts(i, 30))).count();
    // 10 s of 30 fps sampled at 5 fps; the slack may admit the frame just
    // before the next grid point at the end of the run.
    assert!((50..=51).contains(&admitted), "admitted {admitted}");
}

#[test]
fn sampler_restarts_when_the_clock_runs_backwards() {
    let mut sampler = FrameSampler::new(1.0);
    assert!(sampler.admit(Duration::from_secs(100)));
    assert!(!sampler.admit(Duration::from_millis(100_500)));
    // A reconnect restarts pts near zero: the next frame is admitted.
    assert!(sampler.admit(Duration::from_millis(40)));
}

#[test]
fn sampler_never_bursts_after_a_gap() {
    let mut sampler = FrameSampler::new(5.0);
    assert!(sampler.admit(Duration::ZERO));
    assert!(sampler.admit(Duration::from_secs(10)));
    assert!(!sampler.admit(Duration::from_millis(10_100)));
    assert!(sampler.admit(Duration::from_millis(10_200)));
}

/// A lower rate spaces frames out from the last one admitted, less the
/// slack of a quarter interval any rate has, and raising it again returns to
/// the original grid.
#[test]
fn sampler_changes_rate_without_an_extra_frame() {
    let mut sampler = FrameSampler::new(5.0);
    let mut admitted = Vec::new();
    for ms in (0..6_000).step_by(100) {
        match ms {
            1_100 => sampler.set_fps(1.0),
            4_100 => sampler.set_fps(5.0),
            _ => {}
        }
        if sampler.admit(Duration::from_millis(ms)) {
            admitted.push(ms);
        }
    }
    let expected: Vec<u64> = (0..=1_000)
        .step_by(200)
        .chain([1_800, 2_800, 3_800])
        .chain((4_200..6_000).step_by(200))
        .collect();
    assert_eq!(admitted, expected);
}

proptest! {
    /// Over any steady stream (millisecond timestamps, so with the rounding
    /// jitter a camera has) the sampler never exceeds the target rate by
    /// more than one frame, and keeps at least 90% of min(source, target).
    #[test]
    fn sampler_rate_is_bounded(source in 1u64..60, target in 1u32..30, seconds in 1u64..20) {
        let mut sampler = FrameSampler::new(target as f32);
        let frames = (source * seconds) as usize;
        let admitted = (0..frames).filter(|&i| sampler.admit(pts(i, source))).count() as u64;
        let ceiling = u64::from(target) * seconds;
        let expected = source.min(u64::from(target)) * seconds;
        prop_assert!(admitted <= ceiling + 1, "admitted {admitted}, ceiling {ceiling}");
        prop_assert!(admitted * 10 + 10 >= expected * 9, "admitted {admitted}, expected {expected}");
    }

    /// A stream exactly at the target rate with jittered timestamps loses
    /// nothing.
    #[test]
    fn sampler_keeps_a_jittered_stream_at_the_target_rate(jitter in prop::collection::vec(0u64..20, 50)) {
        let mut sampler = FrameSampler::new(5.0);
        let admitted = jitter
            .iter()
            .enumerate()
            .filter(|&(i, j)| sampler.admit(Duration::from_millis(i as u64 * 200 + j)))
            .count();
        prop_assert_eq!(admitted, 50);
    }
}
