//! The `falcon-camera-report/v1` document: schema types, serial hashing,
//! warning generation, and assembly from probe observations.
//!
//! The document format is owned by
//! [camera-compatibility](../../../docs/operations/camera-compatibility.md);
//! every field name here mirrors that page's field contract exactly. The
//! structs derive `Deserialize` with `deny_unknown_fields` so `--verify`
//! can enforce anti-fraud rule 1 mechanically: a report with fields the CLI
//! does not emit fails to parse.

use chrono::{DateTime, SecondsFormat, Utc};
use falcon_core::RtspTransport;
use falcon_stream::probe::{OnvifObservation, StreamObservation};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use url::Url;

/// The pinned schema identifier.
pub(crate) const SCHEMA: &str = "falcon-camera-report/v1";

/// The recorder's segment-cut targets (stream/recording.md): cut on the
/// first keyframe past `TARGET`, cut regardless of keyframes at `MAX`.
/// Used to estimate `result.segments_written` and to generate the
/// `keyframe_interval_exceeds_max_segment_duration` warning.
const TARGET_SEGMENT_SECONDS: f64 = 2.0;
const MAX_SEGMENT_SECONDS: f64 = 8.0;

/// One `falcon-camera-report/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CameraReport {
    pub schema: String,
    pub falcon_version: String,
    pub recorded_at: String,
    pub device: DeviceBlock,
    pub stream: StreamBlock,
    pub onvif: OnvifBlock,
    pub result: ResultBlock,
}

/// `device.*`: ONVIF `GetDeviceInformation`, machine-read. All-null when
/// ONVIF was unreachable or skipped — an RTSP-only report is *clearly*
/// incomplete, never plausibly complete (camera-compatibility.md).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceBlock {
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub firmware: Option<String>,
    pub hardware_id: Option<String>,
    /// The hashed serial (below) — **never** the cleartext serial
    /// (camera-compatibility.md D2).
    pub serial_hash: Option<String>,
}

/// `stream.*`: parsed from the live bitstream and the probe window, not
/// from ONVIF claims.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StreamBlock {
    pub codec: String,
    pub profile: Option<String>,
    pub bit_depth: Option<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub framerate: Option<f64>,
    pub bitrate_kbps: Option<u64>,
    pub keyframe_interval_frames: Option<u32>,
    pub keyframe_interval_seconds: Option<f64>,
    /// `in_band` | `sdp_only` | `session_start`; null when unclassifiable.
    pub parameter_sets: Option<String>,
    /// `tcp` | `udp` — the transport that actually worked.
    pub transport: String,
}

/// `onvif.*`: what the ONVIF services answered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OnvifBlock {
    pub reachable: bool,
    /// The device-service URL, redacted to `scheme://<redacted>{path}` by
    /// default; null when ONVIF was skipped or never reached.
    pub device_service: Option<String>,
    pub profiles: Vec<String>,
    pub ptz: Option<bool>,
    pub audio: Option<bool>,
    pub audio_codec: Option<String>,
}

/// `result.*`: the probe verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResultBlock {
    /// `ok` | `degraded` | `failed`.
    pub status: String,
    /// Segments the recorder would have cut over the observed window
    /// (estimated from the observed keyframes and the recorder's cut rule —
    /// the probe writes nothing to storage, server/runtime.md).
    pub segments_written: u32,
    /// Observed media-time span, whole seconds.
    pub duration_seconds: u64,
    /// Machine-generated warning strings; may be empty.
    pub warnings: Vec<String>,
}

/// How the ONVIF half of the probe ended. The observation is boxed: the
/// probed variant dwarfs the unit ones.
#[derive(Debug)]
pub(crate) enum OnvifOutcome {
    /// `GetDeviceInformation` answered.
    Probed(Box<OnvifObservation>),
    /// The endpoint was probed and failed.
    Unreachable,
    /// `--no-onvif`.
    Skipped,
}

impl OnvifOutcome {
    pub(crate) fn is_probed(&self) -> bool {
        matches!(self, Self::Probed(_))
    }
}

/// Hash a serial for publication. Construction pinned by
/// camera-compatibility.md D2:
///
/// ```text
/// serial_hash = hex( SHA-256(
///     b"falcon-camera-serial-v1" ||
///     manufacturer || 0x00 ||
///     model        || 0x00 ||
///     serial
/// ) )[0..16]
/// ```
///
/// Sixteen hex characters (64 bits) of a domain-separated SHA-256:
/// deterministic (deduplication requires it), non-reversible, and useless
/// outside this scheme. Deliberately unsalted — the documented limit is
/// that a *known* serial can be confirmed, not recovered.
pub(crate) fn serial_hash(manufacturer: &str, model: &str, serial: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"falcon-camera-serial-v1");
    hasher.update(manufacturer.as_bytes());
    hasher.update([0u8]);
    hasher.update(model.as_bytes());
    hasher.update([0u8]);
    hasher.update(serial.as_bytes());
    let mut hash = hex::encode(hasher.finalize());
    hash.truncate(16); // [0..16] of the hex = first 8 digest bytes
    hash
}

/// Redact a device-service URL to `scheme://<redacted>{path}` — nothing
/// that identifies a site (host, port, credentials) survives
/// (camera-compatibility.md: "redacted to its path by the CLI").
pub(crate) fn redact_device_service(url: &Url) -> String {
    format!("{}://<redacted>{}", url.scheme(), url.path())
}

/// Estimate how many segments the recorder would have cut over the
/// observed window, from the keyframe PTS list and the recorder's rules
/// (stream/recording.md): cut on the first keyframe once the running
/// segment reaches `TARGET_SEGMENT_SECONDS`; hard-cut without a keyframe
/// at `MAX_SEGMENT_SECONDS`.
pub(crate) fn estimate_segments(keyframe_pts: &[f64], end_seconds: f64) -> u32 {
    let mut cuts = 0u32;
    let mut segment_start = 0.0f64;
    for &kf in keyframe_pts {
        while kf - segment_start >= MAX_SEGMENT_SECONDS {
            segment_start += MAX_SEGMENT_SECONDS;
            cuts += 1;
        }
        if kf - segment_start >= TARGET_SEGMENT_SECONDS {
            cuts += 1;
            segment_start = kf;
        }
    }
    while end_seconds - segment_start >= MAX_SEGMENT_SECONDS {
        segment_start += MAX_SEGMENT_SECONDS;
        cuts += 1;
    }
    cuts
}

/// Assemble the report from the probe observations.
pub(crate) fn build_report(
    stream: &StreamObservation,
    transport: RtspTransport,
    onvif: &OnvifOutcome,
    redact: bool,
    falcon_version: &str,
    now: DateTime<Utc>,
) -> CameraReport {
    let mut warnings: Vec<String> = Vec::new();

    match stream.keyframe_interval_seconds {
        None => warnings.push("keyframe_interval_unknown".to_string()),
        Some(seconds) if seconds > MAX_SEGMENT_SECONDS => {
            warnings.push("keyframe_interval_exceeds_max_segment_duration".to_string());
        }
        Some(_) => {}
    }
    if stream.framerate.is_none() {
        warnings.push("framerate_unknown".to_string());
    }
    if stream.parameter_sets.is_none() {
        warnings.push("parameter_sets_unclassified".to_string());
    }
    if stream.codec == falcon_stream::VideoCodec::H264
        && stream.profile.as_deref() == Some("High10")
    {
        // High10 decodes on CPU only — no NVDEC generation handles it
        // (cv/pipeline.md, host-setup.md).
        warnings.push("h264_high10_no_hardware_decode".to_string());
    }

    let onvif_block = match onvif {
        OnvifOutcome::Probed(obs) => {
            warnings.extend(obs.warnings.iter().cloned());
            OnvifBlock {
                reachable: true,
                device_service: Some(if redact {
                    redact_device_service(&obs.device_service)
                } else {
                    obs.device_service.to_string()
                }),
                profiles: obs.profiles.clone(),
                ptz: Some(obs.ptz),
                audio: Some(obs.audio),
                audio_codec: obs.audio_codec.clone(),
            }
        }
        OnvifOutcome::Unreachable | OnvifOutcome::Skipped => {
            warnings.push(
                if matches!(onvif, OnvifOutcome::Skipped) {
                    "onvif_skipped"
                } else {
                    "onvif_unreachable"
                }
                .to_string(),
            );
            OnvifBlock {
                reachable: false,
                device_service: None,
                profiles: Vec::new(),
                ptz: None,
                audio: None,
                audio_codec: None,
            }
        }
    };

    let device = match onvif {
        OnvifOutcome::Probed(obs) => DeviceBlock {
            manufacturer: Some(obs.device.manufacturer.clone()),
            model: Some(obs.device.model.clone()),
            firmware: Some(obs.device.firmware_version.clone()),
            hardware_id: Some(obs.device.hardware_id.clone()),
            serial_hash: Some(serial_hash(
                &obs.device.manufacturer,
                &obs.device.model,
                &obs.device.serial_number,
            )),
        },
        // Explicit nulls: an RTSP-only report must look incomplete, not
        // plausible (camera-compatibility.md anti-fraud rule 2).
        OnvifOutcome::Unreachable | OnvifOutcome::Skipped => DeviceBlock {
            manufacturer: None,
            model: None,
            firmware: None,
            hardware_id: None,
            serial_hash: None,
        },
    };

    let status = if stream.keyframes_seen == 0 {
        "failed"
    } else if warnings.is_empty() {
        "ok"
    } else {
        "degraded"
    };

    CameraReport {
        schema: SCHEMA.to_string(),
        falcon_version: falcon_version.to_string(),
        recorded_at: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        device,
        stream: StreamBlock {
            codec: stream.codec.as_str().to_string(),
            profile: stream.profile.clone(),
            bit_depth: stream.bit_depth,
            width: stream.width,
            height: stream.height,
            framerate: stream.framerate,
            bitrate_kbps: stream.bitrate_kbps,
            keyframe_interval_frames: stream.keyframe_interval_frames,
            keyframe_interval_seconds: stream.keyframe_interval_seconds,
            parameter_sets: stream.parameter_sets.map(|p| p.as_str().to_string()),
            transport: match transport {
                RtspTransport::Tcp => "tcp".to_string(),
                RtspTransport::Udp => "udp".to_string(),
            },
        },
        onvif: onvif_block,
        result: ResultBlock {
            status: status.to_string(),
            segments_written: estimate_segments(
                &stream.keyframe_pts_seconds,
                stream.observed_seconds,
            ),
            duration_seconds: stream.observed_seconds.round().max(0.0) as u64,
            warnings,
        },
    }
}
