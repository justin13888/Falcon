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
