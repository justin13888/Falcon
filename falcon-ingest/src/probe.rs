//! Camera compatibility probe: the observation half of `falcon camera-test`
//! (server/runtime.md, operations/camera-compatibility.md).
//!
//! Two independent probes, matching the report's two evidence sources:
//!
//! - [`probe_stream`] drives any [`CameraIngest`] long enough to
//!   characterize the live bitstream — codec, profile/bit depth (parsed from
//!   the SPS, not from device claims), resolution, framerate, bitrate,
//!   keyframe interval, and where the parameter sets travel.
//! - [`probe_onvif`] pulls device identity (`GetDeviceInformation`),
//!   profile scopes, PTZ capability, and audio configuration through an
//!   [`OnvifClient`].
//!
//! Neither function knows about the report document: assembly, serial
//! hashing, redaction, and exit codes are the CLI's business
//! (`falcon-server`). Keeping the probes here lets them be tested
//! hermetically against the synthetic ingest and a mock ONVIF server.

use std::time::Duration;

use bytes::Bytes;

use crate::ingest::CameraIngest;
use crate::onvif::{DeviceInformation, OnvifClient, OnvifError};
use falcon_media::StreamError;
use falcon_media::VideoCodec;
use falcon_media::nal::extract_inband_parameter_sets;
use falcon_media::sps;

#[cfg(test)]
mod tests;

/// Where the stream's parameter sets (SPS/PPS, plus VPS for H.265) travel —
/// the report's `stream.parameter_sets` field
/// (operations/camera-compatibility.md). The distinction decides whether a
/// mid-stream join or a reconnect can produce a decodable segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterSetsLocation {
    /// Re-sent in-band on keyframes throughout the stream.
    InBand,
    /// Present in the SDP only; never observed in-band.
    SdpOnly,
    /// Sent in-band once near session start and never again — the worst
    /// case for reconnects.
    SessionStart,
}

impl ParameterSetsLocation {
    /// The report-document spelling (`in_band` | `sdp_only` |
    /// `session_start`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InBand => "in_band",
            Self::SdpOnly => "sdp_only",
            Self::SessionStart => "session_start",
        }
    }
}

/// What one probe window observed about a live stream. Every `Option` is an
/// honest "could not be determined": the report emits explicit nulls rather
/// than guesses (camera-compatibility.md anti-fraud rule 1 cuts both ways —
/// the CLI never emits a field it did not measure).
#[derive(Debug, Clone, PartialEq)]
pub struct StreamObservation {
    /// The negotiated video codec.
    pub codec: VideoCodec,
    /// Codec profile parsed from the SPS (`High`, `Main10`, …). `None` when
    /// no SPS was seen or it did not parse.
    pub profile: Option<String>,
    /// Luma bit depth from the SPS (8, 10).
    pub bit_depth: Option<u8>,
    /// Coded width/height as reported by the RTSP session's parameters.
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Frames per second: measured over the observed span when at least two
    /// frames arrived, otherwise the SDP-declared rate.
    pub framerate: Option<f64>,
    /// Mean bitrate over the observed span, in kbit/s.
    pub bitrate_kbps: Option<u64>,
    /// Frames from one keyframe to the next. Requires two observed
    /// keyframes; a one-keyframe window reports `None` rather than guessing
    /// (server/runtime.md).
    pub keyframe_interval_frames: Option<u32>,
    /// Seconds from one keyframe to the next (PTS delta).
    pub keyframe_interval_seconds: Option<f64>,
    /// Where the parameter sets travel; `None` when unclassifiable (no
    /// parameter sets observed anywhere).
    pub parameter_sets: Option<ParameterSetsLocation>,
    /// PTS (seconds) of every observed keyframe, for segment-cut
    /// estimation.
    pub keyframe_pts_seconds: Vec<f64>,
    /// Total frames observed.
    pub frames_seen: u64,
    /// Total keyframes observed.
    pub keyframes_seen: u32,
    /// Media-time span observed (first frame PTS to last frame PTS).
    pub observed_seconds: f64,
}

/// Drive `ingest` and characterize its stream.
///
/// Reads frames until it has seen **two keyframes** (enough to measure the
/// keyframe interval) or until `deadline` expires, whichever comes first
/// (server/runtime.md). The deadline covers the whole probe including the
/// RTSP DESCRIBE/SETUP/PLAY; expiry before any frame arrives is an error,
/// expiry after is a valid (if thin) observation.
///
/// # Errors
///
/// Any ingest failure before the first frame — connect refused, DESCRIBE
/// rejected, auth failure, deadline expiry — is returned as the
/// [`StreamError`] it was; the caller maps it to the probe-failed exit code.
pub async fn probe_stream(
    ingest: &dyn CameraIngest,
    deadline: Duration,
) -> Result<StreamObservation, StreamError> {
    use futures::StreamExt as _;

    let started = tokio::time::Instant::now();
    let (params, mut frames) = tokio::time::timeout(deadline, ingest.start())
        .await
        .map_err(|_| StreamError::Timeout {
            phase: "describe",
            after: deadline,
        })??;

    let mut codec = params.video_codec;
    let mut total_bytes: u64 = 0;
    let mut frames_seen: u64 = 0;
    let mut first_pts: Option<f64> = None;
    let mut last_pts: f64 = 0.0;
    let mut keyframe_pts: Vec<f64> = Vec::new();
    // Frame index (0-based) of each keyframe, for the interval-in-frames.
    let mut keyframe_indices: Vec<u64> = Vec::new();
    // First in-band SPS seen, preferred over the SDP one for profile
    // parsing: it is what the live bitstream actually carries.
    let mut inband_sps: Option<Bytes> = None;
    // Evidence for parameter-set classification: on which keyframe ordinals
    // (1-based) in-band sets were observed.
    let mut inband_on_keyframes: Vec<u32> = Vec::new();
    let mut first_error: Option<StreamError> = None;

    loop {
        let Some(remaining) = deadline.checked_sub(started.elapsed()) else {
            break;
        };
        let item = match tokio::time::timeout(remaining, frames.next()).await {
            Ok(Some(item)) => item,
            // Clean end of stream or deadline expiry: report what we have.
            Ok(None) | Err(_) => break,
        };
        let frame = match item {
            Ok(frame) => frame,
            Err(err) => {
                first_error = Some(err);
                break;
            }
        };
        if codec.is_none()
            && let falcon_media::FrameKind::Video(c) = frame.kind
        {
            codec = Some(c);
        }
        let pts = frame.pts.as_secs_f64();
        first_pts.get_or_insert(pts);
        last_pts = pts;
        total_bytes += frame.payload.len() as u64;
        frames_seen += 1;

        if frame.is_keyframe {
            keyframe_pts.push(pts);
            keyframe_indices.push(frames_seen - 1);
            if let Some(c) = codec
                && let Some(sets) = extract_inband_parameter_sets(c, &frame.payload)
            {
                inband_on_keyframes.push(keyframe_pts.len() as u32);
                if inband_sps.is_none() {
                    inband_sps = sets.sps.first().cloned();
                }
            }
            if keyframe_pts.len() >= 2 {
                // Two keyframes fully characterize the interval; stop rather
                // than hold the camera for the whole deadline.
                break;
            }
        }
    }

    // An error before any frame is a failed probe; after frames, it is the
    // end of the observation window.
    if frames_seen == 0 {
        return Err(first_error.unwrap_or_else(|| {
            StreamError::Ingest("stream produced no frames inside the probe deadline".to_string())
        }));
    }
    let codec = codec.ok_or_else(|| {
        StreamError::Ingest("could not determine the stream's video codec".to_string())
    })?;

    let span = first_pts.map_or(0.0, |first| (last_pts - first).max(0.0));
    let framerate = if frames_seen >= 2 && span > 0.0 {
        Some((frames_seen - 1) as f64 / span)
    } else {
        params.framerate.map(f64::from)
    };
    let bitrate_kbps =
        (span > 0.0).then(|| ((total_bytes as f64 * 8.0) / span / 1000.0).round() as u64);

    let (keyframe_interval_frames, keyframe_interval_seconds) = match keyframe_indices.as_slice() {
        [first, .., last] => {
            let gaps = (keyframe_indices.len() - 1) as f64;
            let frames = ((last - first) as f64 / gaps).round() as u32;
            let seconds = keyframe_pts
                .last()
                .zip(keyframe_pts.first())
                .map(|(last, first)| (last - first) / gaps);
            (Some(frames), seconds)
        }
        _ => (None, None),
    };

    let sdp_has_sets = !params.sps.is_empty() && !params.pps.is_empty();
    let parameter_sets = classify_parameter_sets(
        &inband_on_keyframes,
        keyframe_pts.len() as u32,
        sdp_has_sets,
    );

    let sps_for_parse = inband_sps.as_deref().or(params.sps.first().map(|b| &b[..]));
    let sps_info = sps_for_parse.and_then(|nal| sps::parse_video_profile(codec, nal));

    Ok(StreamObservation {
        codec,
        profile: sps_info.as_ref().map(|i| i.profile.clone()),
        bit_depth: sps_info.as_ref().map(|i| i.bit_depth),
        width: params.width,
        height: params.height,
        framerate,
        bitrate_kbps,
        keyframe_interval_frames,
        keyframe_interval_seconds,
        parameter_sets,
        keyframe_pts_seconds: keyframe_pts,
        frames_seen,
        keyframes_seen: keyframe_indices.len() as u32,
        observed_seconds: span,
    })
}

/// Classify where the parameter sets travel from the probe's evidence.
///
/// - In-band on a keyframe **after the first** ⇒ the camera re-sends them
///   throughout: `InBand`.
/// - In-band on the first keyframe only ⇒ with a second keyframe observed
///   that lacked them, that is the once-at-start pattern: `SessionStart`.
///   With only one keyframe observed the two cases are indistinguishable —
///   the honest answer is `InBand` cannot be claimed, so `SessionStart` is
///   reported only when disproven and the one-keyframe case falls through
///   to the SDP evidence.
/// - Never in-band, sets in the SDP ⇒ `SdpOnly`.
/// - No sets anywhere ⇒ `None` (unclassifiable).
fn classify_parameter_sets(
    inband_on_keyframes: &[u32],
    keyframes_seen: u32,
    sdp_has_sets: bool,
) -> Option<ParameterSetsLocation> {
    if inband_on_keyframes.iter().any(|&ordinal| ordinal > 1) {
        return Some(ParameterSetsLocation::InBand);
    }
    if inband_on_keyframes.contains(&1) && keyframes_seen >= 2 {
        return Some(ParameterSetsLocation::SessionStart);
    }
    // A single keyframe with in-band sets cannot distinguish in-band from
    // session-start; fall through to the SDP evidence rather than
    // over-claim.
    if sdp_has_sets {
        return Some(ParameterSetsLocation::SdpOnly);
    }
    None
}

// ---------------------------------------------------------------------------
// ONVIF probe
// ---------------------------------------------------------------------------

/// The scope-URI prefix under which ONVIF devices declare profile
/// conformance (`onvif://www.onvif.org/Profile/Streaming`, `…/Profile/T`).
const PROFILE_SCOPE_PREFIX: &str = "onvif://www.onvif.org/Profile/";

/// What the ONVIF half of the probe observed. `GetDeviceInformation` is the
/// load-bearing call — its failure fails the whole probe (the `device.*`
/// block is what makes a report attributable, camera-compatibility.md) —
/// while the auxiliary calls degrade to absent data plus a machine warning.
#[derive(Debug, Clone, PartialEq)]
pub struct OnvifObservation {
    /// `GetDeviceInformation`: manufacturer, model, firmware, serial,
    /// hardware id. The serial is hashed by the report assembler and never
    /// published raw (camera-compatibility.md D2).
    pub device: DeviceInformation,
    /// The device-service URL the probe addressed (unredacted; the CLI
    /// redacts it to its path before publication).
    pub device_service: url::Url,
    /// ONVIF profile letters from the device's `Profile/…` scopes, sorted
    /// and deduplicated (`Streaming` maps to `S`).
    pub profiles: Vec<String>,
    /// Whether the device advertises a PTZ service.
    pub ptz: bool,
    /// Whether any media profile carries an audio encoder.
    pub audio: bool,
    /// The first audio encoding seen, normalized lowercase (`aac`, `g711`,
    /// `g726`); `None` when the device has no audio.
    pub audio_codec: Option<String>,
    /// Machine-readable warnings for auxiliary calls that failed
    /// (`onvif_capabilities_unavailable`, `onvif_scopes_unavailable`,
    /// `onvif_media_profiles_unavailable`).
    pub warnings: Vec<String>,
}

/// Probe a device through its ONVIF services.
///
/// # Errors
///
/// Fails only when `GetDeviceInformation` fails — without it no `device.*`
/// field can be populated and the report is RTSP-only. Auxiliary calls
/// (`GetCapabilities`, `GetScopes`, `GetProfiles`) degrade to warnings.
pub async fn probe_onvif(client: &mut OnvifClient) -> Result<OnvifObservation, OnvifError> {
    let device = client.get_device_information().await?;
    let device_service = client.device_service_url().clone();
    let mut warnings = Vec::new();

    let ptz = match client.resolve_service_endpoints().await {
        Ok(caps) => caps.ptz_xaddr.is_some(),
        Err(_) => {
            warnings.push("onvif_capabilities_unavailable".to_string());
            false
        }
    };

    let profiles = match client.get_scopes().await {
        Ok(scopes) => profile_letters(&scopes),
        Err(_) => {
            warnings.push("onvif_scopes_unavailable".to_string());
            Vec::new()
        }
    };

    let (audio, audio_codec) = match client.get_profiles().await {
        Ok(media_profiles) => {
            let codec = media_profiles
                .iter()
                .find_map(|p| p.audio_encoding.as_deref())
                .map(str::to_lowercase);
            (codec.is_some(), codec)
        }
        Err(_) => {
            warnings.push("onvif_media_profiles_unavailable".to_string());
            (false, None)
        }
    };

    Ok(OnvifObservation {
        device,
        device_service,
        profiles,
        ptz,
        audio,
        audio_codec,
        warnings,
    })
}

/// Map ONVIF `Profile/…` scopes to profile letters. `Streaming` is the
/// scope spelling of Profile S; single-letter scopes pass through
/// uppercased. Anything else (vendor extensions, malformed scopes) is
/// skipped — the field reports what the device *answered for*, nothing
/// inferred.
fn profile_letters(scopes: &[String]) -> Vec<String> {
    let mut letters: Vec<String> = scopes
        .iter()
        .filter_map(|scope| scope.strip_prefix(PROFILE_SCOPE_PREFIX))
        .filter_map(|rest| match rest {
            "Streaming" => Some("S".to_string()),
            single if single.len() == 1 && single.chars().all(|c| c.is_ascii_alphabetic()) => {
                Some(single.to_ascii_uppercase())
            }
            _ => None,
        })
        .collect();
    letters.sort();
    letters.dedup();
    letters
}
