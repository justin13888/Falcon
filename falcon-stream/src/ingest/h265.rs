//! H.265 (HEVC) NAL-layer helpers for the ingest path (stream/ingest.md
//! "H.265 (HEVC) demux").
//!
//! RTP depacketization itself (RFC 7798 single NAL / AP / FU reassembly) is
//! retina's job — Falcon never sees an RTP packet boundary (ingest.md A1).
//! What lives here is the NAL-header arithmetic the ingest needs on top of
//! whole access units: the 6-bit `nal_unit_type` read, IRAP classification
//! (keyframe rule D3), and extraction of VPS/SPS/PPS from the
//! `HEVCDecoderConfigurationRecord` retina exposes as `extra_data` — the
//! exact H.265 counterpart of the avcC path.

use bytes::Bytes;

use super::{annex_b_framed, read_length_prefixed};

/// `nal_unit_type` for a Video Parameter Set (`VPS_NUT`, H.265 §7.4.2.2).
pub(crate) const NAL_VPS: u8 = 32;
/// `nal_unit_type` for a Sequence Parameter Set (`SPS_NUT`).
pub(crate) const NAL_SPS: u8 = 33;
/// `nal_unit_type` for a Picture Parameter Set (`PPS_NUT`).
pub(crate) const NAL_PPS: u8 = 34;
/// `nal_unit_type` for an Access Unit Delimiter (`AUD_NUT`).
pub(crate) const NAL_AUD: u8 = 35;

/// Read the 6-bit `nal_unit_type` from the first byte of a 2-byte H.265 NAL
/// header (bits 1..6). `None` if the `forbidden_zero_bit` is set — such a
/// header is corrupt and must not classify as anything.
pub(crate) fn nal_unit_type(first_header_byte: u8) -> Option<u8> {
    (first_header_byte & 0x80 == 0).then_some((first_header_byte >> 1) & 0x3f)
}

/// True for IRAP NAL unit types — `BLA_W_LP` (16) through `RSV_IRAP_VCL23`
/// (23) inclusive, covering `IDR_W_RADL` (19), `IDR_N_LP` (20), and `CRA_NUT`
/// (21). An access unit containing any of these is a keyframe, the H.265 half
/// of the codec-symmetric rule (ingest.md D3).
pub(crate) fn is_irap(nal_unit_type: u8) -> bool {
    (16..=23).contains(&nal_unit_type)
}

/// Extract VPS, SPS, and PPS NAL units from an
/// `HEVCDecoderConfigurationRecord` (ISO/IEC 14496-15 §8.3.3.1 — retina's
/// `extra_data` form for H.265) and return each Annex-B framed, in
/// `(vps, sps, pps)` order. As on the avcC path, malformed input yields
/// whatever was parsed before the defect rather than erroring — the muxer
/// degrades gracefully on missing parameter sets.
pub(crate) fn parse_hvcc_parameter_sets(extra: &[u8]) -> (Vec<Bytes>, Vec<Bytes>, Vec<Bytes>) {
    let mut vps = Vec::new();
    let mut sps = Vec::new();
    let mut pps = Vec::new();
    // configurationVersion(1) + 21 bytes of profile/tier/level, chroma, bit
    // depth, frame-rate and length-size fields + numOfArrays(1) => the arrays
    // begin at offset 23; version must be 1.
    if extra.len() < 23 || extra[0] != 1 {
        return (vps, sps, pps);
    }
    let num_arrays = extra[22] as usize;
    let mut i = 23;
    for _ in 0..num_arrays {
        // array_completeness(1) reserved(1) NAL_unit_type(6), then numNalus(2).
        let Some(&array_header) = extra.get(i) else {
            return (vps, sps, pps);
        };
        let nal_type = array_header & 0x3f;
        let Some(num_nalus) = extra
            .get(i + 1)
            .zip(extra.get(i + 2))
            .map(|(&hi, &lo)| u16::from_be_bytes([hi, lo]) as usize)
        else {
            return (vps, sps, pps);
        };
        i += 3;
        for _ in 0..num_nalus {
            match read_length_prefixed(extra, i) {
                Some((nal, next)) => {
                    match nal_type {
                        NAL_VPS => vps.push(annex_b_framed(nal)),
                        NAL_SPS => sps.push(annex_b_framed(nal)),
                        NAL_PPS => pps.push(annex_b_framed(nal)),
                        // SEI or reserved arrays: not parameter sets.
                        _ => {}
                    }
                    i = next;
                }
                None => return (vps, sps, pps),
            }
        }
    }
    (vps, sps, pps)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Build a minimal `HEVCDecoderConfigurationRecord` around the given NAL
    /// arrays: 23 header bytes (version 1, the rest zeroed — the parser reads
    /// only version and `numOfArrays`), then one array per entry.
    fn hvcc(arrays: &[(u8, &[&[u8]])]) -> Vec<u8> {
        let mut out = vec![0u8; 22];
        out[0] = 1; // configurationVersion
        out.push(arrays.len() as u8); // numOfArrays
        for &(nal_type, nals) in arrays {
            out.push(0x80 | nal_type); // array_completeness=1, NAL_unit_type
            out.extend_from_slice(&(nals.len() as u16).to_be_bytes());
            for nal in nals {
                out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
                out.extend_from_slice(nal);
            }
        }
        out
    }

    fn framed(nal: &[u8]) -> Vec<u8> {
        let mut out = vec![0x00, 0x00, 0x00, 0x01];
        out.extend_from_slice(nal);
        out
    }

    #[test]
    fn nal_unit_type_reads_six_bits() {
        // VPS header byte: type 32 => (32 << 1) = 0x40.
        assert_eq!(nal_unit_type(0x40), Some(NAL_VPS));
        // IDR_N_LP (20) => 0x28 — the type emitted by x265 for keyframes.
        assert_eq!(nal_unit_type(0x28), Some(20));
        // TRAIL_R (1) => 0x02.
        assert_eq!(nal_unit_type(0x02), Some(1));
    }

    #[test]
    fn forbidden_zero_bit_rejects_header() {
        // 0xa8 is IDR_N_LP with the forbidden bit set: corrupt, no type.
        assert_eq!(nal_unit_type(0xa8), None);
    }

    #[test]
    fn irap_covers_types_16_through_23_inclusive() {
        assert!(!is_irap(15)); // RADL_R: leading picture, not IRAP
        assert!(is_irap(16)); // BLA_W_LP
        assert!(is_irap(19)); // IDR_W_RADL
        assert!(is_irap(20)); // IDR_N_LP
        assert!(is_irap(21)); // CRA_NUT
        assert!(is_irap(23)); // RSV_IRAP_VCL23
        assert!(!is_irap(24)); // RSV_VCL24: reserved non-IRAP
        assert!(!is_irap(NAL_VPS));
    }

    #[test]
    fn parses_vps_sps_pps_from_hvcc() {
        // Real parameter sets from an x265 encode (320x240).
        let vps: &[u8] = &crate::test_helpers::h265::VPS;
        let sps: &[u8] = &crate::test_helpers::h265::SPS;
        let pps: &[u8] = &crate::test_helpers::h265::PPS;
        let record = hvcc(&[(NAL_VPS, &[vps]), (NAL_SPS, &[sps]), (NAL_PPS, &[pps])]);

        let (out_vps, out_sps, out_pps) = parse_hvcc_parameter_sets(&record);
        assert_eq!(out_vps.len(), 1);
        assert_eq!(out_sps.len(), 1);
        assert_eq!(out_pps.len(), 1);
        assert_eq!(&out_vps[0][..], &framed(vps)[..]);
        assert_eq!(&out_sps[0][..], &framed(sps)[..]);
        assert_eq!(&out_pps[0][..], &framed(pps)[..]);
    }

    #[test]
    fn hvcc_skips_non_parameter_arrays() {
        // A prefix-SEI array (type 39) must be ignored, not misfiled.
        let sei: &[u8] = &[0x4e, 0x01, 0xaa];
        let vps: &[u8] = &crate::test_helpers::h265::VPS;
        let record = hvcc(&[(39, &[sei]), (NAL_VPS, &[vps])]);
        let (out_vps, out_sps, out_pps) = parse_hvcc_parameter_sets(&record);
        assert_eq!(out_vps.len(), 1);
        assert!(out_sps.is_empty() && out_pps.is_empty());
    }

    #[test]
    fn hvcc_parsing_tolerates_truncated_record() {
        // Version byte only: no parameter sets, no panic.
        let (vps, sps, pps) = parse_hvcc_parameter_sets(&[0x01]);
        assert!(vps.is_empty() && sps.is_empty() && pps.is_empty());
        // Record truncated mid-array: whatever parsed before the defect.
        let vps_nal: &[u8] = &crate::test_helpers::h265::VPS;
        let mut record = hvcc(&[(NAL_VPS, &[vps_nal]), (NAL_SPS, &[vps_nal])]);
        record.truncate(23 + 3 + 2 + vps_nal.len() + 2); // cut inside array 2
        let (vps, sps, pps) = parse_hvcc_parameter_sets(&record);
        assert_eq!(vps.len(), 1);
        assert!(sps.is_empty() && pps.is_empty());
    }

    #[test]
    fn hvcc_rejects_wrong_version() {
        let vps: &[u8] = &crate::test_helpers::h265::VPS;
        let mut record = hvcc(&[(NAL_VPS, &[vps])]);
        record[0] = 0;
        let (vps, sps, pps) = parse_hvcc_parameter_sets(&record);
        assert!(vps.is_empty() && sps.is_empty() && pps.is_empty());
    }
}
