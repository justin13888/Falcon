//! Profile and bit-depth extraction from SPS NAL units, for the
//! compatibility report's `stream.profile` / `stream.bit_depth` fields
//! (operations/camera-compatibility.md: parsed from the live bitstream,
//! not from ONVIF claims).
//!
//! H.264 parsing rides on `h264-reader` (already the ingest's NAL parser).
//! H.265 has no equivalent crate in the tree, so the minimal prefix of the
//! SPS — up to `bit_depth_luma_minus8` (H.265 §7.3.2.2.1) — is read by a
//! small hand-rolled Exp-Golomb reader. Both paths return `None` on any
//! structural surprise: an unparseable SPS yields explicit nulls in the
//! report, never a guess.

use h264_reader::nal::sps::SeqParameterSet;
use h264_reader::rbsp::BitReader;

use crate::frame::VideoCodec;

/// Profile + luma bit depth parsed from one SPS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpsInfo {
    /// Human-readable profile name (`High`, `High10`, `Main10`, …).
    pub profile: String,
    /// Luma bit depth (8, 10, 12).
    pub bit_depth: u8,
}

/// Parse profile and bit depth from an Annex-B framed SPS NAL of `codec`.
pub(crate) fn parse_video_profile(codec: VideoCodec, sps_annexb: &[u8]) -> Option<SpsInfo> {
    let nal = strip_start_code(sps_annexb);
    match codec {
        VideoCodec::H264 => parse_h264(nal),
        VideoCodec::H265 => parse_h265(nal),
    }
}

/// Strip a leading 3- or 4-byte Annex-B start code, tolerating bare NALs.
fn strip_start_code(data: &[u8]) -> &[u8] {
    if let Some(rest) = data.strip_prefix(&[0x00, 0x00, 0x00, 0x01]) {
        rest
    } else if let Some(rest) = data.strip_prefix(&[0x00, 0x00, 0x01]) {
        rest
    } else {
        data
    }
}

fn parse_h264(nal: &[u8]) -> Option<SpsInfo> {
    // One byte of NAL header, then the RBSP (BitReader removes emulation
    // prevention itself).
    let rbsp = nal.get(1..)?;
    let sps = SeqParameterSet::from_bits(BitReader::new(rbsp)).ok()?;
    let profile = match sps.profile() {
        h264_reader::nal::sps::Profile::Baseline => "Baseline".to_string(),
        h264_reader::nal::sps::Profile::Main => "Main".to_string(),
        h264_reader::nal::sps::Profile::Extended => "Extended".to_string(),
        h264_reader::nal::sps::Profile::High => "High".to_string(),
        h264_reader::nal::sps::Profile::High10 => "High10".to_string(),
        h264_reader::nal::sps::Profile::High422 => "High422".to_string(),
        h264_reader::nal::sps::Profile::High444 => "High444".to_string(),
        other => format!("{other:?}"),
    };
    Some(SpsInfo {
        profile,
        bit_depth: sps.chroma_info.bit_depth_luma_minus8 + 8,
    })
}

fn parse_h265(nal: &[u8]) -> Option<SpsInfo> {
    // Two bytes of NAL header, then the RBSP with emulation prevention.
    let rbsp = remove_emulation_prevention(nal.get(2..)?);
    let mut r = Ueg::new(&rbsp);

    r.bits(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.bits(3)?;
    r.bits(1)?; // sps_temporal_id_nesting_flag

    // profile_tier_level(1, max_sub_layers_minus1) — §7.3.3.
    r.bits(2)?; // general_profile_space
    r.bits(1)?; // general_tier_flag
    let profile_idc = r.bits(5)? as u8;
    r.bits(32)?; // general_profile_compatibility_flag[32]
    r.bits(32)?; // general constraint/source flags…
    r.bits(16)?; // …48 bits total
    r.bits(8)?; // general_level_idc
    let sub_layers = max_sub_layers_minus1 as usize;
    let mut present = Vec::with_capacity(sub_layers);
    for _ in 0..sub_layers {
        let profile_present = r.bits(1)? == 1;
        let level_present = r.bits(1)? == 1;
        present.push((profile_present, level_present));
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.bits(2)?; // reserved_zero_2bits
        }
    }
    for (profile_present, level_present) in present {
        if profile_present {
            r.bits(32)?;
            r.bits(32)?;
            r.bits(24)?; // sub_layer profile block: 88 bits
        }
        if level_present {
            r.bits(8)?; // sub_layer_level_idc
        }
    }

    r.ue()?; // sps_seq_parameter_set_id
    let chroma_format_idc = r.ue()?;
    if chroma_format_idc == 3 {
        r.bits(1)?; // separate_colour_plane_flag
    }
    r.ue()?; // pic_width_in_luma_samples
    r.ue()?; // pic_height_in_luma_samples
    if r.bits(1)? == 1 {
        // conformance_window_flag
        r.ue()?;
        r.ue()?;
        r.ue()?;
        r.ue()?;
    }
    let bit_depth_luma_minus8 = r.ue()?;
    if bit_depth_luma_minus8 > 8 {
        return None; // out of spec range — refuse to report nonsense
    }

    let profile = match profile_idc {
        1 => "Main".to_string(),
        2 => "Main10".to_string(),
        3 => "MainStillPicture".to_string(),
        other => format!("ProfileIdc{other}"),
    };
    Some(SpsInfo {
        profile,
        bit_depth: bit_depth_luma_minus8 as u8 + 8,
    })
}

/// Remove `emulation_prevention_three_byte`s (`00 00 03` → `00 00`).
fn remove_emulation_prevention(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0usize;
    for &b in data {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        out.push(b);
    }
    out
}

/// Minimal MSB-first bit reader with unsigned Exp-Golomb, over an RBSP with
/// emulation prevention already removed. Every read is bounds-checked;
/// running out of bits yields `None`.
struct Ueg<'a> {
    data: &'a [u8],
    /// Bit cursor from the start of `data`.
    pos: usize,
}

impl<'a> Ueg<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Read `n` bits (n ≤ 32), MSB first.
    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut out: u32 = 0;
        for _ in 0..n {
            let byte = *self.data.get(self.pos / 8)?;
            let bit = (byte >> (7 - (self.pos % 8))) & 1;
            out = (out << 1) | u32::from(bit);
            self.pos += 1;
        }
        Some(out)
    }

    /// Unsigned Exp-Golomb (`ue(v)`, H.265 §9.2).
    fn ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while self.bits(1)? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None; // malformed: value would overflow
            }
        }
        let suffix = if leading_zeros == 0 {
            0
        } else {
            self.bits(leading_zeros)?
        };
        Some((1u32 << leading_zeros) - 1 + suffix)
    }
}
