//! A timelapse's sample table (adr/0071): the video track's keyframes,
//! retimed. The samples are the recorded ones, byte for byte; nothing is
//! decoded or encoded.
//!
//! While fragments are added, [`add_keyframes`] keeps each keyframe as a
//! chunk of its own, lasting until the next one, so the track still adds up
//! to the footage's length. Only then is a target duration's speed known:
//! [`retime`] lays the keyframes on a grid of [`Timelapse::MAX_FPS`] slots a
//! second, each in the slot nearest its sped-up time, and drops those whose
//! slot is taken.

use falcon_core::Timelapse;

use super::fragment::{Run, Sample};
use super::{ChunkRef, Track};

/// A timelapse track's timescale: milliseconds.
const TIMESCALE: u32 = 1000;
/// One slot of the grid, in [`TIMESCALE`] ticks.
const SLOT_TICKS: u32 = TIMESCALE / Timelapse::MAX_FPS;
const _: () = assert!(TIMESCALE.is_multiple_of(Timelapse::MAX_FPS));

/// Add `run`'s keyframes to `track`, each its own chunk of fragment
/// `fragment` under sample entry `entry`. The time of every other sample
/// goes to the keyframe before it; before the first keyframe it is dropped,
/// so the timelapse starts on one.
pub(super) fn add_keyframes(
    track: &mut Track,
    chunks: &mut Vec<ChunkRef>,
    fragment: usize,
    run: &Run,
    entry: u32,
) {
    let mut offset = run.offset;
    for s in &run.samples {
        if s.sync {
            track.chunks.push((chunks.len(), 1, entry));
            chunks.push(ChunkRef {
                fragment,
                offset,
                len: u64::from(s.size),
            });
            // Shown alone, a keyframe has nothing to be reordered with.
            track.samples.push(Sample { cto: 0, ..*s });
            track.media_ticks += u64::from(s.duration);
        } else if let Some(last) = track.samples.last_mut() {
            last.duration = last.duration.saturating_add(s.duration);
            track.media_ticks += u64::from(s.duration);
        }
        offset += u64::from(s.size);
    }
}

/// Speed `track`, whose samples are `chunks` one to one, up as `timelapse`
/// asks.
pub(super) fn retime(track: &mut Track, chunks: &mut Vec<ChunkRef>, timelapse: Timelapse) {
    let grid = Grid::new(timelapse, track.media_ticks, track.init.timescale);
    // At least one slot, so any footage shows a frame.
    let end = grid.slot(track.media_ticks).max(1);

    let mut kept: Vec<(u64, Sample, ChunkRef, u32)> = Vec::new();
    let mut at = 0u64;
    for ((sample, chunk), &(_, _, entry)) in
        track.samples.iter().zip(chunks.iter()).zip(&track.chunks)
    {
        let slot = grid.slot(at);
        at += u64::from(sample.duration);
        if slot < end && kept.last().is_none_or(|&(last, ..)| slot > last) {
            kept.push((slot, *sample, *chunk, entry));
        }
    }

    track.samples.clear();
    track.chunks.clear();
    chunks.clear();
    track.media_ticks = 0;
    track.init.timescale = TIMESCALE;
    let next = kept.iter().skip(1).map(|&(slot, ..)| slot).chain([end]);
    for (&(slot, sample, chunk, entry), until) in kept.iter().zip(next) {
        let duration = u32::try_from((until - slot) * u64::from(SLOT_TICKS)).unwrap_or(u32::MAX);
        track.media_ticks += u64::from(duration);
        track.chunks.push((chunks.len(), 1, entry));
        track.samples.push(Sample { duration, ..sample });
        chunks.push(chunk);
    }
}

/// Where footage time falls on the output's slots: `num / den` slots a tick.
struct Grid {
    num: u128,
    den: u128,
}

impl Grid {
    /// The grid for `ticks` of footage in `timescale`.
    fn new(timelapse: Timelapse, ticks: u64, timescale: u32) -> Self {
        let fps = u128::from(Timelapse::MAX_FPS);
        let second = u128::from(timescale);
        let ticks = u128::from(ticks);
        match timelapse {
            Timelapse::Speed(speed) => Self {
                num: fps,
                den: second * u128::from(speed.get()),
            },
            Timelapse::Seconds(s) if u128::from(s.get()) * second < ticks => Self {
                num: fps * u128::from(s.get()),
                den: ticks,
            },
            // Never slowed down.
            Timelapse::Seconds(_) => Self {
                num: fps,
                den: second,
            },
        }
    }

    /// The slot nearest `at` ticks. Nearest, not the one `at` is in:
    /// keyframes arrive a little early or late, and at a rate near the cap
    /// flooring would pair them up, dropping one and holding the next.
    fn slot(&self, at: u64) -> u64 {
        let twice = 2 * u128::from(at) * self.num + self.den;
        u64::try_from(twice / (2 * self.den)).unwrap_or(u64::MAX)
    }
}
