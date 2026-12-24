//! Checking a camera before it is added (adr/0078).

use kynos::prelude::*;
use serde::{Deserialize, Serialize};

use super::cameras::CameraCredentialsInput;

/// A camera to check. Nothing of it is stored.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct CheckCamera {
    /// An `rtsp://` URL, without credentials in it.
    pub url: String,
    /// The lower-resolution stream analysis would decode.
    pub substream_url: Option<String>,
    /// The camera's ONVIF device service, `http` or `https`. The ONVIF
    /// checks are skipped when absent.
    pub onvif_url: Option<String>,
    /// RTSP transport, `tcp` or `udp`; `tcp` when absent.
    pub transport: Option<String>,
    pub credentials: Option<CameraCredentialsInput>,
}

/// How a camera, or one check of it, came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum CameraCheckStatus {
    /// Did not run, and does not count.
    Skip,
    Pass,
    /// Falcon records the camera, but something it offers is degraded.
    Warn,
    /// Falcon cannot record the camera.
    Fail,
}

/// What was checked, as `falcon camera doctor` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum CameraCheckId {
    /// The main stream delivers frames.
    RtspMain,
    /// The main stream's codec, profile and frame rate.
    Codec,
    /// Keyframes come often enough to cut segments on.
    Gop,
    /// The main stream carries no B-frames.
    BFrames,
    /// A substream is given and delivers frames.
    RtspSub,
    /// Some stream can be analysed.
    AnalysisSource,
    /// The main stream records, and what was recorded reads back.
    Record,
    /// The analysed stream decodes.
    Decode,
    /// Motion detection ran.
    Motion,
    /// Object detection ran.
    Inference,
    /// A still was made.
    Snapshot,
    /// The camera answers ONVIF.
    OnvifDevice,
    /// The camera sends ONVIF events.
    OnvifEvents,
}

/// One check of a camera.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CameraCheckResult {
    pub id: CameraCheckId,
    pub status: CameraCheckStatus,
    /// Machine-readable reasons, none for a pass
    /// (docs/reference/camera-report-v2.md).
    pub codes: Vec<String>,
    /// The underlying error, with hosts and credentials removed.
    pub detail: Option<String>,
}

/// What one of a camera's streams was seen to carry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct CheckedStream {
    /// Whether it answered and delivered frames; nothing else is known of
    /// one that did not.
    pub reachable: bool,
    /// `h264` or `h265`.
    pub codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub framerate: Option<f64>,
    pub keyframe_interval_seconds: Option<f64>,
}

/// How a camera did when it was run through ingest, recording and analysis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct CameraCheck {
    /// The worst of `checks`: `pass`, `warn` or `fail`.
    pub verdict: CameraCheckStatus,
    /// Every check once, in a fixed order.
    pub checks: Vec<CameraCheckResult>,
    pub main: CheckedStream,
    /// Absent when no substream was given.
    pub substream: Option<CheckedStream>,
}
