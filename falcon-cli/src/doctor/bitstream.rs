//! B-frame evidence from access units.
//!
//! Two independent signals. For H.264 the first slice header names its
//! slice type, which is definitive. For any codec, a camera that reorders
//! delivers access units in decode order, so a presentation time earlier
//! than the one before it betrays a frame that displays before a frame it
//! was decoded after. An HEVC slice type needs the PPS to parse, so for
//! H.265 the timing signal stands alone.

use std::time::Duration;

use falcon_media::nal::AnnexBNals;
use falcon_media::{FrameKind, MediaFrame, VideoCodec};

use super::observe::BFrameEvidence;

/// H.264 `nal_unit_type` of a non-IDR and an IDR coded slice.
const H264_SLICE: u8 = 1;
const H264_SLICE_IDR: u8 = 5;
/// `slice_type % 5` of a B slice (H.264 Table 7-6).
const H264_B: u32 = 1;

/// Accumulates [`BFrameEvidence`] over a stream's video access units.
#[derive(Debug, Clone, Default)]
pub struct BFrameDetector {
    evidence: BFrameEvidence,
    last_pts: Option<Duration>,
}

impl BFrameDetector {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Look at one frame; audio frames are ignored.
    pub fn observe(&mut self, frame: &MediaFrame) {
        let FrameKind::Video(codec) = frame.kind else {
            return;
        };
        if self.last_pts.is_some_and(|last| frame.pts < last) {
            self.evidence.pts_reorders += 1;
        }
        self.last_pts = Some(frame.pts);
        if codec == VideoCodec::H264 && h264_first_slice_type(&frame.payload) == Some(H264_B) {
            self.evidence.b_slices += 1;
        }
    }

    #[must_use]
    pub fn evidence(&self) -> BFrameEvidence {
        self.evidence
    }
}

/// `slice_type % 5` of the first coded slice in an Annex-B H.264 access
/// unit; `None` when it holds no slice or the header does not parse.
#[must_use]
pub fn h264_first_slice_type(annex_b: &[u8]) -> Option<u32> {
    let nal = AnnexBNals::new(annex_b).find(|nal| {
        nal.first()
            .is_some_and(|h| matches!(h & 0x1f, H264_SLICE | H264_SLICE_IDR))
    })?;
    // The two fields needed sit in the first few bytes after the header;
    // eight bytes of RBSP hold them for any slice that fits in a picture.
    let rbsp = unescape(nal.get(1..)?, 8);
    let mut bits = BitReader::new(&rbsp);
    let _first_mb_in_slice = bits.ue()?;
    let slice_type = bits.ue()?;
    (slice_type <= 9).then_some(slice_type % 5)
}

/// Up to `limit` RBSP bytes of `ebsp`, with emulation-prevention bytes
/// (`00 00 03`) removed.
fn unescape(ebsp: &[u8], limit: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(limit);
    let mut zeros = 0;
    for &byte in ebsp {
        if out.len() == limit {
            break;
        }
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

/// MSB-first bit reader with Exp-Golomb decoding.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = self.data.get(self.pos / 8)?;
        let bit = (byte >> (7 - (self.pos % 8))) & 1;
        self.pos += 1;
        Some(u32::from(bit))
    }

    /// `ue(v)`: unsigned Exp-Golomb.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let mut suffix = 0u32;
        for _ in 0..zeros {
            suffix = (suffix << 1) | self.bit()?;
        }
        Some((1u32 << zeros) - 1 + suffix)
    }
}
