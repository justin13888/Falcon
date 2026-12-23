//! Reading a recorded fragment back: the video track's samples, through
//! the exporter's own fMP4 parser (`falcon_live::fragment_samples`), and
//! the length-prefixed NAL units inside each sample.
//!
//! This is a verifier, not a player: it refuses anything that does not
//! tile exactly (a run past its `mdat`, a NAL past its sample), because a
//! fragment the recorder wrote must read back whole. Sharing the parser
//! with the exporter means a fragment the doctor accepts is one a clip
//! export can read.

use std::ops::Range;

/// The recorder's video track (falcon-media's muxer).
const VIDEO_TRACK: u32 = 1;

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
pub enum DemuxError {
    /// The init segment or the fragment's boxes do not parse.
    #[error(transparent)]
    Fragment(#[from] falcon_live::FragmentError),
    /// The boxes parse, but the samples in them do not hold what a
    /// recorded video track must.
    #[error("malformed fragment: {0}")]
    Samples(&'static str),
}

/// The video samples of one fragment, in order, read with the track
/// defaults of its recording's `init` segment. Each sample's NAL units are
/// checked to tile it exactly.
///
/// # Errors
///
/// [`DemuxError`] naming the first structure that does not parse.
pub fn video_samples(init: &[u8], fragment: &[u8]) -> Result<Vec<Sample>, DemuxError> {
    let samples: Vec<Sample> = falcon_live::fragment_samples(init, fragment)?
        .into_iter()
        .filter(|s| s.track_id == VIDEO_TRACK)
        .map(|s| Sample {
            duration: s.duration,
            sync: s.sync,
            range: s.range,
        })
        .collect();
    if samples.is_empty() {
        return Err(DemuxError::Samples("no video samples"));
    }
    for sample in &samples {
        let bytes = fragment
            .get(sample.range.clone())
            .ok_or(DemuxError::Samples("sample outside the fragment"))?;
        check_nal_tiling(bytes)?;
    }
    Ok(samples)
}

/// Every NAL unit in a sample carries a 4-byte length, and together they
/// fill the sample exactly.
fn check_nal_tiling(sample: &[u8]) -> Result<(), DemuxError> {
    if sample.is_empty() {
        return Err(DemuxError::Samples("empty sample"));
    }
    let mut i = 0usize;
    while i < sample.len() {
        let len = sample
            .get(i..i + 4)
            .and_then(|b| <[u8; 4]>::try_from(b).ok())
            .map(|b| u32::from_be_bytes(b) as usize)
            .ok_or(DemuxError::Samples("truncated NAL length"))?;
        if len == 0 {
            return Err(DemuxError::Samples("zero-length NAL"));
        }
        i = i
            .checked_add(4 + len)
            .filter(|&end| end <= sample.len())
            .ok_or(DemuxError::Samples("NAL past the end of its sample"))?;
    }
    Ok(())
}
