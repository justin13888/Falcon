//! Unit tests for the ingest module (H.264 and H.265 paths).
#![allow(clippy::unwrap_used)]

use std::time::Duration;

use falcon_media::nal::extract_inband_parameter_sets;

use super::failure::{InvalidFrameGate, InvalidFrameVerdict, message_indicates_disconnect};
use super::tracks::{parse_asc_channels, supported_video_codec};
use super::*;
use falcon_core::{CameraConfig, IngestConfig, RtspTransport};
use falcon_media::nal::{access_unit_is_keyframe, avc_to_annex_b, parse_avcc_parameter_sets};
use falcon_media::{FrameKind, VideoCodec};
use futures::StreamExt as _;
use retina::client::Transport;
use url::Url;

#[tokio::test]
async fn synthetic_emits_finite_frames() {
    let ingest = SyntheticCameraIngest::new(CameraId::new())
        .with_frame_interval(Duration::from_millis(1))
        .with_total_frames(10);
    let (params, mut stream) = ingest.start().await.unwrap();
    assert_eq!(params.video_codec, Some(VideoCodec::H264));
    let mut seen = 0;
    while let Some(Ok(f)) = stream.next().await {
        assert!(matches!(f.kind, FrameKind::Video(VideoCodec::H264)));
        seen += 1;
    }
    assert_eq!(seen, 10);
}

/// A sub-millisecond frame interval must not produce a degenerate
/// synthetic framerate: `1000.0 / as_millis()` divided by zero to `inf`.
#[tokio::test]
async fn synthetic_framerate_is_finite_for_sub_ms_interval() {
    let ingest = SyntheticCameraIngest::new(CameraId::new())
        .with_frame_interval(Duration::from_micros(500))
        .with_total_frames(1);
    let (params, _stream) = ingest.start().await.unwrap();
    // Framerate must be advertised for a positive interval.
    let framerate = params.framerate.unwrap();
    assert!(
        framerate.is_finite() && framerate > 0.0,
        "sub-ms interval must yield a finite positive framerate, got {framerate}"
    );
    assert!((framerate - 2000.0).abs() < 1.0, "500µs ≈ 2000 fps");
}

#[tokio::test]
async fn keyframes_at_expected_cadence() {
    let ingest = SyntheticCameraIngest::new(CameraId::new())
        .with_frame_interval(Duration::from_millis(1))
        .with_keyframe_every(5)
        .with_total_frames(20);
    let (_, mut stream) = ingest.start().await.unwrap();
    let mut keyframes = 0u32;
    while let Some(Ok(f)) = stream.next().await {
        if f.is_keyframe {
            keyframes += 1;
        }
    }
    // Frames 0, 5, 10, 15 => 4 keyframes.
    assert_eq!(keyframes, 4);
}

/// Issue #108: PTS is media time, `sequence * interval`, never wall-clock
/// elapsed, so a loaded host that overshoots the pacing sleep cannot shift
/// which frames a PTS window selects.
#[tokio::test]
async fn synthetic_pts_is_media_time_not_wall_clock() {
    let interval = Duration::from_millis(1);
    let ingest = SyntheticCameraIngest::new(CameraId::new())
        .with_frame_interval(interval)
        .with_total_frames(20);
    let (_, mut stream) = ingest.start().await.unwrap();
    let mut seen = 0u32;
    while let Some(Ok(f)) = stream.next().await {
        assert_eq!(f.pts, interval * seen, "frame {seen} pts");
        assert_eq!(f.dts, f.pts, "frame {seen} dts");
        seen += 1;
    }
    assert_eq!(seen, 20);
}

// --- Retina ingest helpers ------------------------------------------------

/// Build a NAL header byte for a given NAL unit type (nal_ref_idc = 3).
fn nal_header(unit_type: u8) -> u8 {
    0x60 | (unit_type & 0x1f)
}

/// Annex-B: `00 00 00 01` start code + payload.
fn annexb(nals: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(nal);
    }
    out
}

fn camera_config(url: &str) -> CameraConfig {
    CameraConfig {
        id: CameraId::new(),
        name: "test".to_string(),
        url: Url::parse(url).expect("valid url"),
        substream_url: None,
        username: None,
        password_env: None,
        password: None,
        onvif_url: None,
        onvif_events: false,
        motion_source: falcon_core::MotionSource::Luma,
        onvif_motion_hold_seconds: 5.0,
        onvif_max_alarm_seconds: 300.0,
        llhls: false,
        part_duration_seconds: 0.5,
        transport: RtspTransport::Tcp,
        segment_duration_seconds: 4.0,
        recording: falcon_core::RecordingSettings::default(),
        motion_sensitivity: 0.02,
        motion_luma_threshold: 12,
        motion_cooldown_seconds: 10.0,
        zones: Vec::new(),
        masks: Vec::new(),
        detection_enabled: false,
        face_enabled: false,
        talkback_enabled: false,
    }
}

#[test]
fn keyframe_detected_from_idr_nal() {
    // Access unit with SPS(7), PPS(8), and an IDR slice(5) => keyframe.
    let au = annexb(&[
        &[nal_header(7), 0x42, 0x00, 0x1f],
        &[nal_header(8), 0xce, 0x3c, 0x80],
        &[nal_header(5), 0x88, 0x84, 0x00],
    ]);
    assert!(access_unit_is_keyframe(VideoCodec::H264, &au));
}

#[test]
fn non_keyframe_has_no_idr_nal() {
    // A non-IDR slice(1) only => not a keyframe.
    let au = annexb(&[&[nal_header(1), 0x9a, 0x00]]);
    assert!(!access_unit_is_keyframe(VideoCodec::H264, &au));
}

#[test]
fn keyframe_detection_handles_three_byte_start_codes() {
    // Mixed 3-byte (`00 00 01`) and 4-byte start codes.
    let mut au = vec![0x00, 0x00, 0x01, nal_header(6), 0xaa]; // SEI, 3-byte
    au.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, nal_header(5), 0xbb]); // IDR, 4-byte
    assert!(access_unit_is_keyframe(VideoCodec::H264, &au));
}

#[test]
fn avc_access_unit_converts_to_annex_b() {
    // Two length-prefixed NALs: a 2-byte and a 3-byte NAL.
    let avc = [
        0x00, 0x00, 0x00, 0x02, 0xaa, 0xbb, // len=2
        0x00, 0x00, 0x00, 0x03, 0x05, 0x06, 0x07, // len=3
    ];
    let out = avc_to_annex_b(&avc).expect("well-formed AVC");
    assert_eq!(
        &out[..],
        &[
            0x00, 0x00, 0x00, 0x01, 0xaa, 0xbb, // NAL 1
            0x00, 0x00, 0x00, 0x01, 0x05, 0x06, 0x07, // NAL 2
        ]
    );
}

#[test]
fn avc_conversion_flags_keyframe_end_to_end() {
    // An IDR NAL (type 5) in AVC form must round-trip to a detected keyframe.
    let idr = [nal_header(5), 0x88, 0x84];
    let mut avc = (idr.len() as u32).to_be_bytes().to_vec();
    avc.extend_from_slice(&idr);
    let annex_b = avc_to_annex_b(&avc).expect("well-formed AVC");
    assert!(access_unit_is_keyframe(VideoCodec::H264, &annex_b));
}

#[test]
fn avc_conversion_rejects_overlong_length() {
    // Declared length (100) exceeds the buffer.
    let avc = [0x00, 0x00, 0x00, 0x64, 0xaa, 0xbb];
    assert!(matches!(
        avc_to_annex_b(&avc),
        Err(StreamError::InvalidFrame(_))
    ));
}

#[test]
fn parses_sps_pps_from_avcc() {
    let sps = [0x67, 0x42, 0x00, 0x1f];
    let pps = [0x68, 0xce, 0x3c, 0x80];
    // AVCDecoderConfigurationRecord.
    let mut avcc = vec![
        0x01, // configurationVersion
        sps[1], sps[2], sps[3], // profile/compat/level (arbitrary here)
        0xff,   // lengthSizeMinusOne
        0xe1,   // reserved(3) + numSPS(1)
    ];
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&sps);
    avcc.push(0x01); // numPPS
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&pps);

    let (out_sps, out_pps) = parse_avcc_parameter_sets(&avcc);
    assert_eq!(out_sps.len(), 1);
    assert_eq!(out_pps.len(), 1);
    assert_eq!(&out_sps[0][..], &annexb(&[&sps])[..]);
    assert_eq!(&out_pps[0][..], &annexb(&[&pps])[..]);
}

#[test]
fn avcc_parsing_tolerates_truncated_record() {
    // Version byte only: no parameter sets, no panic.
    let (sps, pps) = parse_avcc_parameter_sets(&[0x01]);
    assert!(sps.is_empty() && pps.is_empty());
}

#[test]
fn transport_maps_to_retina_variant() {
    let tcp = RetinaCameraIngest::new(CameraId::new(), &camera_config("rtsp://cam/tcp"));
    assert!(matches!(tcp.retina_transport(), Transport::Tcp(_)));

    let mut cfg = camera_config("rtsp://cam/udp");
    cfg.transport = RtspTransport::Udp;
    let udp = RetinaCameraIngest::new(CameraId::new(), &cfg);
    assert!(matches!(udp.retina_transport(), Transport::Udp(_)));
}

#[test]
fn credentials_resolve_from_named_env_var() {
    // The password is read from the env var named by `password_env`; the
    // lookup is injected so the test needs no process-env mutation.
    let creds = build_credentials(Some("admin"), Some("CAM_PW"), |key| {
        (key == "CAM_PW").then(|| "s3cret".to_string())
    })
    .expect("creds resolve")
    .expect("some credentials");
    assert_eq!(creds.username, "admin");
    assert_eq!(creds.password, "s3cret");
}

#[test]
fn missing_password_env_is_ingest_error() {
    let err = build_credentials(Some("admin"), Some("CAM_PW"), |_| None)
        .expect_err("missing env must error");
    assert!(matches!(err, StreamError::Ingest(_)));
    assert!(err.to_string().contains("CAM_PW"), "{err}");
}

#[test]
fn username_without_password_env_is_ingest_error() {
    let err = build_credentials(Some("admin"), None, |_| Some("x".to_string()))
        .expect_err("username without password_env must error");
    assert!(matches!(err, StreamError::Ingest(_)));
}

/// A password unsealed from the database (adr/0046) authenticates as is,
/// with no environment lookup.
#[test]
fn an_unsealed_password_authenticates_without_an_env_var() {
    let mut cfg = camera_config("rtsp://cam/db");
    cfg.username = Some("admin".into());
    cfg.password = Some(falcon_core::CameraPassword::new("from-the-db"));
    let ingest = RetinaCameraIngest::new(CameraId::new(), &cfg);
    let creds = ingest
        .resolve_credentials()
        .expect("ok")
        .expect("credentials");
    assert_eq!(creds.username, "admin");
    assert_eq!(creds.password, "from-the-db");
}

/// The ingest holds a camera password only as the redacting
/// `CameraPassword` (adr/0046): formatting it never prints the secret,
/// whether it was unsealed from the database or typed on `camera doctor`.
#[test]
fn debug_of_the_ingest_never_prints_its_password() {
    let mut cfg = camera_config("rtsp://cam/db");
    cfg.username = Some("admin".into());
    cfg.password = Some(falcon_core::CameraPassword::new("sealed-secret"));
    let unsealed = RetinaCameraIngest::new(CameraId::new(), &cfg);
    assert!(!format!("{unsealed:?}").contains("sealed-secret"));

    let typed = RetinaCameraIngest::new(CameraId::new(), &camera_config("rtsp://cam/cli"))
        .with_inline_credentials("admin", "typed-secret");
    assert!(!format!("{typed:?}").contains("typed-secret"));
    let creds = typed
        .resolve_credentials()
        .expect("ok")
        .expect("credentials");
    assert_eq!(creds.password, "typed-secret");
}

#[test]
fn no_credentials_when_anonymous() {
    // No username -> anonymous, and the lookup is never consulted.
    let creds = build_credentials(None, None, |_| Some("x".to_string())).expect("ok");
    assert!(creds.is_none());
    // End-to-end through the real ingest (reads process env, which is unset).
    let ingest = RetinaCameraIngest::new(CameraId::new(), &camera_config("rtsp://cam/anon"));
    assert!(ingest.resolve_credentials().expect("ok").is_none());
}

/// S47: in-band SPS+PPS extract in `StreamParameters` (Annex-B framed)
/// form; partial sets (missing either kind) return `None`.
#[test]
fn extracts_complete_inband_parameter_sets() {
    let sps_nal = [nal_header(7), 0x42, 0x00, 0x1f];
    let pps_nal = [nal_header(8), 0xce, 0x3c, 0x80];
    let idr_nal = [nal_header(5), 0x88, 0x84];
    let au = annexb(&[&sps_nal, &pps_nal, &idr_nal]);

    let sets = extract_inband_parameter_sets(VideoCodec::H264, &au).expect("complete config");
    assert_eq!(sets.sps.len(), 1);
    assert_eq!(sets.pps.len(), 1);
    assert!(sets.vps.is_empty(), "H.264 never yields a VPS");
    assert_eq!(&sets.sps[0][..], &annexb(&[&sps_nal])[..]);
    assert_eq!(&sets.pps[0][..], &annexb(&[&pps_nal])[..]);

    // IDR-only access unit: no parameter sets to compare.
    let plain = annexb(&[&idr_nal]);
    assert!(extract_inband_parameter_sets(VideoCodec::H264, &plain).is_none());
    // SPS without PPS is incomplete.
    let partial = annexb(&[&sps_nal, &idr_nal]);
    assert!(extract_inband_parameter_sets(VideoCodec::H264, &partial).is_none());
}

/// S47: identical re-sends compare equal (no rollover); a byte-level
/// change differs.
#[test]
fn codec_config_eq_is_byte_exact() {
    let sps_nal = [nal_header(7), 0x42, 0x00, 0x1f];
    let pps_nal = [nal_header(8), 0xce, 0x3c, 0x80];
    let au = annexb(&[&sps_nal, &pps_nal, &[nal_header(5), 0x88]]);
    let sets = extract_inband_parameter_sets(VideoCodec::H264, &au).unwrap();

    let params = StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: sets.sps.clone(),
        pps: sets.pps.clone(),
        ..StreamParameters::default()
    };
    assert!(params.codec_config_eq(&sets), "identical resend");

    let changed_sps_nal = [nal_header(7), 0x64, 0x00, 0x28]; // different profile
    let au2 = annexb(&[&changed_sps_nal, &pps_nal, &[nal_header(5), 0x88]]);
    let sets2 = extract_inband_parameter_sets(VideoCodec::H264, &au2).unwrap();
    assert!(!params.codec_config_eq(&sets2), "changed SPS differs");
}

/// S46: the gate skips below the budget, tears down at it, and any valid
/// frame resets the consecutive run.
#[test]
fn invalid_frame_gate_skips_then_tears_down() {
    let mut gate = InvalidFrameGate::new(3);
    assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Skip);
    assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Skip);
    assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Teardown);
}

#[test]
fn invalid_frame_gate_resets_on_valid_frame() {
    let mut gate = InvalidFrameGate::new(2);
    assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Skip);
    gate.on_valid();
    // The run restarts: another single failure is still a skip.
    assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Skip);
    assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Teardown);
}

#[test]
fn invalid_frame_gate_budget_one_tears_down_immediately() {
    // The config floor (max_consecutive_invalid_frames >= 1) means the
    // strictest setting restores pre-gate behavior: first corrupt frame
    // tears down.
    let mut gate = InvalidFrameGate::new(1);
    assert_eq!(gate.on_invalid(), InvalidFrameVerdict::Teardown);
}

#[test]
fn error_classification_splits_disconnect_from_rtsp() {
    // The substring fallback is the real production function now.
    assert!(message_indicates_disconnect("Timeout"));
    assert!(message_indicates_disconnect("connection reset by peer"));
    assert!(message_indicates_disconnect("unexpected EOF"));
    assert!(!message_indicates_disconnect("401 Unauthorized"));
}

/// S45: an `io::Error` anywhere in a source chain classifies as
/// `Disconnected` regardless of the rendered message — structure beats
/// prose. (Exercised through the same walk `map_stream_error` performs;
/// retina's `Error` cannot be constructed directly.)
#[test]
fn io_source_chain_classifies_as_disconnect() {
    #[derive(Debug)]
    struct Wrapper(std::io::Error);
    impl std::fmt::Display for Wrapper {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            // Deliberately no disconnect keyword in the message.
            write!(f, "RTSP transaction failed")
        }
    }
    impl std::error::Error for Wrapper {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    let err = Wrapper(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
    // Same walk as `map_stream_error`.
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&err);
    let mut found_io = false;
    while let Some(s) = source {
        if s.downcast_ref::<std::io::Error>().is_some() {
            found_io = true;
            break;
        }
        source = s.source();
    }
    assert!(found_io, "io source must be reachable through the chain");
    // And the fallback would have misclassified this message:
    assert!(!message_indicates_disconnect(&err.to_string()));
}

/// S45: a listener that accepts TCP but never answers RTSP must fail the
/// `describe` phase within `ingest.connect_timeout`, not hang.
#[tokio::test]
async fn connect_timeout_bounds_unresponsive_camera() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    // Keep accepting connections and holding them open, never replying.
    std::thread::spawn(move || {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept() {
            held.push(sock);
        }
    });

    let cfg = camera_config(&format!("rtsp://{addr}/stream"));
    let ingest = RetinaCameraIngest::new(cfg.id, &cfg).with_ingest_config(IngestConfig {
        connect_timeout: Duration::from_millis(200),
        ..IngestConfig::default()
    });
    let started = std::time::Instant::now();
    let err = match ingest.start().await {
        Ok(_) => panic!("must time out, not connect"),
        Err(err) => err,
    };
    assert!(
        matches!(
            err,
            StreamError::Timeout {
                phase: "describe",
                ..
            }
        ),
        "got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout must bound the attempt; took {:?}",
        started.elapsed()
    );
}

#[test]
fn constructor_captures_config_without_io() {
    let cfg = camera_config("rtsp://cam:554/stream");
    let ingest = RetinaCameraIngest::new(cfg.id, &cfg);
    assert_eq!(ingest.camera_id(), cfg.id);
    assert_eq!(ingest.url, Url::parse("rtsp://cam:554/stream").unwrap());
}

// --- S60: H.265 ingest ------------------------------------------------------

/// Build the 2-byte H.265 NAL header for a `nal_unit_type`
/// (`forbidden_zero_bit` 0, `nuh_layer_id` 0, `nuh_temporal_id_plus1` 1).
fn h265_header(unit_type: u8) -> [u8; 2] {
    [(unit_type & 0x3f) << 1, 0x01]
}

/// S60: codec-symmetric stream selection — H.264 and H.265 map to their
/// codec, both equally preferred; anything else is not a candidate.
#[test]
fn stream_selection_is_codec_symmetric() {
    assert_eq!(
        supported_video_codec("video", "h264"),
        Some(VideoCodec::H264)
    );
    assert_eq!(
        supported_video_codec("video", "h265"),
        Some(VideoCodec::H265)
    );
    assert_eq!(supported_video_codec("video", "jpeg"), None);
    assert_eq!(supported_video_codec("audio", "mpeg4-generic"), None);
    // The first *supported video* stream in SDP order wins, whichever codec
    // it is (the same find_map the ingest runs over the SDP streams).
    let sdp = [
        ("audio", "mpeg4-generic"),
        ("video", "h265"),
        ("video", "h264"),
    ];
    let picked = sdp
        .iter()
        .enumerate()
        .find_map(|(i, (m, e))| supported_video_codec(m, e).map(|c| (i, c)));
    assert_eq!(picked, Some((1, VideoCodec::H265)));
}

/// S60: an access unit containing an IRAP NAL (types 16..=23) is a keyframe;
/// trailing-picture-only access units are not (ingest.md D3).
#[test]
fn h265_irap_access_unit_is_keyframe() {
    let vps = falcon_media::fixtures::h265::VPS;
    let idr = falcon_media::fixtures::h265::IDR_HEAD; // IDR_N_LP (20), real x265 bytes
    let cra = h265_header(21); // CRA_NUT
    let trail = h265_header(1); // TRAIL_R

    let keyframe = annexb(&[&vps[..], &idr[..]]);
    assert!(access_unit_is_keyframe(VideoCodec::H265, &keyframe));
    let cra_au = annexb(&[&cra[..], &[0xaa][..]]);
    assert!(access_unit_is_keyframe(VideoCodec::H265, &cra_au));
    // A non-IRAP slice, even alongside parameter sets, is not a keyframe.
    let trail_au = annexb(&[&vps[..], &trail[..]]);
    assert!(!access_unit_is_keyframe(VideoCodec::H265, &trail_au));
}

/// S60: IRAP boundaries are exact — 16 and 23 are keyframes, 15 and 24 are
/// not — and a set forbidden_zero_bit never classifies as a keyframe.
#[test]
fn h265_irap_boundaries_are_exact() {
    for (unit_type, expect) in [(15u8, false), (16, true), (23, true), (24, false)] {
        let au = annexb(&[&h265_header(unit_type)[..]]);
        assert_eq!(
            access_unit_is_keyframe(VideoCodec::H265, &au),
            expect,
            "nal_unit_type {unit_type}"
        );
    }
    // IDR_N_LP with the forbidden bit set: corrupt header, not a keyframe.
    let corrupt = annexb(&[&[0x80 | (20 << 1), 0x01][..]]);
    assert!(!access_unit_is_keyframe(VideoCodec::H265, &corrupt));
}

/// S60: keyframe detection dispatches on codec — an H.264 IDR header byte
/// (0x65) reads as H.265 type 50 and must not flag under H.265, and an H.265
/// IDR header must not flag under H.264.
#[test]
fn keyframe_detection_never_crosses_codecs() {
    let h264_idr = annexb(&[&[nal_header(5), 0x88, 0x84][..]]);
    assert!(access_unit_is_keyframe(VideoCodec::H264, &h264_idr));
    assert!(!access_unit_is_keyframe(VideoCodec::H265, &h264_idr));

    let h265_idr = annexb(&[&falcon_media::fixtures::h265::IDR_HEAD[..]]);
    assert!(access_unit_is_keyframe(VideoCodec::H265, &h265_idr));
    assert!(!access_unit_is_keyframe(VideoCodec::H264, &h265_idr));
}

/// S60: retina's H.265 frames are 4-byte length-prefixed like H.264's, so the
/// same conversion covers both — and the converted access unit round-trips to
/// a detected IRAP keyframe.
#[test]
fn hevc_length_prefixed_frame_converts_and_flags_keyframe() {
    let idr = falcon_media::fixtures::h265::IDR_HEAD;
    let mut wire = (idr.len() as u32).to_be_bytes().to_vec();
    wire.extend_from_slice(&idr);
    let annex_b = avc_to_annex_b(&wire).expect("well-formed length-prefixed AU");
    assert_eq!(&annex_b[..4], &[0x00, 0x00, 0x00, 0x01]);
    assert!(access_unit_is_keyframe(VideoCodec::H265, &annex_b));
}

/// S60: in-band extraction collects VPS/SPS/PPS by H.265 NAL type in the
/// `StreamParameters` framed form; anything short of all three is `None`.
#[test]
fn extracts_complete_h265_inband_parameter_sets() {
    let vps = falcon_media::fixtures::h265::VPS;
    let sps = falcon_media::fixtures::h265::SPS;
    let pps = falcon_media::fixtures::h265::PPS;
    let idr = falcon_media::fixtures::h265::IDR_HEAD;
    let au = annexb(&[&vps[..], &sps[..], &pps[..], &idr[..]]);

    let sets = extract_inband_parameter_sets(VideoCodec::H265, &au).expect("complete config");
    assert_eq!(sets.vps.len(), 1);
    assert_eq!(sets.sps.len(), 1);
    assert_eq!(sets.pps.len(), 1);
    assert_eq!(&sets.vps[0][..], &annexb(&[&vps[..]])[..]);
    assert_eq!(&sets.sps[0][..], &annexb(&[&sps[..]])[..]);
    assert_eq!(&sets.pps[0][..], &annexb(&[&pps[..]])[..]);

    // SPS+PPS without the VPS is incomplete for H.265 (ingest.md: all three
    // are required before the muxer can build an init segment).
    let partial = annexb(&[&sps[..], &pps[..], &idr[..]]);
    assert!(extract_inband_parameter_sets(VideoCodec::H265, &partial).is_none());
    // IRAP-only access unit: nothing to compare.
    let plain = annexb(&[&idr[..]]);
    assert!(extract_inband_parameter_sets(VideoCodec::H265, &plain).is_none());
}

/// S60: a VPS-only byte change triggers the rollover comparison — the third
/// parameter set is compared with the same byte-exactness as SPS/PPS.
#[test]
fn h265_codec_config_eq_compares_vps() {
    let vps = falcon_media::fixtures::h265::VPS;
    let sps = falcon_media::fixtures::h265::SPS;
    let pps = falcon_media::fixtures::h265::PPS;
    let idr = falcon_media::fixtures::h265::IDR_HEAD;
    let au = annexb(&[&vps[..], &sps[..], &pps[..], &idr[..]]);
    let sets = extract_inband_parameter_sets(VideoCodec::H265, &au).unwrap();

    let params = StreamParameters {
        video_codec: Some(VideoCodec::H265),
        vps: sets.vps.clone(),
        sps: sets.sps.clone(),
        pps: sets.pps.clone(),
        ..StreamParameters::default()
    };
    assert!(params.codec_config_eq(&sets), "identical resend");

    let mut changed_vps = vps;
    changed_vps[23] ^= 0x10; // flip a payload bit; SPS/PPS unchanged
    let au2 = annexb(&[&changed_vps[..], &sps[..], &pps[..], &idr[..]]);
    let sets2 = extract_inband_parameter_sets(VideoCodec::H265, &au2).unwrap();
    assert!(!params.codec_config_eq(&sets2), "changed VPS differs");
}

// ---------------------------------------------------------------------------
// Audio (S67)
// ---------------------------------------------------------------------------

#[test]
fn asc_channel_parse_reads_common_configs() {
    // AAC-LC (object type 2), 48 kHz (index 3), mono.
    assert_eq!(parse_asc_channels(&[0x11, 0x88]), Some(1));
    // AAC-LC, 16 kHz (index 8), mono (the ffmpeg ADTS fixture's config).
    assert_eq!(parse_asc_channels(&[0x14, 0x08]), Some(1));
    // AAC-LC, 44.1 kHz (index 4), stereo.
    assert_eq!(parse_asc_channels(&[0x12, 0x10]), Some(2));
    // channelConfiguration 7 maps to 8 speakers.
    assert_eq!(parse_asc_channels(&[0x11, 0xb8]), Some(8));
}

#[test]
fn asc_channel_parse_rejects_pce_and_truncation() {
    // channelConfiguration 0 defers to a program_config_element: unknown.
    assert_eq!(parse_asc_channels(&[0x11, 0x80]), None);
    // Truncated configs cannot be read.
    assert_eq!(parse_asc_channels(&[]), None);
    assert_eq!(parse_asc_channels(&[0x11]), None);
    // The 24-bit explicit-frequency escape must be skipped, not misread:
    // object type 2, frequency index 15, 24-bit explicit rate, stereo.
    let mut bits: Vec<bool> = Vec::new();
    let mut push = |v: u32, n: u32| {
        for i in (0..n).rev() {
            bits.push((v >> i) & 1 == 1);
        }
    };
    push(2, 5);
    push(15, 4);
    push(48_000, 24);
    push(2, 4);
    let mut bytes = vec![0u8; bits.len().div_ceil(8)];
    for (i, bit) in bits.iter().enumerate() {
        if *bit {
            bytes[i / 8] |= 1 << (7 - (i % 8));
        }
    }
    assert_eq!(parse_asc_channels(&bytes), Some(2));
}
