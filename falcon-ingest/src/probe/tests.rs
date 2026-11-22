#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::CameraId;
use futures::StreamExt as _;
use jiff::Timestamp;
use url::Url;
use wiremock::matchers::{body_string_contains, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::ingest::{FrameStream, SyntheticCameraIngest};
use falcon_media::sps::parse_video_profile;
use falcon_media::{FrameKind, MediaFrame, StreamParameters};

/// A real H.264 High-profile SPS (64x64, profile_idc 100) — the reference
/// vector from `h264-reader`'s own test suite, with the NAL header byte
/// (0x67) prepended — so profile/bit-depth parsing runs against bytes a
/// real encoder produced.
const H264_HIGH_SPS: &[u8] = &[
    0x67, 0x64, 0x00, 0x0a, 0xac, 0x72, 0x84, 0x44, 0x26, 0x84, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00,
    0x00, 0xca, 0x3c, 0x48, 0x96, 0x11, 0x80,
];
/// A minimal H.264 PPS to complete the in-band set.
const H264_PPS: &[u8] = &[0x68, 0xeb, 0xec, 0xb2, 0x2c];

fn annexb(nals: &[&[u8]]) -> Bytes {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(nal);
    }
    Bytes::from(out)
}

fn frame(pts_ms: u64, is_keyframe: bool, payload: Bytes) -> MediaFrame {
    MediaFrame {
        payload,
        kind: FrameKind::Video(VideoCodec::H264),
        pts: Duration::from_millis(pts_ms),
        dts: Duration::from_millis(pts_ms),
        is_keyframe,
        received_at: Timestamp::now(),
    }
}

/// A plain (non-parameter-set) slice payload: one IDR or non-IDR NAL.
fn slice_payload(is_keyframe: bool) -> Bytes {
    if is_keyframe {
        annexb(&[&[0x65, 0x88, 0x84, 0x00, 0x33, 0xff]])
    } else {
        annexb(&[&[0x41, 0x9a, 0x24, 0x6c, 0x41, 0x4f]])
    }
}

/// Ingest that plays back a scripted frame list. `hold_open` keeps the
/// stream pending after the script so deadline handling is exercised.
struct ScriptedIngest {
    params: StreamParameters,
    frames: parking_lot::Mutex<Option<Vec<Result<MediaFrame, StreamError>>>>,
    hold_open: bool,
}

impl ScriptedIngest {
    fn new(params: StreamParameters, frames: Vec<Result<MediaFrame, StreamError>>) -> Self {
        Self {
            params,
            frames: parking_lot::Mutex::new(Some(frames)),
            hold_open: false,
        }
    }

    fn hold_open(mut self) -> Self {
        self.hold_open = true;
        self
    }
}

#[async_trait]
impl CameraIngest for ScriptedIngest {
    fn camera_id(&self) -> CameraId {
        CameraId::new()
    }

    async fn start(&self) -> Result<(StreamParameters, FrameStream), StreamError> {
        let frames = self.frames.lock().take().expect("start called once");
        let base = futures::stream::iter(frames);
        let stream: FrameStream = if self.hold_open {
            Box::pin(base.chain(futures::stream::pending()))
        } else {
            Box::pin(base)
        };
        Ok((self.params.clone(), stream))
    }
}

fn sdp_params() -> StreamParameters {
    StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![annexb(&[H264_HIGH_SPS])],
        pps: vec![annexb(&[H264_PPS])],
        vps: Vec::new(),
        width: Some(1280),
        height: Some(720),
        framerate: Some(20.0),
        audio: None,
    }
}

// ---------------------------------------------------------------------------
// probe_stream
// ---------------------------------------------------------------------------

#[tokio::test]
async fn synthetic_stream_characterizes_and_stops_at_second_keyframe() {
    let ingest = SyntheticCameraIngest::new(CameraId::new())
        .with_keyframe_every(5)
        .with_frame_interval(Duration::from_millis(5));
    let obs = probe_stream(&ingest, Duration::from_secs(10))
        .await
        .unwrap();

    assert_eq!(obs.codec, VideoCodec::H264);
    assert_eq!(obs.keyframes_seen, 2, "stops at the second keyframe");
    assert_eq!(obs.frames_seen, 6, "kf, 4 deltas, kf");
    assert_eq!(obs.keyframe_interval_frames, Some(5));
    let kf_seconds = obs.keyframe_interval_seconds.unwrap();
    assert!(kf_seconds > 0.0, "keyframe interval must be positive");
    // Synthetic frames carry no in-band parameter sets; the SDP has them.
    assert_eq!(obs.parameter_sets, Some(ParameterSetsLocation::SdpOnly));
    assert_eq!(obs.width, Some(640));
    assert_eq!(obs.height, Some(480));
    assert!(obs.framerate.unwrap() > 0.0);
    assert!(obs.bitrate_kbps.unwrap() > 0);
    assert_eq!(obs.keyframe_pts_seconds.len(), 2);
}

#[tokio::test]
async fn inband_parameter_sets_on_every_keyframe_classify_in_band() {
    let kf = annexb(&[H264_HIGH_SPS, H264_PPS, &[0x65, 0x88, 0x84, 0x00]]);
    let frames = vec![
        Ok(frame(0, true, kf.clone())),
        Ok(frame(50, false, slice_payload(false))),
        Ok(frame(100, true, kf)),
    ];
    let ingest = ScriptedIngest::new(sdp_params(), frames);
    let obs = probe_stream(&ingest, Duration::from_secs(5)).await.unwrap();

    assert_eq!(obs.parameter_sets, Some(ParameterSetsLocation::InBand));
    // Profile parsed from the in-band SPS of a real encoder.
    assert_eq!(obs.profile.as_deref(), Some("High"));
    assert_eq!(obs.bit_depth, Some(8));
    assert_eq!(obs.keyframe_interval_frames, Some(2));
    let seconds = obs.keyframe_interval_seconds.unwrap();
    assert!((seconds - 0.1).abs() < 1e-9);
}

#[tokio::test]
async fn inband_only_at_start_classifies_session_start() {
    let first = annexb(&[H264_HIGH_SPS, H264_PPS, &[0x65, 0x88, 0x84, 0x00]]);
    let frames = vec![
        Ok(frame(0, true, first)),
        Ok(frame(50, false, slice_payload(false))),
        Ok(frame(100, true, slice_payload(true))),
    ];
    let ingest = ScriptedIngest::new(sdp_params(), frames);
    let obs = probe_stream(&ingest, Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        obs.parameter_sets,
        Some(ParameterSetsLocation::SessionStart)
    );
}

#[tokio::test]
async fn single_keyframe_reports_interval_unknown_not_guessed() {
    let frames = vec![
        Ok(frame(0, true, slice_payload(true))),
        Ok(frame(50, false, slice_payload(false))),
        Ok(frame(100, false, slice_payload(false))),
    ];
    let ingest = ScriptedIngest::new(sdp_params(), frames);
    let obs = probe_stream(&ingest, Duration::from_secs(5)).await.unwrap();

    assert_eq!(obs.keyframes_seen, 1);
    assert_eq!(obs.keyframe_interval_frames, None);
    assert_eq!(obs.keyframe_interval_seconds, None);
    // Still a valid observation: framerate + bitrate from the 3 frames.
    assert_eq!(obs.frames_seen, 3);
    assert!(obs.framerate.unwrap() > 0.0);
}

#[tokio::test]
async fn deadline_expiry_mid_stream_returns_partial_observation() {
    let frames = vec![Ok(frame(0, true, slice_payload(true)))];
    let ingest = ScriptedIngest::new(sdp_params(), frames).hold_open();
    let obs = probe_stream(&ingest, Duration::from_millis(200))
        .await
        .unwrap();
    assert_eq!(obs.frames_seen, 1);
    assert_eq!(obs.keyframes_seen, 1);
}

#[tokio::test]
async fn no_frames_inside_deadline_is_an_error() {
    let ingest = ScriptedIngest::new(sdp_params(), Vec::new()).hold_open();
    let err = probe_stream(&ingest, Duration::from_millis(100))
        .await
        .unwrap_err();
    assert!(matches!(err, StreamError::Ingest(_)), "got {err:?}");
}

#[tokio::test]
async fn stream_error_before_first_frame_propagates() {
    let frames = vec![Err(StreamError::Rtsp("describe rejected".into()))];
    let ingest = ScriptedIngest::new(sdp_params(), frames);
    let err = probe_stream(&ingest, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(matches!(err, StreamError::Rtsp(_)), "got {err:?}");
}

#[tokio::test]
async fn stream_error_after_frames_ends_the_observation() {
    let frames = vec![
        Ok(frame(0, true, slice_payload(true))),
        Ok(frame(50, false, slice_payload(false))),
        Err(StreamError::Disconnected("camera closed".into())),
    ];
    let ingest = ScriptedIngest::new(sdp_params(), frames);
    let obs = probe_stream(&ingest, Duration::from_secs(1)).await.unwrap();
    assert_eq!(obs.frames_seen, 2);
}

#[test]
fn classification_covers_the_evidence_matrix() {
    use ParameterSetsLocation::*;
    // In-band beyond the first keyframe: in_band.
    assert_eq!(classify_parameter_sets(&[1, 2], 2, true), Some(InBand));
    assert_eq!(classify_parameter_sets(&[2], 2, false), Some(InBand));
    // First keyframe only, second observed without: session_start.
    assert_eq!(classify_parameter_sets(&[1], 2, true), Some(SessionStart));
    // One keyframe with in-band sets: cannot over-claim; SDP evidence rules.
    assert_eq!(classify_parameter_sets(&[1], 1, true), Some(SdpOnly));
    assert_eq!(classify_parameter_sets(&[1], 1, false), None);
    // Never in-band.
    assert_eq!(classify_parameter_sets(&[], 2, true), Some(SdpOnly));
    assert_eq!(classify_parameter_sets(&[], 2, false), None);
}

// ---------------------------------------------------------------------------
// SPS parsing
// ---------------------------------------------------------------------------

#[test]
fn h264_high_sps_parses_profile_and_bit_depth() {
    let framed = annexb(&[H264_HIGH_SPS]);
    let info = parse_video_profile(VideoCodec::H264, &framed).unwrap();
    assert_eq!(info.profile, "High");
    assert_eq!(info.bit_depth, 8);
    // Bare NAL (no start code) parses identically.
    let bare = parse_video_profile(VideoCodec::H264, H264_HIGH_SPS).unwrap();
    assert_eq!(bare, info);
}

#[test]
fn h264_garbage_sps_yields_none() {
    assert_eq!(
        parse_video_profile(VideoCodec::H264, &[0x67, 0x42]),
        None,
        "truncated SPS must not fabricate a profile"
    );
    assert_eq!(parse_video_profile(VideoCodec::H264, &[]), None);
}

#[test]
fn h265_x265_sps_parses_main_profile() {
    let sps: &[u8] = &falcon_media::fixtures::h265::SPS;
    let info = parse_video_profile(VideoCodec::H265, sps).unwrap();
    assert_eq!(info.profile, "Main");
    assert_eq!(info.bit_depth, 8);
}

#[test]
fn h265_truncated_sps_yields_none() {
    let sps: &[u8] = &falcon_media::fixtures::h265::SPS;
    assert_eq!(parse_video_profile(VideoCodec::H265, &sps[..6]), None);
    assert_eq!(parse_video_profile(VideoCodec::H265, &[]), None);
}

// ---------------------------------------------------------------------------
// ONVIF probe
// ---------------------------------------------------------------------------

const DEVICE_INFO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<SOAP-ENV:Envelope xmlns:SOAP-ENV="http://www.w3.org/2003/05/soap-envelope"
                   xmlns:tds="http://www.onvif.org/ver10/device/wsdl">
  <SOAP-ENV:Body>
    <tds:GetDeviceInformationResponse>
      <tds:Manufacturer>ExampleCorp</tds:Manufacturer>
      <tds:Model>EC-2000</tds:Model>
      <tds:FirmwareVersion>V5.7.3 build 240118</tds:FirmwareVersion>
      <tds:SerialNumber>EC2K-00042</tds:SerialNumber>
      <tds:HardwareId>EC2000-A</tds:HardwareId>
    </tds:GetDeviceInformationResponse>
  </SOAP-ENV:Body>
</SOAP-ENV:Envelope>"#;

const SCOPES: &str = r#"<Envelope><Body><GetScopesResponse>
  <Scopes><ScopeItem>onvif://www.onvif.org/Profile/Streaming</ScopeItem></Scopes>
  <Scopes><ScopeItem>onvif://www.onvif.org/Profile/T</ScopeItem></Scopes>
  <Scopes><ScopeItem>onvif://www.onvif.org/name/EC-2000</ScopeItem></Scopes>
</GetScopesResponse></Body></Envelope>"#;

const PROFILES_WITH_AUDIO: &str = r#"<Envelope><Body><GetProfilesResponse>
  <Profiles token="p1"><Name>main</Name>
    <AudioEncoderConfiguration token="a1"><Encoding>AAC</Encoding></AudioEncoderConfiguration>
  </Profiles>
</GetProfilesResponse></Body></Envelope>"#;

/// Capabilities advertising Media (and optionally PTZ) XAddrs on the mock
/// server itself, so retargeted calls still hit the fixture.
fn capabilities_body(server_uri: &str, with_ptz: bool) -> String {
    let ptz = if with_ptz {
        format!("<PTZ><XAddr>{server_uri}/onvif/ptz</XAddr></PTZ>")
    } else {
        String::new()
    };
    format!(
        "<Envelope><Body><GetCapabilitiesResponse><Capabilities>\
         <Media><XAddr>{server_uri}/onvif/media</XAddr></Media>{ptz}\
         </Capabilities></GetCapabilitiesResponse></Body></Envelope>"
    )
}

async fn mount(server: &MockServer, body_marker: &str, response: &str) {
    Mock::given(method("POST"))
        .and(body_string_contains(body_marker))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response, "application/soap+xml"))
        .mount(server)
        .await;
}

fn client_for(server: &MockServer) -> OnvifClient {
    let url = Url::parse(&format!("{}/onvif/device_service", server.uri())).unwrap();
    OnvifClient::new(url)
}

#[tokio::test]
async fn onvif_probe_full_happy_path() {
    let server = MockServer::start().await;
    mount(&server, "GetDeviceInformation", DEVICE_INFO).await;
    mount(
        &server,
        "GetCapabilities",
        &capabilities_body(&server.uri(), true),
    )
    .await;
    mount(&server, "GetScopes", SCOPES).await;
    mount(&server, "GetProfiles", PROFILES_WITH_AUDIO).await;

    let mut client = client_for(&server);
    let obs = probe_onvif(&mut client).await.unwrap();

    assert_eq!(obs.device.manufacturer, "ExampleCorp");
    assert_eq!(obs.device.serial_number, "EC2K-00042");
    assert_eq!(obs.profiles, vec!["S".to_string(), "T".to_string()]);
    assert!(obs.ptz);
    assert!(obs.audio);
    assert_eq!(obs.audio_codec.as_deref(), Some("aac"));
    assert!(obs.warnings.is_empty());
    assert!(
        obs.device_service
            .as_str()
            .ends_with("/onvif/device_service"),
        "unredacted URL is the CLI's redaction input"
    );
}

#[tokio::test]
async fn onvif_device_information_failure_fails_the_probe() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let mut client = client_for(&server);
    assert!(probe_onvif(&mut client).await.is_err());
}

#[tokio::test]
async fn onvif_auxiliary_failures_degrade_to_warnings() {
    let server = MockServer::start().await;
    // Only GetDeviceInformation is mounted; every other call 404s.
    mount(&server, "GetDeviceInformation", DEVICE_INFO).await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let mut client = client_for(&server);
    let obs = probe_onvif(&mut client).await.unwrap();

    assert_eq!(obs.device.model, "EC-2000");
    assert!(!obs.ptz);
    assert!(!obs.audio);
    assert_eq!(obs.audio_codec, None);
    assert!(obs.profiles.is_empty());
    assert_eq!(
        obs.warnings,
        vec![
            "onvif_capabilities_unavailable".to_string(),
            "onvif_scopes_unavailable".to_string(),
            "onvif_media_profiles_unavailable".to_string(),
        ]
    );
}

#[test]
fn profile_letters_map_scopes_to_letters() {
    let scopes = vec![
        "onvif://www.onvif.org/Profile/Streaming".to_string(),
        "onvif://www.onvif.org/Profile/T".to_string(),
        "onvif://www.onvif.org/Profile/G".to_string(),
        "onvif://www.onvif.org/Profile/T".to_string(), // duplicate
        "onvif://www.onvif.org/name/EC-2000".to_string(), // not a profile
        "onvif://www.onvif.org/Profile/SomethingElse".to_string(), // unknown
    ];
    assert_eq!(
        profile_letters(&scopes),
        vec!["G".to_string(), "S".to_string(), "T".to_string()]
    );
    assert!(profile_letters(&[]).is_empty());
}
