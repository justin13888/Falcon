//! The codec, size and bandwidth a playlist states for a stream.

use super::annexb::strip_start_code;
use super::dimensions::parse_sps_dimensions;
use super::hevc::hevc_codec_string;
use super::{FALLBACK_HEIGHT, FALLBACK_WIDTH};
use crate::frame::{StreamParameters, VideoCodec};

// ---------------------------------------------------------------------------
// SPS-derived codec info (CODECS string + resolution) — stream/hls.md
// ---------------------------------------------------------------------------

/// Codec + resolution derived from a stream's SPS, used to render the HLS
/// master playlist's `CODECS` and `BANDWIDTH` attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamCodecInfo {
    /// RFC 6381 codec string, e.g. `avc1.42c01f`.
    pub codec: String,
    pub width: u32,
    pub height: u32,
}

impl StreamCodecInfo {
    /// Resolution-based bandwidth estimate (stream/hls.md): the pixel count
    /// scaled by a lumped bits-per-pixel factor of 2, floored so tiny/unknown
    /// resolutions still advertise a plausible variant.
    #[must_use]
    pub fn bandwidth(&self) -> u64 {
        (u64::from(self.width) * u64::from(self.height) * 2).max(500_000)
    }
}

/// Derive the RFC 6381 `avc1.PPCCLL` codec string from an SPS NAL
/// (profile_idc / constraint-flags / level_idc = the 3 bytes after the NAL
/// header). Returns `None` if the SPS is too short.
#[must_use]
pub fn avc_codec_string(sps_annexb: &[u8]) -> Option<String> {
    let sps = strip_start_code(sps_annexb);
    if sps.len() < 4 {
        return None;
    }
    Some(format!("avc1.{:02x}{:02x}{:02x}", sps[1], sps[2], sps[3]))
}

/// Derive codec + resolution from stream parameters, dispatching on
/// `video_codec` exactly as the muxer does. Total: falls back to parsed SPS
/// dimensions, then to a default resolution; returns `None` when the SPS is
/// unusable for a codec string.
///
/// Test-only since the HLS master playlist moved to init-segment-derived
/// codec info (`codec_info_from_init`, stream/hls.md D7): it survives as the
/// params-side cross-check in the init round-trip tests below — no
/// production path derives codec info without an init segment anymore.
#[cfg(test)]
pub(super) fn codec_info_from_params(params: &StreamParameters) -> Option<StreamCodecInfo> {
    let sps: Vec<&[u8]> = params.sps.iter().map(|n| strip_start_code(n)).collect();
    if params.video_codec == Some(VideoCodec::H265) {
        let codec = super::hevc::hevc_codec_string_from_sps(sps.first()?)?;
        let (width, height) = super::hevc::track_dimensions_hevc(params, &sps);
        return Some(StreamCodecInfo {
            codec,
            width,
            height,
        });
    }
    let codec = avc_codec_string(params.sps.first()?)?;
    let (width, height) = track_dimensions(params, &sps);
    Some(StreamCodecInfo {
        codec,
        width,
        height,
    })
}

/// Walk `moov > trak > mdia > minf > stbl > stsd` of an fMP4 init segment
/// and return the sample-entry list (past the stsd FullBox header).
pub(super) fn stsd_entries(init: &[u8]) -> Option<&[u8]> {
    let moov = find_child(init, b"moov")?;
    let trak = find_child(moov, b"trak")?;
    let mdia = find_child(trak, b"mdia")?;
    let minf = find_child(mdia, b"minf")?;
    let stbl = find_child(minf, b"stbl")?;
    let stsd = find_child(stbl, b"stsd")?;
    // stsd is a FullBox with an entry_count before its child sample entries.
    stsd.get(8..)
}

/// The video codec an fMP4 init segment declares, by its sample entry's
/// four-character code (`avc1` → H.264, `hvc1` → H.265). Used by the HLS
/// fallback selection (stream/hls.md D7): only a stream *known* to be HEVC
/// may fall back to the HEVC codec string.
#[must_use]
pub fn init_video_codec(init: &[u8]) -> Option<VideoCodec> {
    let entries = stsd_entries(init)?;
    if find_child(entries, b"avc1").is_some() {
        Some(VideoCodec::H264)
    } else if find_child(entries, b"hvc1").is_some() {
        Some(VideoCodec::H265)
    } else {
        None
    }
}

/// Derive codec + resolution from an fMP4 init segment produced by
/// [`Mp4SegmentMuxer`](super::Mp4SegmentMuxer), dispatching on the sample entry's four-character
/// code (`avc1` → `avcC`, `hvc1` → `hvcC`; stream/hls.md D7). Returns
/// `None` on any structural surprise.
#[must_use]
pub fn codec_info_from_init(init: &[u8]) -> Option<StreamCodecInfo> {
    let entries = stsd_entries(init)?;
    if let Some(avc1) = find_child(entries, b"avc1") {
        // avc1: 78 bytes of sample-entry header precede the child boxes;
        // width and height are u16s at offsets 24 and 26.
        let width = u16::from_be_bytes([*avc1.get(24)?, *avc1.get(25)?]);
        let height = u16::from_be_bytes([*avc1.get(26)?, *avc1.get(27)?]);
        let avc1_children = avc1.get(78..)?;
        let avcc = find_child(avc1_children, b"avcC")?;
        let profile = *avcc.get(1)?;
        let compat = *avcc.get(2)?;
        let level = *avcc.get(3)?;
        return Some(StreamCodecInfo {
            codec: format!("avc1.{profile:02x}{compat:02x}{level:02x}"),
            width: u32::from(width),
            height: u32::from(height),
        });
    }
    // hvc1: same VisualSampleEntry layout, hvcC child.
    let hvc1 = find_child(entries, b"hvc1")?;
    let width = u16::from_be_bytes([*hvc1.get(24)?, *hvc1.get(25)?]);
    let height = u16::from_be_bytes([*hvc1.get(26)?, *hvc1.get(27)?]);
    let hvc1_children = hvc1.get(78..)?;
    let hvcc = find_child(hvc1_children, b"hvcC")?;
    let codec = hevc_codec_string(hvcc)?;
    Some(StreamCodecInfo {
        codec,
        width: u32::from(width),
        height: u32::from(height),
    })
}

/// Return the payload of the first child box of `data` with the given type.
pub(super) fn find_child<'a>(data: &'a [u8], want: &[u8; 4]) -> Option<&'a [u8]> {
    let mut i = 0;
    while i + 8 <= data.len() {
        let size = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        let box_type = &data[i + 4..i + 8];
        // A size of 0 means "to end of file"; 1 means a 64-bit largesize.
        let end = match size {
            0 => data.len(),
            1 => return None, // 64-bit boxes are never emitted by our muxer.
            s if s >= 8 && i + s <= data.len() => i + s,
            _ => return None,
        };
        if box_type == want {
            return data.get(i + 8..end);
        }
        i = end;
    }
    None
}

/// Choose the track's pixel dimensions (stream/recording.md Design: from the
/// SPS). The stream parameters carry the ingest's own SPS-derived resolution
/// (retina's `pixel_dimensions`, the synthetic source's configured size), so
/// they are preferred; a direct SPS parse is the fallback when they are
/// absent, and a default keeps the muxer total on garbage input. Always
/// returns a non-zero resolution.
pub(super) fn track_dimensions(params: &StreamParameters, sps: &[&[u8]]) -> (u32, u32) {
    match (params.width, params.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
        _ => sps
            .first()
            .and_then(|s| parse_sps_dimensions(s))
            .filter(|&(w, h)| w > 0 && h > 0)
            .unwrap_or((FALLBACK_WIDTH, FALLBACK_HEIGHT)),
    }
}
