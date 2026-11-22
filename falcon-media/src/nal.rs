//! Annex-B and AVCC bitstream plumbing shared by ingest and the muxer:
//! start-code framing, NAL iteration, keyframe detection, and parameter-set
//! extraction from in-band NALs and decoder configuration records.

use bytes::{Bytes, BytesMut};
use h264_reader::nal::{NalHeader, UnitType};

use crate::error::StreamError;
use crate::frame::{ParameterSets, VideoCodec};
use crate::h265;

/// Prefix a bare NAL with the 4-byte Annex-B start code.
pub fn annex_b_framed(nal: &[u8]) -> Bytes {
    let mut out = BytesMut::with_capacity(nal.len() + 4);
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    out.extend_from_slice(nal);
    out.freeze()
}

/// Convert one AVC-format access unit (each NAL a 4-byte big-endian length
/// followed by its bytes — retina's `VideoFrame::data()` form) into a single
/// Annex-B buffer with `0x00000001` start codes (frame contract D1).
pub fn avc_to_annex_b(avc: &[u8]) -> Result<Bytes, StreamError> {
    let mut out = BytesMut::with_capacity(avc.len() + 16);
    let mut i = 0usize;
    while i + 4 <= avc.len() {
        let len = u32::from_be_bytes([avc[i], avc[i + 1], avc[i + 2], avc[i + 3]]) as usize;
        i += 4;
        let end =
            i.checked_add(len)
                .filter(|&e| e <= avc.len())
                .ok_or(StreamError::InvalidFrame(
                    "AVC NAL length exceeds access unit",
                ))?;
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&avc[i..end]);
        i = end;
    }
    if i != avc.len() {
        return Err(StreamError::InvalidFrame(
            "trailing bytes in AVC access unit",
        ));
    }
    Ok(out.freeze())
}

/// Collect in-band parameter-set NALs from an Annex-B access unit by the
/// stream codec's NAL types — SPS (7) / PPS (8) for H.264, VPS (32) / SPS
/// (33) / PPS (34) for H.265 — each re-framed with a 4-byte start code (the
/// `StreamParameters` form, so they compare byte-exact against SDP-derived
/// sets). Returns `None` unless the full set for the codec is present (for
/// H.265 that means all of VPS, SPS, and PPS) — only a complete codec
/// configuration can be compared meaningfully
/// ([recording](../../docs/stream/recording.md) parameter rollover).
pub fn extract_inband_parameter_sets(codec: VideoCodec, annex_b: &[u8]) -> Option<ParameterSets> {
    let mut sets = ParameterSets::default();
    for nal in AnnexBNals::new(annex_b) {
        // `AnnexBNals` leaves the leading zero of a following 4-byte start
        // code attached to the previous NAL. A valid parameter set never ends
        // in 0x00 (the RBSP stop bit makes the final byte non-zero), so
        // trailing zeros are framing residue — trim them or byte-comparison
        // against SDP-derived sets would spuriously differ.
        let nal = trim_trailing_zeros(nal);
        let Some(&hdr) = nal.first() else { continue };
        match codec {
            VideoCodec::H264 => match NalHeader::new(hdr).ok().map(|h| h.nal_unit_type()) {
                Some(UnitType::SeqParameterSet) => sets.sps.push(annex_b_framed(nal)),
                Some(UnitType::PicParameterSet) => sets.pps.push(annex_b_framed(nal)),
                _ => {}
            },
            VideoCodec::H265 => match h265::nal_unit_type(hdr) {
                Some(h265::NAL_VPS) => sets.vps.push(annex_b_framed(nal)),
                Some(h265::NAL_SPS) => sets.sps.push(annex_b_framed(nal)),
                Some(h265::NAL_PPS) => sets.pps.push(annex_b_framed(nal)),
                _ => {}
            },
        }
    }
    let complete = !sets.sps.is_empty()
        && !sets.pps.is_empty()
        && (codec == VideoCodec::H264 || !sets.vps.is_empty());
    complete.then_some(sets)
}

/// Strip trailing `0x00` bytes (4-byte start-code residue; see
/// [`extract_inband_parameter_sets`]).
pub fn trim_trailing_zeros(nal: &[u8]) -> &[u8] {
    let end = nal.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    nal.get(..end).unwrap_or(nal)
}

/// True if an Annex-B access unit is a keyframe, decided from its NAL unit
/// types rather than guessed from RTP markers (D3). The rule is
/// codec-symmetric: an IDR slice (NAL type 5, via `h264-reader`) for H.264,
/// an IRAP NAL (type 16..=23, read from the 2-byte NAL header's 6-bit
/// `nal_unit_type`) for H.265.
pub fn access_unit_is_keyframe(codec: VideoCodec, annex_b: &[u8]) -> bool {
    AnnexBNals::new(annex_b).any(|nal| {
        nal.first().is_some_and(|&hdr| match codec {
            VideoCodec::H264 => NalHeader::new(hdr)
                .is_ok_and(|h| h.nal_unit_type() == UnitType::SliceLayerWithoutPartitioningIdr),
            VideoCodec::H265 => h265::nal_unit_type(hdr).is_some_and(h265::is_irap),
        })
    })
}

/// Iterator over the NAL units of an Annex-B byte stream. Each yielded slice is
/// one NAL (header byte first), start code stripped. Handles both 3- and
/// 4-byte start codes; trailing zero bytes of a NAL are harmless for the
/// header-only reads we do.
#[derive(Debug)]
pub struct AnnexBNals<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> AnnexBNals<'a> {
    #[must_use]
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Index just past the next `00 00 01` sequence at or after `from`, i.e. the
    /// first byte of the following NAL.
    fn next_nal_start(data: &[u8], from: usize) -> Option<usize> {
        let mut i = from;
        while i + 3 <= data.len() {
            if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                return Some(i + 3);
            }
            i += 1;
        }
        None
    }
}

impl<'a> Iterator for AnnexBNals<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let start = Self::next_nal_start(self.data, self.pos)?;
        let end = Self::next_nal_start(self.data, start)
            // Back up over the following start code (`00 00 01`).
            .map_or(self.data.len(), |next| next - 3);
        self.pos = end;
        Some(&self.data[start..end])
    }
}

/// Extract SPS and PPS NAL units from an AVCDecoderConfigurationRecord
/// (ISO/IEC 14496-15 §5.2.4.1) and return each Annex-B framed. Malformed input
/// yields whatever was parsed before the defect rather than erroring — the
/// muxer degrades gracefully on missing parameter sets.
pub fn parse_avcc_parameter_sets(extra: &[u8]) -> (Vec<Bytes>, Vec<Bytes>) {
    let mut sps = Vec::new();
    let mut pps = Vec::new();
    // configurationVersion(1) profile(1) compat(1) level(1) lengthSizeMinusOne(1)
    // numSPS(1) => at least 6 bytes, version must be 1.
    if extra.len() < 6 || extra[0] != 1 {
        return (sps, pps);
    }
    let mut i = 5;
    let num_sps = (extra[i] & 0x1f) as usize;
    i += 1;
    for _ in 0..num_sps {
        match read_length_prefixed(extra, i) {
            Some((nal, next)) => {
                sps.push(annex_b_framed(nal));
                i = next;
            }
            None => return (sps, pps),
        }
    }
    if i >= extra.len() {
        return (sps, pps);
    }
    let num_pps = extra[i] as usize;
    i += 1;
    for _ in 0..num_pps {
        match read_length_prefixed(extra, i) {
            Some((nal, next)) => {
                pps.push(annex_b_framed(nal));
                i = next;
            }
            None => break,
        }
    }
    (sps, pps)
}

/// Read a 2-byte big-endian length-prefixed slice at `i`, returning the slice
/// and the index past it. `None` if the buffer is too short.
pub fn read_length_prefixed(buf: &[u8], i: usize) -> Option<(&[u8], usize)> {
    let len = u16::from_be_bytes([*buf.get(i)?, *buf.get(i + 1)?]) as usize;
    let start = i + 2;
    let end = start.checked_add(len).filter(|&e| e <= buf.len())?;
    Some((&buf[start..end], end))
}
