//! H.265 (HEVC) half of the fMP4 muxer (stream/recording.md "H.265 video
//! track", stream/hls.md "CODECS, H.265").
//!
//! Everything here is passthrough bookkeeping over an unmodified elementary
//! stream — `hvcC` construction, HEVC SPS parsing for dimensions and
//! profile/tier/level, and the `hvc1.*` codec-string derivation (ISO/IEC
//! 14496-15 §E.3 / RFC 6381). No transcoding (recording.md D6/D3).

use crate::frame::StreamParameters;
use crate::ingest::h265::{NAL_AUD, NAL_PPS, NAL_SPS, NAL_VPS, nal_unit_type};

use super::{
    BitReader, FALLBACK_HEIGHT, FALLBACK_WIDTH, close_box, open_box, remove_emulation_prevention,
};

/// Fields the muxer and the codec-string derivation need from an HEVC SPS:
/// the `profile_tier_level` structure verbatim, chroma/bit-depth, and the
/// conformance-cropped picture dimensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HevcSpsInfo {
    pub general_profile_space: u8,
    pub general_tier_flag: u8,
    pub general_profile_idc: u8,
    pub general_profile_compatibility_flags: u32,
    pub general_constraint_indicator_flags: [u8; 6],
    pub general_level_idc: u8,
    pub chroma_format_idc: u8,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub max_sub_layers_minus1: u8,
    pub temporal_id_nesting: u8,
    /// `pic_width_in_luma_samples` less the conformance-window crop.
    pub width: u32,
    /// `pic_height_in_luma_samples` less the conformance-window crop.
    pub height: u32,
}

/// Parse an HEVC SPS NAL (2-byte NAL header included, no start code) up to
/// the bit-depth fields (H.265 §7.3.2.2.1). Returns `None` on anything it
/// cannot parse — callers fall back, so garbage input never panics.
pub(super) fn parse_hevc_sps(sps: &[u8]) -> Option<HevcSpsInfo> {
    let header = *sps.first()?;
    if sps.len() < 5 || nal_unit_type(header) != Some(NAL_SPS) {
        return None;
    }
    let rbsp = remove_emulation_prevention(sps.get(2..)?);
    let mut r = BitReader::new(&rbsp);

    r.u(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.u(3)? as u8;
    if max_sub_layers_minus1 > 6 {
        return None;
    }
    let temporal_id_nesting = r.u(1)? as u8;

    // profile_tier_level(profilePresentFlag = 1, max_sub_layers_minus1)
    let general_profile_space = r.u(2)? as u8;
    let general_tier_flag = r.u(1)? as u8;
    let general_profile_idc = r.u(5)? as u8;
    let general_profile_compatibility_flags = r.u(32)?;
    let mut general_constraint_indicator_flags = [0u8; 6];
    for byte in &mut general_constraint_indicator_flags {
        *byte = r.u(8)? as u8;
    }
    let general_level_idc = r.u(8)? as u8;
    // (sub_layer_profile_present_flag, sub_layer_level_present_flag) pairs.
    let mut sub_layer_flags = [(false, false); 6];
    for flags in sub_layer_flags
        .iter_mut()
        .take(usize::from(max_sub_layers_minus1))
    {
        flags.0 = r.u(1)? == 1;
        flags.1 = r.u(1)? == 1;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.u(2)?; // reserved_zero_2bits
        }
    }
    for &(profile_present, level_present) in sub_layer_flags
        .iter()
        .take(usize::from(max_sub_layers_minus1))
    {
        if profile_present {
            // sub_layer profile space/tier/idc + compatibility + constraint
            r.u(2)?;
            r.u(1)?;
            r.u(5)?;
            r.u(32)?;
            for _ in 0..6 {
                r.u(8)?;
            }
        }
        if level_present {
            r.u(8)?; // sub_layer_level_idc
        }
    }

    r.ue()?; // sps_seq_parameter_set_id
    let chroma_format_idc = r.ue()?;
    if chroma_format_idc > 3 {
        return None;
    }
    if chroma_format_idc == 3 {
        r.u(1)?; // separate_colour_plane_flag
    }
    let pic_width_in_luma_samples = r.ue()?;
    let pic_height_in_luma_samples = r.ue()?;
    let (mut crop_l, mut crop_r, mut crop_t, mut crop_b) = (0u32, 0u32, 0u32, 0u32);
    if r.u(1)? == 1 {
        // conformance_window_flag
        crop_l = r.ue()?;
        crop_r = r.ue()?;
        crop_t = r.ue()?;
        crop_b = r.ue()?;
    }
    let bit_depth_luma_minus8 = r.ue()?.try_into().ok()?;
    let bit_depth_chroma_minus8 = r.ue()?.try_into().ok()?;

    // Crop offsets are in chroma-sample units (SubWidthC / SubHeightC).
    let (sub_w, sub_h) = match chroma_format_idc {
        1 => (2, 2), // 4:2:0
        2 => (2, 1), // 4:2:2
        _ => (1, 1), // monochrome / 4:4:4
    };
    let width = pic_width_in_luma_samples.checked_sub(sub_w * (crop_l.checked_add(crop_r)?))?;
    let height = pic_height_in_luma_samples.checked_sub(sub_h * (crop_t.checked_add(crop_b)?))?;

    Some(HevcSpsInfo {
        general_profile_space,
        general_tier_flag,
        general_profile_idc,
        general_profile_compatibility_flags,
        general_constraint_indicator_flags,
        general_level_idc,
        chroma_format_idc: chroma_format_idc as u8,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
        max_sub_layers_minus1,
        temporal_id_nesting,
        width,
        height,
    })
}

/// Track dimensions for the HEVC path (stream/recording.md Design): prefer
/// the ingest-provided resolution, else parse the SPS (with conformance
/// cropping), else the fallback. Always non-zero.
pub(super) fn track_dimensions_hevc(params: &StreamParameters, sps: &[&[u8]]) -> (u32, u32) {
    match (params.width, params.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
        _ => sps
            .first()
            .and_then(|s| parse_hevc_sps(s))
            .map(|i| (i.width, i.height))
            .filter(|&(w, h)| w > 0 && h > 0)
            .unwrap_or((FALLBACK_WIDTH, FALLBACK_HEIGHT)),
    }
}

/// Write the `hvcC` box (HEVCDecoderConfigurationRecord, ISO/IEC 14496-15
/// §8.3.3.1). The profile/tier/level header fields are read from the SPS's
/// `profile_tier_level` — never guessed — and zeroed only when the SPS is
/// unparsable (the derived codec string then rejects the record and the HLS
/// fallback constant takes over, stream/hls.md). `lengthSizeMinusOne = 3`
/// matches the H.264 path's 4-byte NAL lengths. The parameter sets are
/// emitted as one array per non-empty class in VPS (32), SPS (33), PPS (34)
/// order, each with `array_completeness = 1`: the sample entry is `hvc1`,
/// which promises no in-band parameter sets (recording.md D10).
pub(super) fn write_hvcc(buf: &mut Vec<u8>, vps: &[&[u8]], sps: &[&[u8]], pps: &[&[u8]]) {
    let start = open_box(buf, b"hvcC");
    let info = sps.first().and_then(|s| parse_hevc_sps(s));
    let (space, tier, idc, compat, constraints, level, chroma, depth_l, depth_c, layers, nested) =
        match &info {
            Some(i) => (
                i.general_profile_space,
                i.general_tier_flag,
                i.general_profile_idc,
                i.general_profile_compatibility_flags,
                i.general_constraint_indicator_flags,
                i.general_level_idc,
                i.chroma_format_idc,
                i.bit_depth_luma_minus8,
                i.bit_depth_chroma_minus8,
                i.max_sub_layers_minus1 + 1,
                i.temporal_id_nesting,
            ),
            None => (0, 0, 0, 0, [0u8; 6], 0, 0, 0, 0, 0, 0),
        };
    buf.push(1); // configurationVersion
    buf.push((space << 6) | (tier << 5) | (idc & 0x1f));
    buf.extend_from_slice(&compat.to_be_bytes()); // general_profile_compatibility_flags
    buf.extend_from_slice(&constraints); // general_constraint_indicator_flags
    buf.push(level); // general_level_idc
    // reserved 1111b + min_spatial_segmentation_idc = 0 (unknown)
    buf.extend_from_slice(&0xf000u16.to_be_bytes());
    buf.push(0xfc); // reserved 111111b + parallelismType = 0 (unknown)
    buf.push(0xfc | (chroma & 0x03)); // reserved + chroma_format_idc
    buf.push(0xf8 | (depth_l & 0x07)); // reserved + bit_depth_luma_minus8
    buf.push(0xf8 | (depth_c & 0x07)); // reserved + bit_depth_chroma_minus8
    buf.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate = 0 (unspecified)
    // constantFrameRate = 0 | numTemporalLayers | temporalIdNested |
    // lengthSizeMinusOne = 3 (4-byte NAL lengths).
    buf.push(((layers & 0x07) << 3) | ((nested & 0x01) << 2) | 0x03);
    let arrays: [(u8, &[&[u8]]); 3] = [(NAL_VPS, vps), (NAL_SPS, sps), (NAL_PPS, pps)];
    let num_arrays = arrays.iter().filter(|(_, nals)| !nals.is_empty()).count();
    buf.push(num_arrays as u8);
    for (nal_type, nals) in arrays.iter().filter(|(_, nals)| !nals.is_empty()) {
        // array_completeness = 1 (hvc1), reserved = 0, NAL_unit_type.
        buf.push(0x80 | nal_type);
        buf.extend_from_slice(&(nals.len() as u16).to_be_bytes());
        for nal in *nals {
            buf.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            buf.extend_from_slice(nal);
        }
    }
    close_box(buf, start);
}

/// True for the NAL types the H.265 `mdat` path drops: parameter sets
/// (VPS 32 / SPS 33 / PPS 34, which `hvc1` places exclusively in the `hvcC`,
/// recording.md D10) and the access-unit delimiter (35). A corrupt header
/// (forbidden bit set) classifies as nothing and is kept — garbage in, valid
/// boxes out.
pub(super) fn is_hevc_config_nal(nal: &[u8]) -> bool {
    nal.first()
        .and_then(|&b| nal_unit_type(b))
        .is_some_and(|t| matches!(t, NAL_VPS..=NAL_AUD))
}

/// Derive the RFC 6381 / ISO 14496-15 §E.3 `hvc1.*` codec string from the
/// payload of an `hvcC` box. Returns `None` when the record is truncated,
/// not version 1, or carries an all-zero profile_tier_level (the muxer's
/// unparsable-SPS placeholder — advertising `hvc1.0.0.L0` would be a lie).
#[must_use]
pub fn hevc_codec_string(hvcc: &[u8]) -> Option<String> {
    if hvcc.first() != Some(&1) {
        return None;
    }
    let ptl_byte = *hvcc.get(1)?;
    let space = ptl_byte >> 6;
    let tier = (ptl_byte >> 5) & 0x01;
    let profile_idc = ptl_byte & 0x1f;
    let compat = u32::from_be_bytes([*hvcc.get(2)?, *hvcc.get(3)?, *hvcc.get(4)?, *hvcc.get(5)?]);
    let mut constraints = [0u8; 6];
    constraints.copy_from_slice(hvcc.get(6..12)?);
    let level = *hvcc.get(12)?;
    if profile_idc == 0 && compat == 0 && level == 0 {
        return None;
    }
    Some(format_hevc_codec_string(
        space,
        profile_idc,
        compat,
        tier,
        level,
        constraints,
    ))
}

/// Derive the `hvc1.*` codec string straight from an HEVC SPS NAL. Test-only
/// alongside `codec_info_from_params`: the production codec string comes
/// from the init segment's `hvcC` (`hevc_codec_string`, stream/hls.md D7).
#[cfg(test)]
#[must_use]
pub(super) fn hevc_codec_string_from_sps(sps: &[u8]) -> Option<String> {
    let i = parse_hevc_sps(sps)?;
    Some(format_hevc_codec_string(
        i.general_profile_space,
        i.general_profile_idc,
        i.general_profile_compatibility_flags,
        i.general_tier_flag,
        i.general_level_idc,
        i.general_constraint_indicator_flags,
    ))
}

/// ISO/IEC 14496-15 §E.3 formatting, pinned in stream/hls.md:
/// `hvc1.[space]<profile_idc>.<reversed-compat-hex>.[LH]<level>.<constraints>`
/// — profile space `''`/`'A'`/`'B'`/`'C'`, compatibility flags bit-reversed
/// and written as uppercase hex without leading zeros, tier `L`/`H` with the
/// decimal `general_level_idc`, and the six constraint bytes as dot-separated
/// two-digit uppercase hex with trailing zero bytes omitted entirely.
fn format_hevc_codec_string(
    space: u8,
    profile_idc: u8,
    compat: u32,
    tier: u8,
    level: u8,
    constraints: [u8; 6],
) -> String {
    let mut s = String::from("hvc1.");
    match space {
        1 => s.push('A'),
        2 => s.push('B'),
        3 => s.push('C'),
        _ => {}
    }
    s.push_str(&profile_idc.to_string());
    // Annex E.3 reverses the bit order of the 32 compatibility flags.
    s.push_str(&format!(".{:X}", compat.reverse_bits()));
    s.push('.');
    s.push(if tier == 0 { 'L' } else { 'H' });
    s.push_str(&level.to_string());
    let kept = constraints
        .iter()
        .rposition(|&b| b != 0)
        .map_or(0, |i| i + 1);
    for byte in constraints.iter().take(kept) {
        s.push_str(&format!(".{byte:02X}"));
    }
    s
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::test_helpers::h265 as ps;

    /// SPS from an x265 all-intra encode of a 322x242 4:2:0 stream
    /// (`ffmpeg -f lavfi -i testsrc2=size=322x242 -pix_fmt yuv420p -c:v
    /// libx265 -x265-params keyint=1 -f hevc`). 322 is not a multiple of the
    /// 8-sample minimum CU, so the encoder codes 328x248 and signals a
    /// conformance window (right 3, bottom 3, in 2-sample crop units) —
    /// exactly the cropping path this parser must handle. All-intra also
    /// makes x265 signal RExt (profile_idc 4) with two non-zero constraint
    /// bytes, exercising the multi-byte constraint tail of the codec string.
    const CROP_SPS: [u8; 42] = [
        0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9f, 0xa8, 0x00, 0x00, 0x03, 0x00,
        0x00, 0x3c, 0xa0, 0x0a, 0x48, 0x0f, 0x9c, 0x92, 0x65, 0xba, 0x92, 0x4c, 0xaf, 0x01, 0x68,
        0x08, 0x00, 0x00, 0x03, 0x00, 0x08, 0x00, 0x00, 0x03, 0x00, 0xf0, 0x40,
    ];

    #[test]
    fn parses_x265_main_sps() {
        // test_helpers::h265::SPS: x265 Main, 320x240, level 2.0, no crop.
        let info = parse_hevc_sps(&ps::SPS).unwrap();
        assert_eq!(info.general_profile_space, 0);
        assert_eq!(info.general_tier_flag, 0);
        assert_eq!(info.general_profile_idc, 1); // Main
        assert_eq!(info.general_profile_compatibility_flags, 0x6000_0000);
        assert_eq!(
            info.general_constraint_indicator_flags,
            [0x90, 0, 0, 0, 0, 0]
        );
        assert_eq!(info.general_level_idc, 60); // level 2.0
        assert_eq!(info.chroma_format_idc, 1); // 4:2:0
        assert_eq!(info.bit_depth_luma_minus8, 0);
        assert_eq!(info.bit_depth_chroma_minus8, 0);
        assert_eq!((info.width, info.height), (320, 240));
    }

    #[test]
    fn conformance_window_crops_dimensions() {
        // The coded picture is 328x248; the conformance window must crop it
        // to the true 322x242 (offsets are in 2-sample 4:2:0 crop units).
        let info = parse_hevc_sps(&CROP_SPS).unwrap();
        assert_eq!((info.width, info.height), (322, 242));
        assert_eq!(info.general_profile_idc, 4); // RExt (all-intra encode)
    }

    #[test]
    fn codec_string_from_main_sps() {
        // Main (idc 1), compat 0x60000000 bit-reversed -> 0x6, main tier,
        // level 60 (2.0), progressive+frame-only constraints -> "90".
        assert_eq!(
            hevc_codec_string_from_sps(&ps::SPS).unwrap(),
            "hvc1.1.6.L60.90"
        );
    }

    #[test]
    fn codec_string_keeps_all_nonzero_constraint_bytes() {
        // RExt idc 4, compat 0x08000000 reversed -> 0x10, and TWO non-zero
        // constraint bytes; the four trailing zero bytes are omitted.
        assert_eq!(
            hevc_codec_string_from_sps(&CROP_SPS).unwrap(),
            "hvc1.4.10.L60.9F.A8"
        );
    }

    #[test]
    fn codec_string_formats_space_and_tier() {
        // Synthetic: profile space 2 -> 'B' prefix, high tier -> 'H', all
        // constraint bytes zero -> no constraint tail at all.
        assert_eq!(
            format_hevc_codec_string(2, 1, 0x6000_0000, 1, 153, [0; 6]),
            "hvc1.B1.6.H153"
        );
    }

    #[test]
    fn hevc_codec_string_rejects_bad_records() {
        // Truncated record.
        assert_eq!(hevc_codec_string(&[1, 2, 3]), None);
        // Wrong configurationVersion.
        let mut rec = [0u8; 23];
        rec[0] = 0;
        assert_eq!(hevc_codec_string(&rec), None);
        // Version 1 but an all-zero profile_tier_level — the unparsable-SPS
        // placeholder must not advertise "hvc1.0.0.L0".
        rec[0] = 1;
        assert_eq!(hevc_codec_string(&rec), None);
    }

    #[test]
    fn config_nal_filter_covers_vps_sps_pps_aud_only() {
        // Header first bytes: type << 1 (forbidden bit clear).
        assert!(is_hevc_config_nal(&[NAL_VPS << 1, 0x01])); // VPS
        assert!(is_hevc_config_nal(&[NAL_SPS << 1, 0x01])); // SPS
        assert!(is_hevc_config_nal(&[NAL_PPS << 1, 0x01])); // PPS
        assert!(is_hevc_config_nal(&[NAL_AUD << 1, 0x01])); // AUD
        assert!(!is_hevc_config_nal(&[0x28, 0x01])); // IDR_N_LP (20)
        assert!(!is_hevc_config_nal(&[0x4e, 0x01])); // prefix SEI (39)
        // Forbidden bit set: corrupt header classifies as nothing -> kept.
        assert!(!is_hevc_config_nal(&[0x80 | (NAL_VPS << 1), 0x01]));
        assert!(!is_hevc_config_nal(&[]));
    }

    #[test]
    fn sps_parser_is_total_on_garbage() {
        assert_eq!(parse_hevc_sps(&[]), None);
        assert_eq!(parse_hevc_sps(&[0x42]), None);
        // Right NAL type but a truncated body.
        assert_eq!(parse_hevc_sps(&[0x42, 0x01, 0x01]), None);
        // Wrong NAL type (a VPS) is not an SPS.
        assert_eq!(parse_hevc_sps(&ps::VPS), None);
    }
}
