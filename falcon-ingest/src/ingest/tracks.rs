//! Choosing the streams to play, and their codec parameters.

use std::time::Duration;

use bytes::Bytes;
use falcon_core::CameraId;
use falcon_media::nal::parse_avcc_parameter_sets;
use falcon_media::{AudioCodec, AudioParameters, PcmLaw, StreamParameters, VideoCodec, h265};
use retina::codec::{ParametersRef, VideoParameters};
use tracing::warn;

/// Map an SDP stream's `(media, encoding_name)` to the codec Falcon ingests,
/// or `None` for anything unsupported. H.264 and H.265 are equally preferred
/// (the first video stream in SDP order wins); everything else — audio, MJPEG,
/// proprietary — is not a video candidate.
pub(super) fn supported_video_codec(media: &str, encoding_name: &str) -> Option<VideoCodec> {
    if media != "video" {
        return None;
    }
    match encoding_name {
        "h264" => Some(VideoCodec::H264),
        "h265" => Some(VideoCodec::H265),
        _ => None,
    }
}

/// Select the first supported SDP audio stream: AAC per RFC 3640
/// (`mpeg4-generic`, AAC-hbr — the only mode retina's depacketizer accepts) or
/// G.711 PCM (RFC 3551 `pcmu`/`pcma`). Returns the stream index plus the
/// session-lifetime [`AudioParameters`] the muxer needs for the audio sample
/// entry. Unsupported or malformed audio streams are skipped with a warn
/// naming the codec — never fatal to video. Opus (RFC 7587) is recognized but
/// skipped: the pinned retina 0.4 series ships no Opus depacketizer, and
/// SETting UP a stream retina cannot depacketize would fail the whole session
/// at `demuxed()`.
pub(super) fn select_audio_stream(
    camera_id: CameraId,
    streams: &[retina::client::Stream],
) -> Option<(usize, AudioParameters)> {
    for (i, s) in streams.iter().enumerate() {
        if s.media() != "audio" {
            continue;
        }
        match s.encoding_name() {
            "mpeg4-generic" => {
                // The depacketizer only builds for AAC-hbr with the standard
                // sizeLength=13/indexLength=3/indexDeltaLength=3 fmtp; any
                // other mode leaves the stream without parameters and it is
                // ignored (AAC).
                let Some(ParametersRef::Audio(ap)) = s.parameters() else {
                    warn!(camera_id = %camera_id,
                        "AAC audio stream has unsupported fmtp (non-hbr mode?); \
                         ignoring audio, continuing video-only");
                    continue;
                };
                let asc = Bytes::copy_from_slice(ap.extra_data());
                let channels = parse_asc_channels(&asc)
                    .or_else(|| s.channels().map(std::num::NonZeroU16::get))
                    .unwrap_or(1);
                return Some((
                    i,
                    AudioParameters {
                        codec: AudioCodec::Aac,
                        sample_rate: ap.clock_rate(),
                        channels,
                        audio_specific_config: asc,
                        frame_length: ap.frame_length().map(std::num::NonZeroU32::get),
                        law: None,
                    },
                ));
            }
            law @ ("pcmu" | "pcma") => {
                let law = if law == "pcmu" {
                    PcmLaw::Ulaw
                } else {
                    PcmLaw::Alaw
                };
                return Some((
                    i,
                    AudioParameters {
                        codec: AudioCodec::Pcm,
                        // G.711 is 8000 Hz mono (RFC 3551 §4.5.14).
                        sample_rate: s.clock_rate_hz(),
                        channels: 1,
                        audio_specific_config: Bytes::new(),
                        frame_length: None,
                        law: Some(law),
                    },
                ));
            }
            "opus" => {
                warn!(camera_id = %camera_id,
                    "camera offers an Opus audio stream, which the pinned \
                     retina 0.4 series cannot depacketize (no RFC 7587 \
                     support); ignoring audio, continuing video-only");
            }
            other => {
                warn!(camera_id = %camera_id, codec = other,
                    "unsupported audio codec; ignoring audio, continuing video-only");
            }
        }
    }
    None
}

/// Read the channel count from an AudioSpecificConfig (ISO/IEC 14496-3
/// §1.6.2.1): 5-bit audioObjectType (with the 6-bit extension escape), 4-bit
/// samplingFrequencyIndex (with the 24-bit escape), then the 4-bit
/// channelConfiguration. Returns `None` on truncation or a
/// program-config-element (channelConfiguration 0) — callers fall back to
/// the SDP rtpmap channel count.
pub(super) fn parse_asc_channels(asc: &[u8]) -> Option<u16> {
    let mut pos = 0usize; // bit cursor
    let mut read = |n: u32| -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = asc.get(pos / 8)?;
            v = (v << 1) | u32::from((byte >> (7 - (pos % 8))) & 1);
            pos += 1;
        }
        Some(v)
    };
    let mut object_type = read(5)?;
    if object_type == 31 {
        object_type = 32 + read(6)?;
    }
    let _ = object_type;
    let freq_index = read(4)?;
    if freq_index == 15 {
        read(24)?; // explicit samplingFrequency
    }
    let channel_config = read(4)?;
    match channel_config {
        1..=6 => Some(channel_config as u16),
        7 => Some(8),
        // 0 (program_config_element) and reserved values: unknown here.
        _ => None,
    }
}

/// Build [`StreamParameters`] from retina's [`VideoParameters`]. Parameter-set
/// NALs are extracted from the codec's decoder-configuration record
/// (`extra_data`: avcC for H.264, hvcC for H.265 — retina builds both from
/// the SDP `sprop-*` fmtp parameters) and re-framed as Annex-B;
/// width/height/framerate come from the SPS as parsed by retina.
pub(super) fn stream_parameters_from_video(
    codec: VideoCodec,
    vp: &VideoParameters,
) -> StreamParameters {
    let (vps, sps, pps) = match codec {
        VideoCodec::H264 => {
            let (sps, pps) = parse_avcc_parameter_sets(vp.extra_data());
            (Vec::new(), sps, pps)
        }
        VideoCodec::H265 => h265::parse_hvcc_parameter_sets(vp.extra_data()),
    };
    let (width, height) = vp.pixel_dimensions();
    // retina reports the frame *period* as `(numerator, denominator)` seconds,
    // so fps = denominator / numerator.
    let framerate = vp.frame_rate().and_then(|(num, den)| {
        if num == 0 {
            None
        } else {
            Some(den as f32 / num as f32)
        }
    });
    StreamParameters {
        video_codec: Some(codec),
        sps,
        pps,
        vps,
        width: Some(width),
        height: Some(height),
        framerate,
        audio: None,
    }
}

/// How long after the session's first frame one stamped `secs` comes. That
/// frame sets `first`.
pub(super) fn since_first(first: &mut Option<f64>, secs: f64) -> Duration {
    Duration::from_secs_f64((secs - *first.get_or_insert(secs)).max(0.0))
}
