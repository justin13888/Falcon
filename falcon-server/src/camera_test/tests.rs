#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use falcon_core::RtspTransport;
use falcon_stream::DeviceInformation;
use falcon_stream::VideoCodec;
use falcon_stream::{OnvifObservation, ParameterSetsLocation, StreamObservation};
use jiff::Timestamp;
use url::Url;

use super::report::{
    CameraReport, OnvifOutcome, build_report, estimate_segments, redact_device_service, serial_hash,
};
use super::{derive_onvif_endpoint, split_inline_credentials, verify};

fn stream_observation() -> StreamObservation {
    StreamObservation {
        codec: VideoCodec::H264,
        profile: Some("High".to_string()),
        bit_depth: Some(8),
        width: Some(2560),
        height: Some(1440),
        framerate: Some(20.0),
        bitrate_kbps: Some(4096),
        keyframe_interval_frames: Some(40),
        keyframe_interval_seconds: Some(2.0),
        parameter_sets: Some(ParameterSetsLocation::InBand),
        keyframe_pts_seconds: vec![0.0, 2.0],
        frames_seen: 41,
        keyframes_seen: 2,
        observed_seconds: 2.0,
    }
}

fn onvif_observation() -> OnvifObservation {
    OnvifObservation {
        device: DeviceInformation {
            manufacturer: "ExampleCorp".to_string(),
            model: "EC-2000".to_string(),
            firmware_version: "V5.7.3 build 240118".to_string(),
            serial_number: "EC2K-00042".to_string(),
            hardware_id: "EC2000-A".to_string(),
        },
        device_service: Url::parse("http://10.0.0.5:8080/onvif/device_service").unwrap(),
        profiles: vec!["S".to_string(), "T".to_string()],
        ptz: false,
        audio: true,
        audio_codec: Some("aac".to_string()),
        warnings: Vec::new(),
    }
}

fn complete_report() -> CameraReport {
    build_report(
        &stream_observation(),
        RtspTransport::Tcp,
        &OnvifOutcome::Probed(Box::new(onvif_observation())),
        true,
        "0.1.0",
        "2026-08-14T12:00:00Z".parse::<Timestamp>().unwrap(),
    )
}

fn incomplete_report() -> CameraReport {
    build_report(
        &stream_observation(),
        RtspTransport::Tcp,
        &OnvifOutcome::Unreachable,
        true,
        "0.1.0",
        "2026-08-14T12:00:00Z".parse::<Timestamp>().unwrap(),
    )
}

// ---------------------------------------------------------------------------
// Serial hashing (camera-compatibility.md D2)
// ---------------------------------------------------------------------------

#[test]
fn serial_hash_known_answer() {
    // Independently computed:
    //   sha256(b"falcon-camera-serial-v1" + b"ExampleCorp\0EC-2000\0EC2K-00042")
    //     [..8] hex = 873d556a879fd0dc
    assert_eq!(
        serial_hash("ExampleCorp", "EC-2000", "EC2K-00042"),
        "873d556a879fd0dc"
    );
}

#[test]
fn serial_hash_is_stable_and_shaped() {
    let hash = serial_hash("A", "B", "C");
    assert_eq!(hash, serial_hash("A", "B", "C"), "must be deterministic");
    assert_eq!(hash.len(), 16);
    assert!(
        hash.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
}

#[test]
fn serial_hash_separates_manufacturer_model_and_serial() {
    let base = serial_hash("ExampleCorp", "EC-2000", "EC2K-00042");
    // Same serial under another vendor or model must not collide.
    assert_eq!(
        serial_hash("OtherCorp", "EC-2000", "EC2K-00042"),
        "6c410f51c3839df9"
    );
    assert_ne!(base, serial_hash("OtherCorp", "EC-2000", "EC2K-00042"));
    assert_ne!(base, serial_hash("ExampleCorp", "EC-3000", "EC2K-00042"));
    assert_ne!(base, serial_hash("ExampleCorp", "EC-2000", "EC2K-00043"));
    // The 0x00 separators prevent boundary-shifting collisions.
    assert_ne!(serial_hash("AB", "C", "D"), serial_hash("A", "BC", "D"));
}

#[test]
fn cleartext_serial_never_appears_in_a_report() {
    let json = serde_json::to_string(&complete_report()).unwrap();
    assert!(
        !json.contains("EC2K-00042"),
        "the raw serial must never be emitted"
    );
    assert!(json.contains("873d556a879fd0dc"), "the hash stands in");
}

// ---------------------------------------------------------------------------
// Redaction
// ---------------------------------------------------------------------------

#[test]
fn device_service_is_redacted_to_scheme_and_path() {
    let url = Url::parse("http://10.0.0.5:8080/onvif/device_service").unwrap();
    assert_eq!(
        redact_device_service(&url),
        "http://<redacted>/onvif/device_service"
    );
    let report = complete_report();
    assert_eq!(
        report.onvif.device_service.as_deref(),
        Some("http://<redacted>/onvif/device_service")
    );
    let json = serde_json::to_string(&report).unwrap();
    assert!(!json.contains("10.0.0.5"), "no host may survive redaction");
}

#[test]
fn no_redact_keeps_the_host_for_local_diagnostics() {
    let report = build_report(
        &stream_observation(),
        RtspTransport::Tcp,
        &OnvifOutcome::Probed(Box::new(onvif_observation())),
        false,
        "0.1.0",
        Timestamp::now(),
    );
    assert_eq!(
        report.onvif.device_service.as_deref(),
        Some("http://10.0.0.5:8080/onvif/device_service")
    );
}

// ---------------------------------------------------------------------------
// Report assembly
// ---------------------------------------------------------------------------

#[test]
fn complete_report_matches_the_pinned_schema_exactly() {
    let value = serde_json::to_value(complete_report()).unwrap();
    // serde_json maps iterate alphabetically; compare sorted key sets.
    let keys =
        |v: &serde_json::Value| -> Vec<String> { v.as_object().unwrap().keys().cloned().collect() };
    let sorted = |mut names: Vec<String>| -> Vec<String> {
        names.sort();
        names
    };
    let expect =
        |names: &[&str]| -> Vec<String> { sorted(names.iter().map(ToString::to_string).collect()) };
    assert_eq!(
        keys(&value),
        expect(&[
            "schema",
            "falcon_version",
            "recorded_at",
            "device",
            "stream",
            "onvif",
            "result",
        ])
    );
    assert_eq!(
        keys(&value["device"]),
        expect(&[
            "manufacturer",
            "model",
            "firmware",
            "hardware_id",
            "serial_hash"
        ])
    );
    assert_eq!(
        keys(&value["stream"]),
        expect(&[
            "codec",
            "profile",
            "bit_depth",
            "width",
            "height",
            "framerate",
            "bitrate_kbps",
            "keyframe_interval_frames",
            "keyframe_interval_seconds",
            "parameter_sets",
            "transport",
        ])
    );
    assert_eq!(
        keys(&value["onvif"]),
        expect(&[
            "reachable",
            "device_service",
            "profiles",
            "ptz",
            "audio",
            "audio_codec"
        ])
    );
    assert_eq!(
        keys(&value["result"]),
        expect(&["status", "segments_written", "duration_seconds", "warnings"])
    );

    assert_eq!(value["schema"], "falcon-camera-report/v1");
    assert_eq!(value["recorded_at"], "2026-08-14T12:00:00Z");
    assert_eq!(value["device"]["manufacturer"], "ExampleCorp");
    assert_eq!(value["stream"]["codec"], "h264");
    assert_eq!(value["stream"]["parameter_sets"], "in_band");
    assert_eq!(value["stream"]["transport"], "tcp");
    assert_eq!(value["onvif"]["reachable"], true);
    assert_eq!(value["onvif"]["profiles"][0], "S");
    assert_eq!(value["result"]["status"], "ok");
    assert_eq!(value["result"]["warnings"], serde_json::json!([]));
}

#[test]
fn rtsp_only_report_is_clearly_incomplete_not_plausible() {
    let report = incomplete_report();
    // Every ONVIF-sourced field is an explicit null.
    assert_eq!(report.device.manufacturer, None);
    assert_eq!(report.device.model, None);
    assert_eq!(report.device.firmware, None);
    assert_eq!(report.device.hardware_id, None);
    assert_eq!(report.device.serial_hash, None);
    assert!(!report.onvif.reachable);
    assert_eq!(report.onvif.device_service, None);
    assert!(report.onvif.profiles.is_empty());
    assert_eq!(report.onvif.ptz, None);
    assert_eq!(report.onvif.audio, None);
    assert_eq!(report.onvif.audio_codec, None);
    // The degradation is flagged, machine-readably.
    assert!(
        report
            .result
            .warnings
            .contains(&"onvif_unreachable".to_string())
    );
    assert_eq!(report.result.status, "degraded");

    // The nulls are serialized, not omitted: the incomplete report keeps
    // the full field skeleton of the schema.
    let value = serde_json::to_value(&report).unwrap();
    assert_eq!(value["device"]["manufacturer"], serde_json::Value::Null);
    assert_eq!(value["device"]["serial_hash"], serde_json::Value::Null);
    assert_eq!(value["onvif"]["ptz"], serde_json::Value::Null);
}

#[test]
fn skipping_onvif_is_flagged_distinctly() {
    let report = build_report(
        &stream_observation(),
        RtspTransport::Udp,
        &OnvifOutcome::Skipped,
        true,
        "0.1.0",
        Timestamp::now(),
    );
    assert!(
        report
            .result
            .warnings
            .contains(&"onvif_skipped".to_string())
    );
    assert_eq!(report.stream.transport, "udp");
}

#[test]
fn long_gop_and_unknown_interval_degrade_with_warnings() {
    let mut obs = stream_observation();
    obs.keyframe_interval_seconds = Some(10.0);
    let report = build_report(
        &obs,
        RtspTransport::Tcp,
        &OnvifOutcome::Probed(Box::new(onvif_observation())),
        true,
        "0.1.0",
        Timestamp::now(),
    );
    assert!(
        report
            .result
            .warnings
            .contains(&"keyframe_interval_exceeds_max_segment_duration".to_string())
    );
    assert_eq!(report.result.status, "degraded");

    let mut obs = stream_observation();
    obs.keyframe_interval_frames = None;
    obs.keyframe_interval_seconds = None;
    let report = build_report(
        &obs,
        RtspTransport::Tcp,
        &OnvifOutcome::Probed(Box::new(onvif_observation())),
        true,
        "0.1.0",
        Timestamp::now(),
    );
    assert!(
        report
            .result
            .warnings
            .contains(&"keyframe_interval_unknown".to_string())
    );
}

#[test]
fn high10_profile_warns_about_cpu_only_decode() {
    let mut obs = stream_observation();
    obs.profile = Some("High10".to_string());
    obs.bit_depth = Some(10);
    let report = build_report(
        &obs,
        RtspTransport::Tcp,
        &OnvifOutcome::Probed(Box::new(onvif_observation())),
        true,
        "0.1.0",
        Timestamp::now(),
    );
    assert!(
        report
            .result
            .warnings
            .contains(&"h264_high10_no_hardware_decode".to_string())
    );
}

#[test]
fn zero_keyframes_is_a_failed_probe() {
    let mut obs = stream_observation();
    obs.keyframes_seen = 0;
    obs.keyframe_pts_seconds.clear();
    obs.keyframe_interval_frames = None;
    obs.keyframe_interval_seconds = None;
    let report = build_report(
        &obs,
        RtspTransport::Tcp,
        &OnvifOutcome::Probed(Box::new(onvif_observation())),
        true,
        "0.1.0",
        Timestamp::now(),
    );
    assert_eq!(report.result.status, "failed");
}

#[test]
fn segment_estimate_follows_the_recorder_cut_rules() {
    // 2 s GOP over 30 s: a cut on every keyframe from 2 s on.
    let kfs: Vec<f64> = (0..15).map(|i| f64::from(i) * 2.0).collect();
    assert_eq!(estimate_segments(&kfs, 30.0), 14);
    // 10 s GOP: hard cut at 8 s, then the keyframe at 10 s cuts again.
    assert_eq!(estimate_segments(&[0.0, 10.0], 12.0), 2);
    // No keyframes at all: only 8 s hard cuts.
    assert_eq!(estimate_segments(&[], 20.0), 2);
    // Window shorter than the target: nothing cut.
    assert_eq!(estimate_segments(&[0.0], 1.5), 0);
}

// ---------------------------------------------------------------------------
// Round-trip and schema strictness
// ---------------------------------------------------------------------------

#[test]
fn reports_round_trip_through_json() {
    for report in [complete_report(), incomplete_report()] {
        let json = serde_json::to_string(&report).unwrap();
        let back: CameraReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back, report);
    }
}

#[test]
fn unknown_fields_are_rejected_on_parse() {
    // Anti-fraud rule 1: a report with fields the CLI does not emit is
    // rejected on that basis alone.
    let mut value = serde_json::to_value(complete_report()).unwrap();
    value["notes"] = serde_json::json!("hand-added");
    assert!(serde_json::from_value::<CameraReport>(value).is_err());

    let mut value = serde_json::to_value(complete_report()).unwrap();
    value["device"]["serial"] = serde_json::json!("EC2K-00042");
    assert!(
        serde_json::from_value::<CameraReport>(value).is_err(),
        "a cleartext-serial field must be structurally impossible"
    );
}

#[test]
fn missing_fields_are_rejected_on_parse() {
    let mut value = serde_json::to_value(complete_report()).unwrap();
    value["result"].as_object_mut().unwrap().remove("warnings");
    assert!(serde_json::from_value::<CameraReport>(value).is_err());
}

// ---------------------------------------------------------------------------
// --verify
// ---------------------------------------------------------------------------

#[test]
fn verify_passes_reports_the_cli_emits() {
    assert_eq!(verify::check(&complete_report()), Vec::<String>::new());
    assert_eq!(verify::check(&incomplete_report()), Vec::<String>::new());
}

#[test]
fn verify_catches_keyframe_arithmetic_inconsistency() {
    let mut report = complete_report();
    report.stream.keyframe_interval_seconds = Some(4.0); // 40 / 20 fps = 2.0
    let violations = verify::check(&report);
    assert!(
        violations
            .iter()
            .any(|v| v.contains("keyframe_interval_seconds")),
        "{violations:?}"
    );
}

#[test]
fn verify_catches_unredacted_device_service() {
    let mut report = complete_report();
    report.onvif.device_service = Some("http://10.0.0.5/onvif/device_service".to_string());
    let violations = verify::check(&report);
    assert!(
        violations.iter().any(|v| v.contains("not redacted")),
        "{violations:?}"
    );
}

#[test]
fn verify_catches_cleartext_in_the_serial_hash_slot() {
    let mut report = complete_report();
    report.device.serial_hash = Some("EC2K-00042".to_string());
    let violations = verify::check(&report);
    assert!(
        violations.iter().any(|v| v.contains("serial_hash")),
        "{violations:?}"
    );
}

#[test]
fn verify_catches_device_fields_without_onvif() {
    let mut report = incomplete_report();
    report.device.manufacturer = Some("ExampleCorp".to_string());
    let violations = verify::check(&report);
    assert!(
        violations.iter().any(|v| v.contains("device.manufacturer")),
        "{violations:?}"
    );

    let mut report = complete_report();
    report.device.firmware = None;
    let violations = verify::check(&report);
    assert!(
        violations.iter().any(|v| v.contains("device.firmware")),
        "{violations:?}"
    );
}

#[test]
fn verify_catches_future_timestamps_and_bad_enums() {
    let mut report = complete_report();
    report.recorded_at = "2999-01-01T00:00:00Z".to_string();
    assert!(verify::check(&report).iter().any(|v| v.contains("future")));

    let mut report = complete_report();
    report.recorded_at = "yesterday".to_string();
    assert!(
        verify::check(&report)
            .iter()
            .any(|v| v.contains("RFC 3339"))
    );

    let mut report = complete_report();
    report.result.status = "excellent".to_string();
    assert!(
        verify::check(&report)
            .iter()
            .any(|v| v.contains("result.status"))
    );

    let mut report = complete_report();
    report.stream.parameter_sets = Some("telepathy".to_string());
    assert!(
        verify::check(&report)
            .iter()
            .any(|v| v.contains("stream.parameter_sets"))
    );
}

#[test]
fn verify_catches_implausible_segment_counts() {
    let mut report = complete_report();
    report.result.segments_written = 500;
    report.result.duration_seconds = 30;
    let violations = verify::check(&report);
    assert!(
        violations.iter().any(|v| v.contains("segments_written")),
        "{violations:?}"
    );
}

// ---------------------------------------------------------------------------
// Target resolution helpers
// ---------------------------------------------------------------------------

#[test]
fn inline_credentials_are_split_and_stripped() {
    let url = Url::parse("rtsp://admin:s3cret@10.0.0.5:554/Streaming/Channels/101").unwrap();
    let (clean, credentials) = split_inline_credentials(&url);
    assert_eq!(clean.as_str(), "rtsp://10.0.0.5:554/Streaming/Channels/101");
    assert_eq!(
        credentials,
        Some(("admin".to_string(), "s3cret".to_string()))
    );

    let bare = Url::parse("rtsp://10.0.0.5/stream").unwrap();
    let (clean, credentials) = split_inline_credentials(&bare);
    assert_eq!(clean, bare);
    assert_eq!(credentials, None);
}

#[test]
fn onvif_endpoint_derives_from_the_rtsp_host() {
    let url = Url::parse("rtsp://10.0.0.5:554/Streaming/Channels/101").unwrap();
    assert_eq!(
        derive_onvif_endpoint(&url).unwrap().as_str(),
        "http://10.0.0.5/onvif/device_service"
    );
    // No host (synthetic URLs may lack one): no derivation.
    let synthetic = Url::parse("synthetic:///pattern").unwrap();
    assert_eq!(derive_onvif_endpoint(&synthetic), None);
}
