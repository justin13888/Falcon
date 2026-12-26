#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
// Slice-header bytes are grouped by field (first_mb, slice_type, padding);
// the case tables pair a mutation with what it must trip.
#![allow(clippy::unusual_byte_groupings, clippy::type_complexity)]

use std::time::Duration;

use bytes::Bytes;
use falcon_core::RtspTransport;
use falcon_ingest::{
    DeviceInformation, OnvifObservation, ParameterSetsLocation, StreamObservation,
};
use falcon_media::{
    FrameKind, MediaFrame, Mp4SegmentMuxer, SegmentMuxer as _, StreamParameters, VideoCodec,
};
use jiff::Timestamp;
use proptest::prelude::*;
use url::Url;

use super::bitstream::{BFrameDetector, h264_first_slice_type};
use super::demux::video_samples;
use super::observe::*;
use super::redact::{REDACTED, Redactor, serial_hash};
use super::report::{CameraReport, StreamUrls, build_report};
use super::verdict::{CheckId, Status, Verdict, assess};
use super::verify;
use super::{OnvifTarget, Target, Timing, check, plan};

// ---------------------------------------------------------------------------
// Recorded probe results
// ---------------------------------------------------------------------------

fn stream(codec: VideoCodec) -> StreamObservation {
    StreamObservation {
        codec,
        profile: Some("High".to_string()),
        bit_depth: Some(8),
        width: Some(1920),
        height: Some(1080),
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

fn recorded() -> RecordObservation {
    RecordObservation {
        requested_seconds: 30,
        frames: 600,
        keyframes: 15,
        b_frames: BFrameEvidence::default(),
        recordings: 1,
        fragments: 15,
        chunks: 1,
        init_ok: true,
        fragments_verified: 15,
        samples: 600,
        unaligned_fragments: 0,
        media_seconds: 30.0,
        decoded_pictures: Some(40),
        errors: Vec::new(),
    }
}

fn analysed() -> AnalysisObservation {
    AnalysisObservation {
        source: AnalysisSource::Substream,
        codec: VideoCodec::H264,
        frames_fed: 75,
        frames_decoded: 75,
        decode_errors: 0,
        width: Some(640),
        height: Some(360),
        frames_sampled: 25,
        motion_frames: 3,
        max_regions: 1,
        snapshot: Some(SnapshotObservation {
            width: 640,
            height: 360,
            jpeg_bytes: 20_000,
        }),
    }
}

fn onvif_device() -> OnvifObservation {
    OnvifObservation {
        device: DeviceInformation {
            manufacturer: "ExampleCorp".to_string(),
            model: "EC-2000".to_string(),
            firmware_version: "V5.7.3".to_string(),
            serial_number: "EC2K-00042".to_string(),
            hardware_id: "EC2000-A".to_string(),
        },
        device_service: Url::parse("http://10.0.0.5:8080/onvif/device_service").unwrap(),
        profiles: vec!["S".to_string(), "T".to_string()],
        audio: false,
        audio_codec: None,
        warnings: Vec::new(),
    }
}

/// A camera Falcon supports fully: H.264 main and substream, short GOP,
/// ONVIF with events, and a model.
fn healthy() -> Observations {
    Observations {
        main: Ok(stream(VideoCodec::H264)),
        sub: Some(Ok(stream(VideoCodec::H264))),
        record: Stage::Done(recorded()),
        analysis: Stage::Done(analysed()),
        inference: Stage::Done(InferenceObservation {
            detector: "yolo".to_string(),
            provider: Some("cpu".to_string()),
            regions: 1,
            detections: 1,
            labels: vec!["person".to_string()],
            latency_ms: 40,
        }),
        onvif: Stage::Done(OnvifObservations {
            device: onvif_device(),
            events: Stage::Done(EventsObservation {
                motion_notifications: 0,
            }),
        }),
        addressed: Vec::new(),
    }
}

fn status(obs: &Observations, id: CheckId) -> (Status, Vec<String>) {
    let check = assess(obs).checks.into_iter().find(|c| c.id == id).unwrap();
    (check.status, check.codes)
}

fn urls() -> StreamUrls {
    StreamUrls {
        main: Url::parse("rtsp://admin:s3cret@10.0.0.5:554/Streaming/Channels/101").unwrap(),
        sub: Some(Url::parse("rtsp://admin:s3cret@10.0.0.5:554/Streaming/Channels/102").unwrap()),
        transport: RtspTransport::Tcp,
    }
}

fn redactor() -> Redactor {
    let mut r = Redactor::new();
    let u = urls();
    r.learn_url(&u.main);
    r.learn_url(u.sub.as_ref().unwrap());
    r.learn_url(&onvif_device().device_service);
    r
}

fn report_of(obs: &Observations) -> CameraReport {
    build_report(
        obs,
        &assess(obs),
        &urls(),
        &redactor(),
        "0.1.0",
        "2026-12-01T12:00:00Z".parse::<Timestamp>().unwrap(),
    )
}

// ---------------------------------------------------------------------------
// Verdict
// ---------------------------------------------------------------------------

#[test]
fn a_fully_supported_camera_passes_every_check() {
    let assessment = assess(&healthy());
    assert_eq!(assessment.verdict, Verdict::Pass);
    let ids: Vec<CheckId> = assessment.checks.iter().map(|c| c.id).collect();
    assert_eq!(ids, CheckId::ALL.to_vec(), "every check, once, in order");
    assert!(assessment.checks.iter().all(|c| c.status == Status::Pass));
}

#[test]
fn an_unreachable_main_stream_fails_and_skips_what_depends_on_it() {
    let mut obs = healthy();
    obs.main = Err("connection refused".to_string());
    obs.record = Stage::Skipped("main_unavailable");
    assert_eq!(assess(&obs).verdict, Verdict::Fail);
    assert_eq!(status(&obs, CheckId::RtspMain).0, Status::Fail);
    assert_eq!(status(&obs, CheckId::Codec).0, Status::Skip);
    assert_eq!(status(&obs, CheckId::BFrames).0, Status::Skip);
    assert_eq!(status(&obs, CheckId::Record).0, Status::Skip);
}

#[test]
fn a_stream_without_keyframes_fails() {
    let mut obs = healthy();
    let mut main = stream(VideoCodec::H264);
    main.keyframes_seen = 0;
    main.keyframe_interval_seconds = None;
    obs.main = Ok(main);
    assert_eq!(
        status(&obs, CheckId::Gop),
        (Status::Fail, vec!["no_keyframes".into()])
    );
    assert_eq!(assess(&obs).verdict, Verdict::Fail);
}

#[test]
fn a_gop_longer_than_the_max_segment_warns() {
    let mut obs = healthy();
    let mut main = stream(VideoCodec::H264);
    main.keyframe_interval_seconds = Some(10.0);
    obs.main = Ok(main);
    assert_eq!(
        status(&obs, CheckId::Gop),
        (
            Status::Warn,
            vec!["keyframe_interval_exceeds_max_segment_duration".into()]
        )
    );
    assert_eq!(assess(&obs).verdict, Verdict::Warn);
}

#[test]
fn b_frames_warn() {
    let mut obs = healthy();
    let mut record = recorded();
    record.b_frames.b_slices = 3;
    obs.record = Stage::Done(record);
    assert_eq!(
        status(&obs, CheckId::BFrames),
        (Status::Warn, vec!["b_frames_present".into()])
    );
}

#[test]
fn hevc_main_with_an_h264_substream_is_fully_supported() {
    // adr/0013: HEVC main is recorded as passthrough, analysis uses the
    // H.264 substream.
    let mut obs = healthy();
    obs.main = Ok(stream(VideoCodec::H265));
    let mut record = recorded();
    record.decoded_pictures = None;
    obs.record = Stage::Done(record);
    assert_eq!(assess(&obs).verdict, Verdict::Pass);
}

#[test]
fn a_non_h264_analysis_source_warns_that_analysis_is_impossible() {
    let mut obs = healthy();
    obs.sub = Some(Ok(stream(VideoCodec::H265)));
    obs.analysis = Stage::Skipped("analysis_source_not_h264");
    assert_eq!(
        status(&obs, CheckId::AnalysisSource),
        (Status::Warn, vec!["substream_not_h264".into()])
    );
    assert_eq!(status(&obs, CheckId::Decode).0, Status::Skip);

    let mut obs = healthy();
    obs.main = Ok(stream(VideoCodec::H265));
    obs.sub = None;
    assert_eq!(
        status(&obs, CheckId::AnalysisSource),
        (Status::Warn, vec!["analysis_impossible_main_h265".into()])
    );
}

#[test]
fn a_missing_substream_warns_and_analyses_main_keyframes() {
    let mut obs = healthy();
    obs.sub = None;
    assert_eq!(
        status(&obs, CheckId::RtspSub),
        (Status::Warn, vec!["substream_missing".into()])
    );
    assert_eq!(
        status(&obs, CheckId::AnalysisSource),
        (Status::Warn, vec!["analysis_on_main_keyframes".into()])
    );
    assert_eq!(assess(&obs).verdict, Verdict::Warn);
}

#[test]
fn record_failures_fail_and_name_their_cause() {
    let cases: [(fn(&mut RecordObservation), &str); 4] = [
        (|r| r.fragments = 0, "no_fragments_recorded"),
        (|r| r.init_ok = false, "init_segment_unreadable"),
        (
            |r| r.errors.push("fragment 3: box past its parent".into()),
            "fragments_unreadable",
        ),
        (
            |r| r.decoded_pictures = Some(0),
            "recorded_footage_undecodable",
        ),
    ];
    for (mutate, code) in cases {
        let mut obs = healthy();
        let mut record = recorded();
        mutate(&mut record);
        obs.record = Stage::Done(record);
        let (status, codes) = status(&obs, CheckId::Record);
        assert_eq!(status, Status::Fail, "{code}");
        assert!(codes.contains(&code.to_string()), "{code}: {codes:?}");
    }
    let mut obs = healthy();
    obs.record = Stage::failed("record_failed", "disk full");
    assert_eq!(status(&obs, CheckId::Record).0, Status::Fail);
}

#[test]
fn unaligned_fragments_warn() {
    let mut obs = healthy();
    let mut record = recorded();
    record.unaligned_fragments = 2;
    obs.record = Stage::Done(record);
    assert_eq!(
        status(&obs, CheckId::Record),
        (Status::Warn, vec!["fragments_not_keyframe_aligned".into()])
    );
}

#[test]
fn inference_is_skipped_without_a_model_and_warns_without_a_runtime() {
    let mut obs = healthy();
    obs.inference = Stage::Skipped("no_model");
    assert_eq!(status(&obs, CheckId::Inference).0, Status::Skip);
    assert_eq!(assess(&obs).verdict, Verdict::Pass, "skips never decide");
    obs.inference = Stage::failed(
        "inference_runtime_unavailable",
        "libonnxruntime.so not found",
    );
    assert_eq!(status(&obs, CheckId::Inference).0, Status::Warn);
}

#[test]
fn onvif_outcomes() {
    let mut obs = healthy();
    obs.onvif = Stage::Skipped("onvif_skipped");
    assert_eq!(status(&obs, CheckId::OnvifDevice).0, Status::Skip);
    assert_eq!(status(&obs, CheckId::OnvifEvents).0, Status::Skip);

    obs.onvif = Stage::failed("onvif_unreachable", "timed out");
    assert_eq!(status(&obs, CheckId::OnvifDevice).0, Status::Warn);
    assert_eq!(status(&obs, CheckId::OnvifEvents).0, Status::Skip);

    obs.onvif = Stage::Done(OnvifObservations {
        device: onvif_device(),
        events: Stage::failed("onvif_events_unsupported", ""),
    });
    assert_eq!(
        status(&obs, CheckId::OnvifEvents),
        (Status::Warn, vec!["onvif_events_unsupported".into()])
    );
}

#[test]
fn decode_motion_and_snapshot_degrade_to_warnings() {
    let mut obs = healthy();
    let mut analysis = analysed();
    analysis.frames_decoded = 0;
    analysis.frames_sampled = 0;
    analysis.snapshot = None;
    obs.analysis = Stage::Done(analysis);
    assert_eq!(status(&obs, CheckId::Decode).0, Status::Warn);
    assert_eq!(status(&obs, CheckId::Motion).0, Status::Warn);
    assert_eq!(status(&obs, CheckId::Snapshot).0, Status::Warn);
    assert_eq!(assess(&obs).verdict, Verdict::Warn);
}

fn any_status() -> impl Strategy<Value = Status> {
    prop_oneof![
        Just(Status::Skip),
        Just(Status::Pass),
        Just(Status::Warn),
        Just(Status::Fail)
    ]
}

proptest! {
    #[test]
    fn the_verdict_is_the_worst_status_that_ran(statuses in prop::collection::vec(any_status(), 0..20)) {
        let verdict = Verdict::of(statuses.iter().copied());
        let worst = statuses.iter().copied().filter(|s| *s != Status::Skip).max();
        let expected = match worst {
            None | Some(Status::Pass | Status::Skip) => Verdict::Pass,
            Some(Status::Warn) => Verdict::Warn,
            Some(Status::Fail) => Verdict::Fail,
        };
        prop_assert_eq!(verdict, expected);
    }
}

// ---------------------------------------------------------------------------
// Report and redaction
// ---------------------------------------------------------------------------

#[test]
fn serial_hash_is_unchanged_from_v1() {
    assert_eq!(
        serial_hash("ExampleCorp", "EC-2000", "EC2K-00042"),
        "873d556a879fd0dc"
    );
    assert_ne!(serial_hash("AB", "C", "D"), serial_hash("A", "BC", "D"));
}

#[test]
fn the_report_holds_no_credential_host_or_serial() {
    let mut obs = healthy();
    obs.sub = Some(Err(
        "RTSP DESCRIBE to rtsp://10.0.0.5:554/x failed: 401 for user admin (s3cret)".to_string(),
    ));
    let report = report_of(&obs);
    let json = serde_json::to_string(&report).unwrap();
    for secret in ["10.0.0.5", "admin", "s3cret", "EC2K-00042", ":554", ":8080"] {
        assert!(!json.contains(secret), "{secret} leaked: {json}");
    }
    assert_eq!(
        report.main.url,
        format!("rtsp://{REDACTED}/Streaming/Channels/101")
    );
    assert_eq!(
        report.onvif.device_service.as_deref(),
        Some(format!("http://{REDACTED}/onvif/device_service").as_str())
    );
    assert_eq!(
        report.device.serial_hash.as_deref(),
        Some("873d556a879fd0dc")
    );
}

/// A URL holds its user info percent-encoded; a camera expects it decoded,
/// so a password holding `@` or `:` authenticates (RFC 3986 §3.2.1).
#[test]
fn inline_credentials_leave_the_url_decoded() {
    let url = Url::parse("rtsp://ad%20min:p%40ss%3Aw0rd@cam.example:554/stream").unwrap();
    let (clean, inline) = super::source::split_inline_credentials(&url);
    assert_eq!(clean.as_str(), "rtsp://cam.example:554/stream");
    assert_eq!(
        inline,
        Some(("ad min".to_string(), "p@ss:w0rd".to_string()))
    );
    let bare = Url::parse("rtsp://cam.example/stream").unwrap();
    assert_eq!(
        super::source::split_inline_credentials(&bare),
        (bare.clone(), None)
    );
}

/// An escape is `%` and two hex digits (RFC 3986 §2.1): a signed pair
/// such as `+5` is not one, so it passes through rather than decoding.
#[test]
fn a_signed_pair_after_percent_is_not_an_escape() {
    assert_eq!(super::redact::percent_decode("a%+5b").unwrap(), "a%+5b");
    assert_eq!(super::redact::percent_decode("a%-5b").unwrap(), "a%-5b");
    let url = Url::parse("rtsp://admin:pa%+5ss@cam.example/stream").unwrap();
    assert_eq!(
        super::source::split_inline_credentials(&url).1,
        Some(("admin".to_string(), "pa%+5ss".to_string()))
    );
}

/// What cannot be decoded is forwarded as written: escapes that decode to
/// bytes that are not UTF-8 leave the whole component raw, and a `%` that
/// starts no escape stays a literal `%` beside the escapes that decode.
#[test]
fn undecodable_inline_credentials_pass_through_as_written() {
    let not_utf8 = Url::parse("rtsp://ad%FFmin:pa%C3ss@cam.example/stream").unwrap();
    assert_eq!(
        super::source::split_inline_credentials(&not_utf8).1,
        Some(("ad%FFmin".to_string(), "pa%C3ss".to_string()))
    );
    let literal = Url::parse("rtsp://admin:100%zz%25%4@cam.example/stream").unwrap();
    assert_eq!(literal.password(), Some("100%zz%25%4"));
    assert_eq!(
        super::source::split_inline_credentials(&literal).1,
        Some(("admin".to_string(), "100%zz%%4".to_string()))
    );
}

/// ONVIF signs in as the main stream does (#107): the explicit pair over
/// `--url`'s inline user info, decoded; the substream's never.
#[test]
fn onvif_signs_in_with_the_main_streams_credentials() {
    let inline = Url::parse("rtsp://admin:s3cr%40t@cam.example/stream").unwrap();
    let bare = Url::parse("rtsp://cam.example/stream").unwrap();
    let explicit = ("operator".to_string(), "from-env".to_string());
    assert_eq!(
        super::source::onvif_credentials(None, &inline),
        Some(("admin".to_string(), "s3cr@t".to_string()))
    );
    assert_eq!(
        super::source::onvif_credentials(Some(&explicit), &inline),
        Some(explicit.clone())
    );
    assert_eq!(
        super::source::onvif_credentials(Some(&explicit), &bare),
        Some(explicit)
    );
    assert_eq!(super::source::onvif_credentials(None, &bare), None);
}

#[test]
fn urls_keep_their_path_and_mark_a_query() {
    let mut r = Redactor::new();
    let url =
        Url::parse("rtsp://[fe80::1]:554/cam/realmonitor?channel=1&password=hunter2").unwrap();
    r.learn_url(&url);
    assert_eq!(
        r.url(&url),
        format!("rtsp://{REDACTED}/cam/realmonitor?{REDACTED}")
    );
    assert!(!r.text("connect to fe80::1 refused").contains("fe80::1"));
    assert!(
        !r.text("query channel=1&password=hunter2")
            .contains("hunter2")
    );
}

#[test]
fn ipv4_addresses_the_run_never_learnt_are_redacted() {
    let r = Redactor::new();
    assert_eq!(
        r.text("events XAddr http://192.168.1.77:8899/onvif refused 10.0.0.5."),
        format!("events XAddr http://{REDACTED}/onvif refused {REDACTED}.")
    );
    // Not addresses: versions, durations, out-of-range octets.
    for kept in ["firmware 5.7.3", "after 2.5 s", "999.1.1.1", "1.2.3.4.5"] {
        assert_eq!(r.text(kept), kept);
    }
}

/// retina quotes both ends of the connection in every RTSP error, the
/// operator's own address included, and reqwest quotes the URL it failed
/// to reach, which for an ONVIF service is a host the device chose. The run
/// learnt none of them.
#[test]
fn ipv6_addresses_and_hosts_the_run_never_learnt_stay_out_of_the_report() {
    let mut obs = healthy();
    obs.sub = Some(Err("RTSP response error: 454 Session Not Found\n\
         conn: [fd12:3456:789a::42]:51234(me)->[2001:db8:0:1::7]:554@2026-12-01T12:00:00"
        .to_string()));
    obs.onvif = Stage::Done(OnvifObservations {
        device: onvif_device(),
        events: Stage::failed(
            "onvif_events_failed",
            "error sending request for url \
             (http://cam-7f3a.vendor.lan:8000/onvif/Subscription?Idx=7): \
             dns error resolving cam-7f3a.vendor.lan, fe80::1%eth0 unreachable",
        ),
    });
    let json = serde_json::to_string(&report_of(&obs)).unwrap();
    for leaked in [
        "fd12:3456:789a::42",
        "2001:db8:0:1::7",
        "fe80::1",
        "cam-7f3a.vendor.lan",
        ":8000",
        "Idx=7",
    ] {
        assert!(!json.contains(leaked), "{leaked} leaked: {json}");
    }
    // What the detail says survives around what was cut out of it.
    assert!(json.contains("454 Session Not Found"), "{json}");
    assert!(json.contains("dns error resolving"), "{json}");
}

/// A host named bare, outside any URL, is redacted once the run addressed
/// it on the device's word.
#[test]
fn hosts_the_run_addressed_are_redacted_wherever_a_detail_names_them() {
    let mut obs = healthy();
    obs.addressed = vec![Url::parse("http://nvr-backyard.lan:8000/onvif/events?sub=3").unwrap()];
    obs.onvif = Stage::Done(OnvifObservations {
        device: onvif_device(),
        events: Stage::failed(
            "onvif_events_failed",
            "dns error: failed to resolve nvr-backyard.lan (sub=3)",
        ),
    });
    let json = serde_json::to_string(&report_of(&obs)).unwrap();
    assert!(!json.contains("nvr-backyard"), "{json}");
    assert!(!json.contains("sub=3"), "{json}");
}

#[test]
fn text_that_only_looks_like_an_address_is_kept() {
    let r = Redactor::new();
    for kept in [
        "falcon_ingest::OnvifError::Transport",
        "at 12:34:56",
        "Type::new failed",
        "ratio 16:9",
    ] {
        assert_eq!(r.text(kept), kept);
    }
}

#[test]
fn percent_encoded_credentials_are_redacted_decoded_too() {
    let mut r = Redactor::new();
    r.learn_url(&Url::parse("rtsp://ad%40min:p%40ss@cam.local/s").unwrap());
    let text = r.text("user ad@min with p@ss rejected");
    assert!(!text.contains("ad@min") && !text.contains("p@ss"), "{text}");
}

proptest! {
    #[test]
    fn learnt_secrets_never_reach_the_report(
        host in "h[a-z]{8,12}\\.example",
        user in "u[a-z]{8,12}",
        password in "p[a-z0-9]{8,12}",
    ) {
        let main = Url::parse(&format!("rtsp://{user}:{password}@{host}:8554/live")).unwrap();
        let mut r = Redactor::new();
        r.learn_url(&main);
        let mut obs = healthy();
        obs.main = Err(format!("{host}:8554 refused {user}/{password}"));
        obs.onvif = Stage::failed("onvif_unreachable", format!("http://{host}/onvif: {user}"));
        let urls = StreamUrls { main, sub: None, transport: RtspTransport::Udp };
        obs.sub = None;
        let report = build_report(&obs, &assess(&obs), &urls, &r, "0.1.0", Timestamp::now());
        let json = serde_json::to_string(&report).unwrap();
        prop_assert!(!json.contains(&host));
        prop_assert!(!json.contains(&user));
        prop_assert!(!json.contains(&password));
        prop_assert!(verify::check(&report).is_empty(), "{:?}", verify::check(&report));
    }
}

#[test]
fn reports_round_trip_and_reject_unknown_fields() {
    let report = report_of(&healthy());
    let json = serde_json::to_string(&report).unwrap();
    let back: CameraReport = serde_json::from_str(&json).unwrap();
    assert_eq!(back, report);

    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    value["main"]["serial"] = serde_json::json!("EC2K-00042");
    assert!(serde_json::from_value::<CameraReport>(value).is_err());
}

// ---------------------------------------------------------------------------
// Verify
// ---------------------------------------------------------------------------

#[test]
fn verify_accepts_what_the_doctor_emits() {
    let mut degraded = healthy();
    degraded.sub = None;
    degraded.onvif = Stage::Skipped("onvif_skipped");
    let mut failed = healthy();
    failed.main = Err("refused".into());
    failed.record = Stage::Skipped("main_unavailable");
    for obs in [healthy(), degraded, failed] {
        let report = report_of(&obs);
        assert_eq!(verify::check(&report), Vec::<String>::new());
    }
}

#[test]
fn verify_catches_tampering() {
    let base = report_of(&healthy());
    let tamper: [(fn(&mut CameraReport), &str); 7] = [
        (|r| r.verdict = Verdict::Fail, "verdict"),
        (
            |r| {
                r.checks.pop();
            },
            "missing",
        ),
        (
            |r| {
                let c = r.checks[0].clone();
                r.checks[1] = c;
            },
            "more than once",
        ),
        (|r| r.main.url = "rtsp://10.0.0.5/s".into(), "main.url"),
        (
            |r| r.device.serial_hash = Some("EC2K-00042".into()),
            "serial_hash",
        ),
        (|r| r.onvif.reachable = false, "device."),
        (
            |r| r.main.keyframe_interval_seconds = Some(9.0),
            "keyframe_interval_seconds",
        ),
    ];
    for (mutate, needle) in tamper {
        let mut report = base.clone();
        mutate(&mut report);
        let violations = verify::check(&report);
        assert!(
            violations.iter().any(|v| v.contains(needle)),
            "{needle}: {violations:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Bitstream
// ---------------------------------------------------------------------------

/// A one-slice H.264 access unit whose RBSP starts with `bits`.
fn slice(nal_type: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut au = vec![0, 0, 0, 1, 0x60 | nal_type];
    au.extend_from_slice(rbsp);
    au
}

#[test]
fn h264_slice_types_parse_from_the_slice_header() {
    // first_mb_in_slice = 0 ("1"), then slice_type as ue(v).
    assert_eq!(h264_first_slice_type(&slice(1, &[0b1_1_000000])), Some(0)); // P
    assert_eq!(h264_first_slice_type(&slice(1, &[0b1_010_0000])), Some(1)); // B
    assert_eq!(h264_first_slice_type(&slice(5, &[0b1_011_0000])), Some(2)); // I
    assert_eq!(h264_first_slice_type(&slice(1, &[0b1_00111_00])), Some(1)); // B (6)
    // Parameter sets alone hold no slice.
    assert_eq!(h264_first_slice_type(&[0, 0, 0, 1, 0x67, 0x42]), None);
    // A slice after the SPS is still found.
    let mut au = vec![0, 0, 0, 1, 0x67, 0x42, 0x00];
    au.extend(slice(1, &[0b1_010_0000]));
    assert_eq!(h264_first_slice_type(&au), Some(1));
}

fn frame(pts_ms: u64, payload: Vec<u8>) -> MediaFrame {
    MediaFrame {
        payload: Bytes::from(payload),
        kind: FrameKind::Video(VideoCodec::H265),
        pts: Duration::from_millis(pts_ms),
        dts: Duration::from_millis(pts_ms),
        is_keyframe: false,
        received_at: Timestamp::now(),
    }
}

#[test]
fn out_of_order_presentation_times_are_b_frame_evidence() {
    let mut detector = BFrameDetector::new();
    for pts in [0, 100, 33, 66, 200] {
        detector.observe(&frame(pts, vec![0, 0, 1, 0x02, 0x01]));
    }
    assert_eq!(detector.evidence().pts_reorders, 1);
    assert!(detector.evidence().present());

    let mut detector = BFrameDetector::new();
    for pts in [0, 33, 66, 100] {
        detector.observe(&frame(pts, vec![0, 0, 1, 0x02, 0x01]));
    }
    assert!(!detector.evidence().present());
}

proptest! {
    #[test]
    fn slice_parsing_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..64)) {
        let _ = h264_first_slice_type(&bytes);
    }
}

// ---------------------------------------------------------------------------
// Demux
// ---------------------------------------------------------------------------

/// Real H.264: `frames` pictures, an IDR every `gop`.
fn encoded(frames: usize, gop: usize) -> Vec<Vec<u8>> {
    use openh264::OpenH264API;
    use openh264::encoder::{Encoder, EncoderConfig};
    use openh264::formats::YUVBuffer;
    let (w, h) = (160, 96);
    let mut encoder = Encoder::with_api_config(
        OpenH264API::from_source(),
        EncoderConfig::new().skip_frames(false),
    )
    .unwrap();
    (0..frames)
        .map(|i| {
            if i % gop == 0 {
                encoder.force_intra_frame();
            }
            let mut yuv = vec![128u8; w * h * 3 / 2];
            for p in yuv[..w * h].iter_mut().skip(i * 7 % (w * h)).take(200) {
                *p = 235;
            }
            encoder
                .encode(&YUVBuffer::from_vec(yuv, w, h))
                .unwrap()
                .to_vec()
        })
        .collect()
}

/// One recorded fragment of `frames`: its init segment, its bytes and its
/// frame count.
async fn segment(frames: &[Vec<u8>]) -> (Bytes, Bytes, usize) {
    let sets =
        falcon_media::nal::extract_inband_parameter_sets(VideoCodec::H264, &frames[0]).unwrap();
    let params = StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: sets.sps,
        pps: sets.pps,
        width: Some(160),
        height: Some(96),
        ..StreamParameters::default()
    };
    let media: Vec<MediaFrame> = frames
        .iter()
        .enumerate()
        .map(|(i, f)| MediaFrame {
            is_keyframe: falcon_media::nal::access_unit_is_keyframe(VideoCodec::H264, f),
            kind: FrameKind::Video(VideoCodec::H264),
            ..frame(i as u64 * 66, f.clone())
        })
        .collect();
    let muxer = Mp4SegmentMuxer::new();
    let init = muxer.init_segment(&params).await.unwrap();
    let bytes = muxer
        .build_segment(
            &params,
            &media,
            Duration::from_millis(66 * media.len() as u64),
        )
        .await
        .unwrap();
    (init, bytes, media.len())
}

#[tokio::test]
async fn a_muxed_segment_demuxes_into_its_samples() {
    let (init, bytes, count) = segment(&encoded(12, 6)).await;
    let samples = video_samples(&init, &bytes).unwrap();
    assert_eq!(samples.len(), count);
    assert!(samples[0].sync);
    assert!(samples[6].sync);
    assert!(!samples[1].sync);
    assert!(samples.iter().all(|s| s.duration > 0));
}

#[tokio::test]
async fn a_damaged_segment_is_refused_not_misread() {
    let (init, bytes, _) = segment(&encoded(6, 6)).await;
    assert!(video_samples(&init, &bytes[..bytes.len() - 3]).is_err());
    assert!(video_samples(&init, &[]).is_err());
    assert!(video_samples(&[], &bytes).is_err(), "no init, no read");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn demux_never_panics_on_damage(cut in 0usize..2000, flip in 0usize..2000, byte in any::<u8>()) {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (init, bytes, _) = runtime.block_on(segment(&encoded(3, 3)));
        let mut damaged = bytes.to_vec();
        if let Some(b) = damaged.get_mut(flip % bytes.len()) {
            *b ^= byte;
        }
        damaged.truncate(cut % (bytes.len() + 1));
        let _ = video_samples(&init, &damaged);
    }
}

/// A camera that sends no video has one fault, and it is not its init
/// segment: the recorder stores none before there is footage (adr/0090).
#[tokio::test]
async fn a_camera_that_sends_nothing_is_not_told_of_its_init_segment() {
    let ingest = falcon_ingest::SyntheticCameraIngest::new(falcon_core::CameraId::new())
        .with_total_frames(0);
    let scratch = tempfile::tempdir().unwrap();
    let second = Duration::from_secs(1);
    let stage =
        super::record::record(std::sync::Arc::new(ingest), second, second, scratch.path()).await;
    let Stage::Done(record) = stage else {
        panic!("{stage:?}");
    };
    assert_eq!((record.recordings, record.fragments), (1, 0));
    assert!(record.init_ok);
}

// ---------------------------------------------------------------------------
// A run without the command line
// ---------------------------------------------------------------------------

fn target(main: &str) -> Target {
    Target {
        main: Url::parse(main).unwrap(),
        sub: None,
        transport: RtspTransport::Tcp,
        credentials: Some(("admin".to_owned(), "s3cret".to_owned())),
        onvif: OnvifTarget::Skip,
    }
}

const QUICK: Timing = Timing {
    probe: Duration::from_secs(2),
    record: Duration::from_secs(1),
    analysis: Duration::from_secs(1),
    events: Duration::from_secs(1),
};

/// A camera nobody answers for is a report that says so, not an error, and
/// what it says names neither the camera nor its account.
#[tokio::test]
async fn check_reports_an_unreachable_camera() {
    // Port 1 refuses at once.
    let target = target("rtsp://127.0.0.1:1/stream");
    let report = check(&target, QUICK).await.unwrap();
    assert_eq!(report.verdict, Verdict::Fail);
    let ids: Vec<CheckId> = report.checks.iter().map(|c| c.id).collect();
    assert_eq!(ids, CheckId::ALL);
    let of = |id| report.checks.iter().find(|c| c.id == id).unwrap().status;
    assert_eq!(of(CheckId::RtspMain), Status::Fail);
    assert_eq!(of(CheckId::OnvifDevice), Status::Skip);
    assert!(verify::check(&report).is_empty());
    let json = serde_json::to_string(&report).unwrap();
    for secret in ["127.0.0.1", "admin", "s3cret"] {
        assert!(!json.contains(secret), "{secret} leaked: {json}");
    }
    assert!(!format!("{target:?}").contains("s3cret"));
}

#[tokio::test]
async fn check_refuses_what_is_not_rtsp() {
    let refused = check(&target("synthetic://cam/stream"), QUICK).await;
    assert!(refused.unwrap_err().to_string().contains("rtsp://"));
}

#[test]
fn the_conventional_onvif_service_is_on_the_camera_s_host() {
    let scratch = tempfile::tempdir().unwrap();
    let planned = |onvif: OnvifTarget| {
        let target = Target {
            onvif,
            ..target("rtsp://cam.lan/main")
        };
        let (plan, _) = plan(&target, QUICK, scratch.path()).unwrap();
        plan.onvif.map(|(client, window)| {
            assert_eq!(window, QUICK.events);
            client.media_service_url().host_str().unwrap().to_owned()
        })
    };
    assert_eq!(planned(OnvifTarget::Skip), None);
    let conventional = planned(OnvifTarget::Conventional);
    assert_eq!(conventional.as_deref(), Some("cam.lan"));
    let named = planned(OnvifTarget::At(
        Url::parse("http://other.lan/onvif/device_service").unwrap(),
    ));
    assert_eq!(named.as_deref(), Some("other.lan"));
}
