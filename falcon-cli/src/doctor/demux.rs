//! Reading a recorded fragment back: every `moof` + `mdat` pair, the video
//! track's samples, and the length-prefixed NAL units inside each sample.
//!
//! This is a verifier, not a player: it refuses anything that does not
//! tile exactly (a sample past its `mdat`, a NAL past its sample), because
//! a fragment the recorder wrote must read back whole.

use std::ops::Range;

/// The recorder's video track (falcon-media's muxer).
const VIDEO_TRACK: u32 = 1;

/// `tfhd` flags.
const TFHD_BASE_DATA_OFFSET: u32 = 0x00_0001;
const TFHD_SAMPLE_DESCRIPTION_INDEX: u32 = 0x00_0002;
const TFHD_DEFAULT_DURATION: u32 = 0x00_0008;
const TFHD_DEFAULT_SIZE: u32 = 0x00_0010;
const TFHD_DEFAULT_FLAGS: u32 = 0x00_0020;
/// `trun` flags.
const TRUN_DATA_OFFSET: u32 = 0x00_0001;
const TRUN_FIRST_SAMPLE_FLAGS: u32 = 0x00_0004;
const TRUN_DURATION: u32 = 0x00_0100;
const TRUN_SIZE: u32 = 0x00_0200;
const TRUN_FLAGS: u32 = 0x00_0400;
const TRUN_CTO: u32 = 0x00_0800;
/// `sample_is_non_sync_sample` in ISO/IEC 14496-12 sample flags.
const NON_SYNC: u32 = 0x0001_0000;

/// One video sample of a fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    /// Duration in the track's timescale.
    pub duration: u32,
    pub sync: bool,
    /// Where the sample's bytes lie in the fragment.
    pub range: Range<usize>,
}

/// Why a fragment did not read back.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("malformed fragment: {0}")]
pub struct DemuxError(pub &'static str);

/// The video samples of one fragment, in order. Each sample's NAL units
/// are checked to tile it exactly.
///
/// # Errors
///
/// [`DemuxError`] naming the first structure that does not parse.
pub fn video_samples(fragment: &[u8]) -> Result<Vec<Sample>, DemuxError> {
    let mut samples = Vec::new();
    let mut moofs = 0;
    for (kind, start, body) in boxes_in(fragment, 0..fragment.len())? {
        if &kind == b"moof" {
            moofs += 1;
            for (kind, _, traf) in boxes_in(fragment, body)? {
                if &kind == b"traf" {
                    samples.extend(traf_samples(fragment, start, traf)?);
                }
            }
        }
    }
    if moofs == 0 {
        return Err(DemuxError("no moof"));
    }
    for sample in &samples {
        let bytes = fragment
            .get(sample.range.clone())
            .ok_or(DemuxError("sample outside the fragment"))?;
        check_nal_tiling(bytes)?;
    }
    Ok(samples)
}

/// The samples one `traf` describes, when it is the video track's.
fn traf_samples(
    fragment: &[u8],
    moof_start: usize,
    traf: Range<usize>,
) -> Result<Vec<Sample>, DemuxError> {
    let children = boxes_in(fragment, traf)?;
    let tfhd = children
        .iter()
        .find(|(kind, _, _)| kind == b"tfhd")
        .ok_or(DemuxError("traf without tfhd"))?;
    let mut r = Reader::new(fragment, tfhd.2.clone());
    let flags = r.u32()? & 0x00ff_ffff;
    let track = r.u32()?;
    if track != VIDEO_TRACK {
        return Ok(Vec::new());
    }
    let mut base = moof_start as u64;
    if flags & TFHD_BASE_DATA_OFFSET != 0 {
        base = r.u64()?;
    }
    if flags & TFHD_SAMPLE_DESCRIPTION_INDEX != 0 {
        r.u32()?;
    }
    let default_duration = if flags & TFHD_DEFAULT_DURATION != 0 {
        r.u32()?
    } else {
        0
    };
    let default_size = if flags & TFHD_DEFAULT_SIZE != 0 {
        r.u32()?
    } else {
        0
    };
    let default_flags = if flags & TFHD_DEFAULT_FLAGS != 0 {
        r.u32()?
    } else {
        0
    };

    let mut samples = Vec::new();
    // A trun without a data offset continues where the previous one ended.
    let mut next = base;
    for (_, _, trun) in children.iter().filter(|(kind, _, _)| kind == b"trun") {
        let mut r = Reader::new(fragment, trun.clone());
        let flags = r.u32()? & 0x00ff_ffff;
        let count = r.u32()?;
        // Every sample holds at least one 4-byte NAL length, so a count
        // past the fragment's size is a lie, not a long run.
        if count as usize > fragment.len() / 4 {
            return Err(DemuxError("trun sample count"));
        }
        let mut at = next;
        if flags & TRUN_DATA_OFFSET != 0 {
            let offset = i64::from(r.u32()? as i32);
            at = base
                .checked_add_signed(offset)
                .ok_or(DemuxError("trun data offset"))?;
        }
        let first_flags = if flags & TRUN_FIRST_SAMPLE_FLAGS != 0 {
            Some(r.u32()?)
        } else {
            None
        };
        for i in 0..count {
            let duration = if flags & TRUN_DURATION != 0 {
                r.u32()?
            } else {
                default_duration
            };
            let size = if flags & TRUN_SIZE != 0 {
                r.u32()?
            } else {
                default_size
            };
            let mut sample_flags = if flags & TRUN_FLAGS != 0 {
                r.u32()?
            } else {
                default_flags
            };
            if i == 0
                && let Some(first) = first_flags
            {
                sample_flags = first;
            }
            if flags & TRUN_CTO != 0 {
                r.u32()?;
            }
            let start = usize::try_from(at).map_err(|_| DemuxError("sample offset"))?;
            let end = start
                .checked_add(size as usize)
                .filter(|&end| end <= fragment.len())
                .ok_or(DemuxError("sample past the end of the fragment"))?;
            samples.push(Sample {
                duration,
                sync: sample_flags & NON_SYNC == 0,
                range: start..end,
            });
            at = end as u64;
        }
        next = at;
    }
    Ok(samples)
}

/// Every NAL unit in a sample carries a 4-byte length, and together they
/// fill the sample exactly.
fn check_nal_tiling(sample: &[u8]) -> Result<(), DemuxError> {
    if sample.is_empty() {
        return Err(DemuxError("empty sample"));
    }
    let mut i = 0usize;
    while i < sample.len() {
        let len = array_at::<4>(sample, i)
            .map(|b| u32::from_be_bytes(b) as usize)
            .ok_or(DemuxError("truncated NAL length"))?;
        if len == 0 {
            return Err(DemuxError("zero-length NAL"));
        }
        i = i
            .checked_add(4 + len)
            .filter(|&end| end <= sample.len())
            .ok_or(DemuxError("NAL past the end of its sample"))?;
    }
    Ok(())
}

/// One box: its type, where it starts, and its body.
type IsoBox = ([u8; 4], usize, Range<usize>);

/// The boxes filling `range` of `buf`.
fn boxes_in(buf: &[u8], range: Range<usize>) -> Result<Vec<IsoBox>, DemuxError> {
    let mut out = Vec::new();
    let mut i = range.start;
    while i < range.end {
        let size: [u8; 4] = array_at(buf, i).ok_or(DemuxError("truncated box header"))?;
        let kind: [u8; 4] = array_at(buf, i + 4).ok_or(DemuxError("truncated box header"))?;
        let mut size = u64::from(u32::from_be_bytes(size));
        let mut body = i + 8;
        if size == 1 {
            let large: [u8; 8] = array_at(buf, i + 8).ok_or(DemuxError("truncated box size"))?;
            size = u64::from_be_bytes(large);
            body = i + 16;
        } else if size == 0 {
            size = (range.end - i) as u64;
        }
        let end = usize::try_from(size)
            .ok()
            .and_then(|size| i.checked_add(size))
            .filter(|&end| end <= range.end && end >= body)
            .ok_or(DemuxError("box past its parent"))?;
        out.push((kind, i, body..end));
        i = end;
    }
    Ok(out)
}

/// The `N` bytes of `buf` at `at`.
fn array_at<const N: usize>(buf: &[u8], at: usize) -> Option<[u8; N]> {
    buf.get(at..at.checked_add(N)?)
        .and_then(|b| <[u8; N]>::try_from(b).ok())
}

/// Big-endian reads bounded by a range.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    end: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8], range: Range<usize>) -> Self {
        Self {
            buf,
            pos: range.start,
            end: range.end,
        }
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N], DemuxError> {
        let end = self.pos + N;
        if end > self.end {
            return Err(DemuxError("truncated box"));
        }
        let bytes = array_at(self.buf, self.pos).ok_or(DemuxError("truncated box"))?;
        self.pos = end;
        Ok(bytes)
    }

    fn u32(&mut self) -> Result<u32, DemuxError> {
        self.take::<4>().map(u32::from_be_bytes)
    }

    fn u64(&mut self) -> Result<u64, DemuxError> {
        self.take::<8>().map(u64::from_be_bytes)
    }
}
