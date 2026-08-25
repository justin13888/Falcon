//! Media frame produced by camera ingest and consumed by the recorder / CV.

use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// One unit of media produced by an ingest source. For video, "frame" means
/// "an access unit" -- the bytes of a single H.264/H.265 access unit
/// (typically one NAL or a sequence of NALs delivered together) in
/// Annex-B form (each NAL prefixed by `0x00000001`).
#[derive(Debug, Clone)]
pub struct MediaFrame {
    pub payload: Bytes,
    pub kind: FrameKind,
    /// Presentation timestamp relative to the start of the stream.
    pub pts: Duration,
    /// Decode timestamp. Equal to `pts` for streams without B-frames.
    pub dts: Duration,
    /// True for video keyframes (IDR for H.264, IRAP for H.265).
    pub is_keyframe: bool,
    /// Wall-clock receive time, populated by the ingest source.
    pub received_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameKind {
    Video(VideoCodec),
    Audio(AudioCodec),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    H264,
    H265,
}

impl VideoCodec {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    Aac,
    Opus,
    Pcm,
}

/// G.711 companding law (RFC 3551 payload types 0 and 8). Carried in
/// [`AudioParameters`] so the muxer can pick the `ulaw`/`alaw` sample entry
/// ([recording](../../docs/stream/recording.md) "Audio track").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PcmLaw {
    /// µ-law (RTP payload type 0, SDP `PCMU`).
    Ulaw,
    /// A-law (RTP payload type 8, SDP `PCMA`).
    Alaw,
}

/// Audio session metadata captured at RTSP setup time, fixed for the
/// lifetime of one ingest `start` ([ingest](../../docs/stream/ingest.md)
/// A7). The muxer needs it to build the audio sample entry; nothing here
/// changes per frame.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioParameters {
    pub codec: AudioCodec,
    /// Samples per second; also the audio track's fMP4 timescale
    /// ([recording](../../docs/stream/recording.md) "Audio track").
    pub sample_rate: u32,
    pub channels: u16,
    /// AAC only: the AudioSpecificConfig verbatim from the SDP fmtp
    /// `config`, copied into the `esds`. Empty for Opus/PCM.
    pub audio_specific_config: Bytes,
    /// AAC only: samples per access unit (1024, or 960 for the 960-frame
    /// variant), read from the AudioSpecificConfig.
    pub frame_length: Option<u32>,
    /// PCM only: the G.711 companding law.
    pub law: Option<PcmLaw>,
}

/// Optional metadata extracted from an RTSP session at setup time. The
/// muxer needs the SPS/PPS or VPS to build the fMP4 init segment.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamParameters {
    pub video_codec: Option<VideoCodec>,
    /// SPS NAL units in Annex-B form (each prefixed with `0x00000001`).
    pub sps: Vec<Bytes>,
    /// PPS NAL units.
    pub pps: Vec<Bytes>,
    /// VPS NAL units (H.265 only).
    pub vps: Vec<Bytes>,
    /// Source resolution if reported by the camera.
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Source framerate. We don't act on this -- segments are cut on
    /// keyframe boundaries -- but it's nice for the GraphQL `Camera.info`.
    pub framerate: Option<f32>,
    /// Audio stream metadata when the session carries a supported audio
    /// stream; `None` for the (majority) audio-less camera, whose output is
    /// byte-identical to the audio-free format
    /// ([recording](../../docs/stream/recording.md) "Audio track").
    pub audio: Option<AudioParameters>,
}

impl StreamParameters {
    /// Byte-exact comparison of the codec configuration against in-band
    /// parameter sets. Cameras that re-send identical parameter sets on every
    /// keyframe compare equal — only a *changed* configuration differs
    /// ([recording](../../docs/stream/recording.md) parameter rollover). The
    /// comparison is codec-symmetric: on H.264 both `vps` sides are empty and
    /// compare trivially equal, so H.265's third set costs H.264 nothing.
    #[must_use]
    pub fn codec_config_eq(&self, sets: &ParameterSets) -> bool {
        self.vps == sets.vps && self.sps == sets.sps && self.pps == sets.pps
    }
}

/// One complete in-band codec configuration extracted from an access unit,
/// each NAL Annex-B framed (the `StreamParameters` form, so comparison against
/// SDP-derived sets is byte-exact). `vps` is populated on H.265 only; for
/// H.264 it is always empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParameterSets {
    /// VPS NAL units (H.265 only; empty for H.264).
    pub vps: Vec<Bytes>,
    /// SPS NAL units.
    pub sps: Vec<Bytes>,
    /// PPS NAL units.
    pub pps: Vec<Bytes>,
}
