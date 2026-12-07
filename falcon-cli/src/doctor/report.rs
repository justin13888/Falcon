//! The `falcon-camera-report/v2` document (docs/reference/camera-report-v2.md).
//!
//! Every struct denies unknown fields, so `falcon camera verify` rejects a
//! document carrying anything the doctor does not emit.

use falcon_core::RtspTransport;
use falcon_ingest::StreamObservation;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use url::Url;

use super::observe::{Observations, Stage};
use super::redact::{Redactor, serial_hash};
use super::verdict::{Assessment, CheckId, Status, Verdict};

/// The pinned schema identifier.
pub const SCHEMA: &str = "falcon-camera-report/v2";

/// One `falcon-camera-report/v2` document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraReport {
    pub schema: String,
    pub falcon_version: String,
    pub recorded_at: String,
    pub verdict: Verdict,
    pub device: DeviceBlock,
    pub main: StreamBlock,
    pub sub: Option<StreamBlock>,
    pub record: Option<RecordBlock>,
    pub analysis: Option<AnalysisBlock>,
    pub inference: Option<InferenceBlock>,
    pub onvif: OnvifBlock,
    pub checks: Vec<CheckBlock>,
}

/// ONVIF `GetDeviceInformation`; all null when ONVIF was not reached.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceBlock {
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub firmware: Option<String>,
    pub hardware_id: Option<String>,
    /// Never the serial itself ([`serial_hash`]).
    pub serial_hash: Option<String>,
}

/// One RTSP stream, measured from its bitstream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamBlock {
    /// `scheme://<redacted>/path`.
    pub url: String,
    /// `tcp` | `udp`.
    pub transport: String,
    /// Whether the stream answered and delivered frames.
    pub reachable: bool,
    /// `h264` | `h265`; null when unreachable.
    pub codec: Option<String>,
    pub profile: Option<String>,
    pub bit_depth: Option<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub framerate: Option<f64>,
    pub bitrate_kbps: Option<u64>,
    pub keyframe_interval_frames: Option<u32>,
    pub keyframe_interval_seconds: Option<f64>,
    /// `in_band` | `sdp_only` | `session_start`.
    pub parameter_sets: Option<String>,
    /// Whether B-frames were seen; null when the stream was not observed
    /// long enough (only the main stream's record window looks).
    pub b_frames: Option<bool>,
}

/// The record-and-demux stage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordBlock {
    pub requested_seconds: u64,
    pub media_seconds: f64,
    pub frames: u64,
    pub keyframes: u64,
    pub recordings: u32,
    pub fragments: u32,
    pub chunks: u32,
    pub init_ok: bool,
    pub fragments_verified: u32,
    pub samples: u64,
    pub unaligned_fragments: u32,
    pub decoded_pictures: Option<u32>,
}

/// The decode, motion and snapshot stage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalysisBlock {
    /// `substream` | `main_keyframes`.
    pub source: String,
    pub codec: String,
    pub frames_fed: u64,
    pub frames_decoded: u64,
    pub decode_errors: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frames_sampled: u64,
    pub motion_frames: u64,
    pub max_regions: u32,
    pub snapshot: Option<SnapshotBlock>,
}

/// The JPEG still. Its pixels never enter the report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotBlock {
    pub width: u32,
    pub height: u32,
    pub jpeg_bytes: u64,
}

/// The inference pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceBlock {
    pub detector: String,
    pub provider: Option<String>,
    pub regions: u32,
    pub detections: u32,
    pub labels: Vec<String>,
    pub latency_ms: u64,
}

/// The ONVIF services.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnvifBlock {
    pub reachable: bool,
    /// `scheme://<redacted>/path`; null when ONVIF was not reached.
    pub device_service: Option<String>,
    pub profiles: Vec<String>,
    pub audio: Option<bool>,
    pub audio_codec: Option<String>,
    /// Whether a pull-point subscription opened; null when not tried.
    pub events: Option<bool>,
    pub motion_notifications: Option<u32>,
}

/// One check's outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckBlock {
    pub id: CheckId,
    pub status: Status,
    pub codes: Vec<String>,
    /// The underlying error, redacted.
    pub detail: Option<String>,
}

/// The stream URLs the run used, for the report's redacted `url` fields.
#[derive(Debug, Clone)]
pub struct StreamUrls {
    pub main: Url,
    pub sub: Option<Url>,
    pub transport: RtspTransport,
}

/// Assemble the report. Every free-text field passes through `redactor`,
/// taught first every endpoint the run addressed on a device's word.
#[must_use]
pub fn build_report(
    obs: &Observations,
    assessment: &Assessment,
    urls: &StreamUrls,
    redactor: &Redactor,
    falcon_version: &str,
    now: Timestamp,
) -> CameraReport {
    let mut redactor = redactor.clone();
    for url in &obs.addressed {
        redactor.learn_url(url);
    }
    let redactor = &redactor;
    let transport = match urls.transport {
        RtspTransport::Tcp => "tcp",
        RtspTransport::Udp => "udp",
    };
    let b_frames = obs.record.done().map(|r| r.b_frames.present());
    let main = stream_block(
        redactor.url(&urls.main),
        transport,
        obs.main.as_ref().ok(),
        b_frames,
    );
    let sub = match (&obs.sub, &urls.sub) {
        (Some(probe), Some(url)) => Some(stream_block(
            redactor.url(url),
            transport,
            probe.as_ref().ok(),
            None,
        )),
        _ => None,
    };

    let record = obs.record.done().map(|r| RecordBlock {
        requested_seconds: r.requested_seconds,
        media_seconds: round3(r.media_seconds),
        frames: r.frames,
        keyframes: r.keyframes,
        recordings: r.recordings,
        fragments: r.fragments,
        chunks: r.chunks,
        init_ok: r.init_ok,
        fragments_verified: r.fragments_verified,
        samples: r.samples,
        unaligned_fragments: r.unaligned_fragments,
        decoded_pictures: r.decoded_pictures,
    });

    let analysis = obs.analysis.done().map(|a| AnalysisBlock {
        source: a.source.as_str().to_string(),
        codec: a.codec.as_str().to_string(),
        frames_fed: a.frames_fed,
        frames_decoded: a.frames_decoded,
        decode_errors: a.decode_errors,
        width: a.width,
        height: a.height,
        frames_sampled: a.frames_sampled,
        motion_frames: a.motion_frames,
        max_regions: a.max_regions,
        snapshot: a.snapshot.map(|s| SnapshotBlock {
            width: s.width,
            height: s.height,
            jpeg_bytes: s.jpeg_bytes,
        }),
    });

    let inference = obs.inference.done().map(|i| InferenceBlock {
        detector: i.detector.clone(),
        provider: i.provider.clone(),
        regions: i.regions,
        detections: i.detections,
        labels: i.labels.clone(),
        latency_ms: i.latency_ms,
    });

    let (device, onvif) = match &obs.onvif {
        Stage::Done(o) => {
            let d = &o.device.device;
            let events = match &o.events {
                Stage::Done(e) => (Some(true), Some(e.motion_notifications)),
                Stage::Failed { .. } => (Some(false), None),
                Stage::Skipped(_) => (None, None),
            };
            (
                DeviceBlock {
                    manufacturer: Some(d.manufacturer.clone()),
                    model: Some(d.model.clone()),
                    firmware: Some(d.firmware_version.clone()),
                    hardware_id: Some(d.hardware_id.clone()),
                    serial_hash: Some(serial_hash(&d.manufacturer, &d.model, &d.serial_number)),
                },
                OnvifBlock {
                    reachable: true,
                    device_service: Some(redactor.url(&o.device.device_service)),
                    profiles: o.device.profiles.clone(),
                    audio: Some(o.device.audio),
                    audio_codec: o.device.audio_codec.clone(),
                    events: events.0,
                    motion_notifications: events.1,
                },
            )
        }
        Stage::Skipped(_) | Stage::Failed { .. } => (
            DeviceBlock {
                manufacturer: None,
                model: None,
                firmware: None,
                hardware_id: None,
                serial_hash: None,
            },
            OnvifBlock {
                reachable: false,
                device_service: None,
                profiles: Vec::new(),
                audio: None,
                audio_codec: None,
                events: None,
                motion_notifications: None,
            },
        ),
    };

    let checks = assessment
        .checks
        .iter()
        .map(|c| CheckBlock {
            id: c.id,
            status: c.status,
            codes: c.codes.clone(),
            detail: c.detail.as_deref().map(|d| redactor.text(d)),
        })
        .collect();

    CameraReport {
        schema: SCHEMA.to_string(),
        falcon_version: falcon_version.to_string(),
        recorded_at: format!("{now:.0}"),
        verdict: assessment.verdict,
        device,
        main,
        sub,
        record,
        analysis,
        inference,
        onvif,
        checks,
    }
}

fn stream_block(
    url: String,
    transport: &str,
    obs: Option<&StreamObservation>,
    b_frames: Option<bool>,
) -> StreamBlock {
    StreamBlock {
        url,
        transport: transport.to_string(),
        reachable: obs.is_some(),
        codec: obs.map(|o| o.codec.as_str().to_string()),
        profile: obs.and_then(|o| o.profile.clone()),
        bit_depth: obs.and_then(|o| o.bit_depth),
        width: obs.and_then(|o| o.width),
        height: obs.and_then(|o| o.height),
        framerate: obs.and_then(|o| o.framerate).map(round3),
        bitrate_kbps: obs.and_then(|o| o.bitrate_kbps),
        keyframe_interval_frames: obs.and_then(|o| o.keyframe_interval_frames),
        keyframe_interval_seconds: obs.and_then(|o| o.keyframe_interval_seconds).map(round3),
        parameter_sets: obs.and_then(|o| o.parameter_sets.map(|p| p.as_str().to_string())),
        b_frames: obs.and(b_frames),
    }
}

/// Measured quantities to the millisecond: more digits are noise.
fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}
