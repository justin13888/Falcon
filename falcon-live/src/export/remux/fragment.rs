//! Reading a fragment's sample runs: every `trun` of every `moof`, with the
//! `tfhd` and `trex` defaults applied (ISO/IEC 14496-12 8.8).
//!
//! [`fragment_samples`] is the same parser for readers outside the
//! exporter, such as the camera doctor verifying what the recorder wrote:
//! one fMP4 reader, so a fragment the doctor accepts is one an export can
//! read.

use std::collections::HashMap;
use std::ops::Range;

use super::RemuxError;
use super::parse::{Init, Reader, TrackDefaults, boxes, malformed, require};

/// One sample of a recorded fragment, located in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentSample {
    pub track_id: u32,
    /// Duration in the track's timescale.
    pub duration: u32,
    pub sync: bool,
    /// Where the sample's bytes lie in the fragment.
    pub range: Range<usize>,
}

/// Why an init segment or a fragment could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(transparent)]
pub struct FragmentError(RemuxError);

/// Every sample of `fragment`, in file order, read with the track
/// defaults of its recording's `init` segment. Each run is checked to lie
/// inside one of the fragment's `mdat` bodies.
///
/// # Errors
///
/// [`FragmentError`] naming the first box of `init` or `fragment` that
/// does not parse.
pub fn fragment_samples(
    init: &[u8],
    fragment: &[u8],
) -> Result<Vec<FragmentSample>, FragmentError> {
    let init = Init::parse(init).map_err(FragmentError)?;
    let runs = parse_fragment(fragment, &init.defaults).map_err(FragmentError)?;
    let mut samples = Vec::new();
    for run in runs {
        let mut at = run.offset;
        for sample in run.samples {
            let end = at + u64::from(sample.size);
            let range = usize::try_from(at)
                .ok()
                .zip(usize::try_from(end).ok())
                .map(|(start, end)| start..end)
                .ok_or(FragmentError(malformed("trun")))?;
            samples.push(FragmentSample {
                track_id: run.track_id,
                duration: sample.duration,
                sync: sample.sync,
                range,
            });
            at = end;
        }
    }
    Ok(samples)
}

/// One sample of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sample {
    pub(crate) duration: u32,
    pub(crate) size: u32,
    /// Composition offset: presentation minus decode time.
    pub(crate) cto: i32,
    pub(crate) sync: bool,
}

/// One `trun`: samples of one track stored contiguously in a fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Run {
    pub(crate) track_id: u32,
    /// 1-based index into the track's sample entries.
    pub(crate) description_index: u32,
    /// Offset of the first sample's first byte within the fragment.
    pub(crate) offset: u64,
    /// Sum of the samples' sizes.
    pub(crate) len: u64,
    pub(crate) samples: Vec<Sample>,
}

/// `sample_is_non_sync_sample` in a sample-flags word.
const NON_SYNC: u32 = 0x0001_0000;

/// Every run of every `moof` in `fragment`, in file order. Each run's bytes
/// are checked to lie inside one of the fragment's `mdat` bodies.
pub(crate) fn parse_fragment(
    fragment: &[u8],
    defaults: &HashMap<u32, TrackDefaults>,
) -> Result<Vec<Run>, RemuxError> {
    let top = boxes(fragment)?;
    let mdats: Vec<(u64, u64)> = top
        .iter()
        .filter(|b| &b.kind == b"mdat")
        .map(|b| (b.body_start as u64, (b.body_start + b.body.len()) as u64))
        .collect();
    let mut runs = Vec::new();
    for moof in top.iter().filter(|b| &b.kind == b"moof") {
        let moof_start = moof.start as u64;
        // Where a traf's data begins when its tfhd names no base: the moof
        // for the first traf, the end of the previous traf's data after
        // that (ISO/IEC 14496-12 8.8.7.1).
        let mut implicit_base = moof_start;
        for traf in boxes(moof.body)?.into_iter().filter(|b| &b.kind == b"traf") {
            let traf_runs = parse_traf(traf.body, moof_start, implicit_base, defaults)?;
            if let Some(last) = traf_runs.last() {
                implicit_base = last.offset + last.len;
            }
            runs.extend(traf_runs);
        }
    }
    for run in &runs {
        let end = run
            .offset
            .checked_add(run.len)
            .ok_or_else(|| malformed("trun"))?;
        if !mdats.iter().any(|&(s, e)| run.offset >= s && end <= e) {
            return Err(malformed("trun data outside mdat"));
        }
    }
    Ok(runs)
}

fn parse_traf(
    traf: &[u8],
    moof_start: u64,
    implicit_base: u64,
    defaults: &HashMap<u32, TrackDefaults>,
) -> Result<Vec<Run>, RemuxError> {
    let tfhd = require(traf, b"tfhd")?;
    let mut r = Reader::new(tfhd.body, 0);
    let (_, flags) = r.version_flags()?;
    let track_id = r.u32()?;
    let trex = defaults.get(&track_id).copied().unwrap_or_default();
    let base = if flags & 0x01 != 0 {
        r.u64()?
    } else if flags & 0x02_0000 != 0 {
        moof_start
    } else {
        implicit_base
    };
    let description_index = if flags & 0x02 != 0 {
        r.u32()?
    } else {
        trex.description_index
    };
    let default_duration = if flags & 0x08 != 0 {
        r.u32()?
    } else {
        trex.duration
    };
    let default_size = if flags & 0x10 != 0 {
        r.u32()?
    } else {
        trex.size
    };
    let default_flags = if flags & 0x20 != 0 {
        r.u32()?
    } else {
        trex.flags
    };

    let mut runs = Vec::new();
    // A trun without a data offset continues where the previous one ended.
    let mut next = base;
    for trun in boxes(traf)?.into_iter().filter(|b| &b.kind == b"trun") {
        let mut r = Reader::new(trun.body, 0);
        let (version, tflags) = r.version_flags()?;
        let count = r.u32()?;
        let offset = if tflags & 0x01 != 0 {
            let rel = i64::from(r.i32()?);
            base.checked_add_signed(rel)
                .ok_or_else(|| malformed("trun data offset"))?
        } else {
            next
        };
        let first_flags = if tflags & 0x04 != 0 {
            Some(r.u32()?)
        } else {
            None
        };
        // Each sample is at most 16 bytes; a count the box cannot hold is
        // corrupt, and is refused before anything is allocated for it.
        if (count as usize) > trun.body.len() {
            return Err(malformed("trun sample count"));
        }
        let mut samples = Vec::with_capacity(count as usize);
        let mut len = 0u64;
        for i in 0..count {
            let duration = if tflags & 0x100 != 0 {
                r.u32()?
            } else {
                default_duration
            };
            let size = if tflags & 0x200 != 0 {
                r.u32()?
            } else {
                default_size
            };
            let sample_flags = if tflags & 0x400 != 0 {
                r.u32()?
            } else if i == 0 {
                first_flags.unwrap_or(default_flags)
            } else {
                default_flags
            };
            let cto = if tflags & 0x800 != 0 {
                let raw = r.u32()?;
                if version == 0 {
                    i32::try_from(raw).map_err(|_| malformed("composition offset"))?
                } else {
                    raw as i32
                }
            } else {
                0
            };
            len += u64::from(size);
            samples.push(Sample {
                duration,
                size,
                cto,
                sync: sample_flags & NON_SYNC == 0,
            });
        }
        next = offset.checked_add(len).ok_or_else(|| malformed("trun"))?;
        if !samples.is_empty() {
            runs.push(Run {
                track_id,
                description_index,
                offset,
                len,
                samples,
            });
        }
    }
    Ok(runs)
}
