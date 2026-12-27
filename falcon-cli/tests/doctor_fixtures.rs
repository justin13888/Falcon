//! `falcon camera doctor` end to end: each fixture camera runs through every
//! stage, and the verdict the report would carry is asserted.
//!
//! Two kinds of fixture. The in-process cameras below are hermetic: they
//! serve real H.264 encoded with openh264 (and the checked-in HEVC
//! parameter sets) straight into the doctor's ingest seam, so they run in
//! every `mise run test`, as does a fake ONVIF device served in process
//! for the ONVIF stage. The `mediamtx_*` cases publish ffmpeg streams to
//! a mediamtx server and go through real RTSP; they need both tools on
//! PATH, so they are ignored by default and run by `mise run e2e:mediamtx`
//! (adr/0048).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_cli::doctor::{
    BFrameEvidence, CheckId, DetectorPlan, DoctorPlan, Observations, Stage, Status, Verdict,
    assess, diagnose,
};
use falcon_core::CameraId;
use falcon_ingest::{CameraIngest, FrameStream};
use falcon_media::{FrameKind, MediaFrame, StreamError, StreamParameters, VideoCodec};
use falcon_vision::{BatchDetector, BoundingBox, CvError, Detection};
use image::RgbImage;

// ---------------------------------------------------------------------------
// In-process fixture cameras
// ---------------------------------------------------------------------------

/// Media time between frames: 15 fps.
const FRAME: Duration = Duration::from_millis(66);
/// Wall time between frames of a paced fixture: ~13x faster than real time.
const PACE: Duration = Duration::from_millis(5);

/// A camera serving a fixed GOP-aligned clip on a loop: paced and endless
/// by default, or a finite burst with `limit`.
struct FixtureCamera {
    id: CameraId,
    params: StreamParameters,
    frames: Arc<Vec<(Bytes, bool)>>,
    /// Presentation-time order of each frame within a GOP, to fake B-frame
    /// reordering; identity for an ordinary stream.
    reorder: Option<Vec<u64>>,
    /// Refuse to start, like an unreachable camera.
    refuse: bool,
    /// Frame the session starts at: non-zero joins mid-GOP.
    start_at: u64,
    /// Serve this many frames as fast as they are pulled, then end the
    /// stream, so how much media a session carries does not depend on
    /// wall time. `None` paces an endless stream at [`PACE`].
    limit: Option<u64>,
}

#[async_trait]
impl CameraIngest for FixtureCamera {
    fn camera_id(&self) -> CameraId {
        self.id
    }

    async fn start(&self) -> Result<(StreamParameters, FrameStream), StreamError> {
        if self.refuse {
            return Err(StreamError::Ingest("connection refused".to_string()));
        }
        let frames = self.frames.clone();
        let reorder = self.reorder.clone();
        let codec = self.params.video_codec.unwrap();
        let start_at = self.start_at;
        let limit = self.limit;
        let stream = futures::stream::unfold(start_at, move |i| {
            let frames = frames.clone();
            let reorder = reorder.clone();
            async move {
                match limit {
                    Some(limit) if i - start_at >= limit => return None,
                    Some(_) => {}
                    None => tokio::time::sleep(PACE).await,
                }
                let n = frames.len() as u64;
                let (payload, is_keyframe) = frames[(i % n) as usize].clone();
                let slot = match &reorder {
                    Some(order) => {
                        let gop = order.len() as u64;
                        (i / gop) * gop + order[(i % gop) as usize]
                    }
                    None => i,
                };
                let pts = FRAME * u32::try_from(slot).unwrap();
                let frame = MediaFrame {
                    payload,
                    kind: FrameKind::Video(codec),
                    pts,
                    dts: pts,
                    is_keyframe,
                    received_at: jiff::Timestamp::now(),
                };
                Some((Ok(frame), i + 1))
            }
        });
        Ok((self.params.clone(), Box::pin(stream)))
    }
}

/// A grey scene with a bright square walking across it, `gop` frames per
/// IDR, two GOPs long so the loop restarts on a keyframe.
fn h264_camera(width: usize, height: usize, gop: usize) -> FixtureCamera {
    use openh264::OpenH264API;
    use openh264::encoder::{Encoder, EncoderConfig};
    use openh264::formats::YUVBuffer;

    let mut encoder = Encoder::with_api_config(
        OpenH264API::from_source(),
        EncoderConfig::new().skip_frames(false),
    )
    .unwrap();
    let side = height / 3;
    let frames: Vec<(Bytes, bool)> = (0..gop * 2)
        .map(|i| {
            if i % gop == 0 {
                encoder.force_intra_frame();
            }
            let mut yuv = vec![128u8; width * height * 3 / 2];
            for (row, line) in yuv[..width * height].chunks_mut(width).enumerate() {
                for (col, px) in line.iter_mut().enumerate() {
                    *px = 60 + ((row / 8 + col / 8) % 2) as u8 * 40;
                }
            }
            let x = (i * 8) % (width - side);
            for row in side..2 * side {
                for col in x..x + side {
                    yuv[row * width + col] = 235;
                }
            }
            let au = encoder
                .encode(&YUVBuffer::from_vec(yuv, width, height))
                .unwrap()
                .to_vec();
            let key = falcon_media::nal::access_unit_is_keyframe(VideoCodec::H264, &au);
            (Bytes::from(au), key)
        })
        .collect();
    let sets =
        falcon_media::nal::extract_inband_parameter_sets(VideoCodec::H264, &frames[0].0).unwrap();
    FixtureCamera {
        id: CameraId::new(),
        params: StreamParameters {
            video_codec: Some(VideoCodec::H264),
            sps: sets.sps,
            pps: sets.pps,
            width: Some(width as u32),
            height: Some(height as u32),
            framerate: Some(15.0),
            ..StreamParameters::default()
        },
        frames: Arc::new(frames),
        reorder: None,
        refuse: false,
        start_at: 0,
        limit: None,
    }
}

/// An HEVC main stream: real x265 parameter sets, IRAP every `gop`.
fn h265_camera(gop: usize) -> FixtureCamera {
    use falcon_media::fixtures::h265::{IDR_HEAD, PPS, SPS, VPS};
    let annex_b = |nal: &[u8]| {
        let mut out = vec![0, 0, 0, 1];
        out.extend_from_slice(nal);
        Bytes::from(out)
    };
    // TRAIL_R (type 1) slices between the IDRs.
    let trail = [0x02, 0x01, 0xd0, 0x10, 0x20, 0x30];
    let frames = (0..gop * 2)
        .map(|i| {
            if i % gop == 0 {
                let mut au = annex_b(&VPS).to_vec();
                au.extend_from_slice(&annex_b(&SPS));
                au.extend_from_slice(&annex_b(&PPS));
                au.extend_from_slice(&annex_b(&IDR_HEAD));
                (Bytes::from(au), true)
            } else {
                (annex_b(&trail), false)
            }
        })
        .collect();
    FixtureCamera {
        id: CameraId::new(),
        params: StreamParameters {
            video_codec: Some(VideoCodec::H265),
            vps: vec![annex_b(&VPS)],
            sps: vec![annex_b(&SPS)],
            pps: vec![annex_b(&PPS)],
            width: Some(320),
            height: Some(240),
            framerate: Some(15.0),
            ..StreamParameters::default()
        },
        frames: Arc::new(frames),
        reorder: None,
        refuse: false,
        start_at: 0,
        limit: None,
    }
}

/// A detector that finds a `person` wherever a crop has white pixels.
struct WhitePixels;

impl BatchDetector for WhitePixels {
    fn detect_batch(&self, crops: &[RgbImage]) -> Result<Vec<Vec<Detection>>, CvError> {
        Ok(crops
            .iter()
            .map(|crop| {
                let found = crop.pixels().any(|p| p.0.iter().all(|c| *c > 200));
                found
                    .then(|| Detection {
                        label: "person".to_string(),
                        confidence: 0.9,
                        bbox: BoundingBox {
                            xmin: 0.0,
                            ymin: 0.0,
                            xmax: 1.0,
                            ymax: 1.0,
                        },
                    })
                    .into_iter()
                    .collect()
            })
            .collect())
    }
    fn input_size(&self) -> u32 {
        64
    }
    fn name(&self) -> &'static str {
        "white-pixels"
    }
}

/// The record window every paced fixture records under.
const RECORD_WINDOW: Duration = Duration::from_secs(2);

async fn run(
    main: impl CameraIngest,
    sub: Option<FixtureCamera>,
    detector: DetectorPlan,
) -> (Observations, tempfile::TempDir) {
    run_windowed(main, sub, detector, RECORD_WINDOW).await
}

async fn run_windowed(
    main: impl CameraIngest,
    sub: Option<FixtureCamera>,
    detector: DetectorPlan,
    record_window: Duration,
) -> (Observations, tempfile::TempDir) {
    let scratch = tempfile::tempdir().unwrap();
    let plan = DoctorPlan {
        main: Arc::new(main),
        sub: sub.map(|s| Arc::new(s) as Arc<dyn CameraIngest>),
        probe_timeout: Duration::from_secs(10),
        record_window: Some(record_window),
        analysis_window: Duration::from_secs(1),
        detector,
        onvif: None,
        snapshot: None,
        scratch: scratch.path().to_path_buf(),
    };
    (diagnose(plan).await, scratch)
}

/// A loopback port nobody else is given while the socket lives: bound and
/// never listened on, so it refuses connections. `SO_REUSEADDR` shares it
/// with a server that is told to use it, as mediamtx is.
fn held_port() -> (tokio::net::TcpSocket, u16) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

fn check(obs: &Observations, id: CheckId) -> (Status, Vec<String>) {
    let check = assess(obs).checks.into_iter().find(|c| c.id == id).unwrap();
    (check.status, check.codes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_h264_camera_with_an_h264_substream_passes() {
    let (obs, _scratch) = run(
        h264_camera(320, 192, 10),
        Some(h264_camera(160, 96, 10)),
        DetectorPlan::Detector(Arc::new(WhitePixels)),
    )
    .await;
    let assessment = assess(&obs);
    assert_eq!(assessment.verdict, Verdict::Pass, "{assessment:#?}");

    let record = obs.record.done().unwrap();
    assert!(record.fragments > 0 && record.fragments_verified == record.fragments);
    assert!(record.init_ok);
    assert!(
        record.decoded_pictures.unwrap() > 0,
        "recorded footage decodes"
    );
    assert_eq!(record.b_frames, BFrameEvidence::default());

    let analysis = obs.analysis.done().unwrap();
    assert!(analysis.frames_decoded > 0);
    assert!(analysis.motion_frames > 0, "the walking square is motion");
    assert_eq!(
        analysis.snapshot.map(|s| (s.width, s.height)),
        Some((160, 96))
    );

    let inference = obs.inference.done().unwrap();
    assert_eq!(inference.labels, vec!["person".to_string()]);
    assert_eq!(check(&obs, CheckId::OnvifDevice).0, Status::Skip);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_hevc_main_stream_with_an_h264_substream_passes() {
    let (obs, _scratch) = run(
        h265_camera(10),
        Some(h264_camera(160, 96, 10)),
        DetectorPlan::None,
    )
    .await;
    let assessment = assess(&obs);
    assert_eq!(assessment.verdict, Verdict::Pass, "{assessment:#?}");
    let record = obs.record.done().unwrap();
    assert!(record.fragments_verified > 0);
    assert_eq!(record.decoded_pictures, None, "no HEVC decoder to try");
    assert_eq!(check(&obs, CheckId::Inference).0, Status::Skip);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_without_a_substream_warns_and_is_analysed_on_keyframes() {
    let (obs, _scratch) = run(h264_camera(320, 192, 10), None, DetectorPlan::None).await;
    assert_eq!(assess(&obs).verdict, Verdict::Warn);
    assert_eq!(
        check(&obs, CheckId::RtspSub).1,
        vec!["substream_missing".to_string()]
    );
    assert_eq!(
        check(&obs, CheckId::AnalysisSource).1,
        vec!["analysis_on_main_keyframes".to_string()]
    );
    assert_eq!(check(&obs, CheckId::Record).0, Status::Pass);
    assert_eq!(check(&obs, CheckId::Decode).0, Status::Pass);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_hevc_substream_warns_that_analysis_is_impossible() {
    let (obs, _scratch) = run(
        h264_camera(320, 192, 10),
        Some(h265_camera(10)),
        DetectorPlan::None,
    )
    .await;
    assert_eq!(assess(&obs).verdict, Verdict::Warn);
    assert_eq!(
        check(&obs, CheckId::AnalysisSource).1,
        vec!["substream_not_h264".to_string()]
    );
    assert!(matches!(
        obs.analysis,
        Stage::Skipped("analysis_source_not_h264")
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reordered_frames_warn_of_b_frames() {
    let mut main = h264_camera(320, 192, 10);
    main.reorder = Some(vec![0, 2, 1, 4, 3, 6, 5, 8, 7, 9]);
    let (obs, _scratch) = run(main, Some(h264_camera(160, 96, 10)), DetectorPlan::None).await;
    assert_eq!(
        check(&obs, CheckId::BFrames).1,
        vec!["b_frames_present".to_string()]
    );
    assert_eq!(assess(&obs).verdict, Verdict::Warn);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joining_a_live_stream_mid_gop_is_not_held_against_the_camera() {
    let mut main = h264_camera(320, 192, 10);
    main.start_at = 4;
    let mut sub = h264_camera(160, 96, 10);
    sub.start_at = 4;
    let (obs, _scratch) = run(main, Some(sub), DetectorPlan::None).await;
    let assessment = assess(&obs);
    assert_eq!(assessment.verdict, Verdict::Pass, "{assessment:#?}");
    let analysis = obs.analysis.done().unwrap();
    assert_eq!(analysis.decode_errors, 0);
}

/// The first fragment of a recording may start mid-GOP (the session joined
/// one); a later one may not. A GOP longer than the recorder's 8 s
/// maximum segment forces later fragments to start mid-GOP, and the
/// exemption for the first must not hide them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gop_longer_than_the_max_segment_records_unaligned_fragments() {
    // 150 frames at 15 fps: a 10 s GOP. 450 unpaced frames are ~29.7 s of
    // media with keyframes at 0, 150 and 300. The record stage ends when
    // the stream does, so its window is only an upper bound: it is the
    // 10 s probe timeout, not the paced fixtures' 2 s, so that a loaded
    // host's slow recorder setup cannot cut the stream short.
    let mut main = h264_camera(160, 96, 150);
    main.limit = Some(450);
    let (obs, _scratch) = run_windowed(
        main,
        Some(h264_camera(160, 96, 10)),
        DetectorPlan::None,
        Duration::from_secs(10),
    )
    .await;
    let record = obs.record.done().unwrap();
    assert!(record.media_seconds > 16.0, "{record:#?}");
    assert!(record.fragments >= 3, "{record:#?}");
    assert_eq!(record.fragments_verified, record.fragments, "{record:#?}");
    assert!(record.unaligned_fragments > 0, "{record:#?}");
    assert_eq!(
        check(&obs, CheckId::Record),
        (
            Status::Warn,
            vec!["fragments_not_keyframe_aligned".to_string()]
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_camera_fails() {
    let mut main = h264_camera(160, 96, 10);
    main.refuse = true;
    let (obs, _scratch) = run(main, None, DetectorPlan::None).await;
    assert_eq!(assess(&obs).verdict, Verdict::Fail);
    assert_eq!(check(&obs, CheckId::RtspMain).0, Status::Fail);
    assert!(matches!(obs.record, Stage::Skipped("main_unavailable")));
}

// ---------------------------------------------------------------------------
// A fake ONVIF device, served in process
// ---------------------------------------------------------------------------

mod onvif {
    use falcon_cli::doctor::{Redactor, StreamUrls, build_report, prepare};
    use falcon_cli::{DoctorArgs, TransportArg};
    use falcon_core::RtspTransport;
    use falcon_ingest::OnvifClient;
    use url::Url;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn envelope(body: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"
            xmlns:tds="http://www.onvif.org/ver10/device/wsdl"
            xmlns:trt="http://www.onvif.org/ver10/media/wsdl"
            xmlns:tev="http://www.onvif.org/ver10/events/wsdl"
            xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2"
            xmlns:wsa="http://www.w3.org/2005/08/addressing"
            xmlns:tt="http://www.onvif.org/ver10/schema">
 <s:Body>{body}</s:Body>
</s:Envelope>"#
        )
    }

    /// How the fake device answers the events service.
    #[derive(Clone, Copy)]
    struct Device {
        /// Advertise an Events XAddr in `GetCapabilities`.
        events: bool,
        /// `CreatePullPointSubscription` succeeds.
        subscribe: bool,
        /// `PullMessages` succeeds, with one motion notification.
        pull: bool,
        /// Answer only requests carrying a WS-UsernameToken digest for this
        /// user; anything else gets the mock server's 404.
        login: Option<&'static str>,
    }

    const FULL: Device = Device {
        events: true,
        subscribe: true,
        pull: true,
        login: None,
    };

    /// A POST whose body names `element`, signed in as `login` when set.
    fn request(element: &str, login: Option<&str>) -> wiremock::MockBuilder {
        let mock = Mock::given(method("POST")).and(body_string_contains(element));
        match login {
            Some(user) => mock
                .and(body_string_contains(format!(
                    "<wsse:Username>{user}</wsse:Username>"
                )))
                .and(body_string_contains("#PasswordDigest")),
            None => mock,
        }
    }

    async fn answer(server: &MockServer, device: Device, element: &str, status: u16, body: String) {
        request(element, device.login)
            .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/soap+xml"))
            .mount(server)
            .await;
    }

    /// Serve `device`. The unsubscribe expectation is checked when the
    /// returned server drops.
    async fn serve(device: Device) -> MockServer {
        let server = MockServer::start().await;
        let uri = server.uri();
        let fault = envelope("<s:Fault><s:Reason><s:Text>no</s:Text></s:Reason></s:Fault>");
        answer(
            &server,
            device,
            "<tds:GetDeviceInformation",
            200,
            envelope(
                "<tds:GetDeviceInformationResponse>\
                 <tds:Manufacturer>ExampleCorp</tds:Manufacturer>\
                 <tds:Model>EC-2000</tds:Model>\
                 <tds:FirmwareVersion>V5.7.3</tds:FirmwareVersion>\
                 <tds:SerialNumber>EC2K-00042</tds:SerialNumber>\
                 <tds:HardwareId>EC2000-A</tds:HardwareId>\
                 </tds:GetDeviceInformationResponse>",
            ),
        )
        .await;
        let events = if device.events {
            format!("<tt:Events><tt:XAddr>{uri}/onvif/events</tt:XAddr></tt:Events>")
        } else {
            String::new()
        };
        answer(
            &server,
            device,
            "<tds:GetCapabilities",
            200,
            envelope(&format!(
                "<tds:GetCapabilitiesResponse><tds:Capabilities>\
                 <tt:Media><tt:XAddr>{uri}/onvif/media</tt:XAddr></tt:Media>{events}\
                 </tds:Capabilities></tds:GetCapabilitiesResponse>"
            )),
        )
        .await;
        answer(
            &server,
            device,
            "<tds:GetScopes",
            200,
            envelope(
                "<tds:GetScopesResponse><tds:Scopes><tt:ScopeDef>Fixed</tt:ScopeDef>\
                 <tt:ScopeItem>onvif://www.onvif.org/Profile/Streaming</tt:ScopeItem>\
                 </tds:Scopes></tds:GetScopesResponse>",
            ),
        )
        .await;
        answer(
            &server,
            device,
            "<trt:GetProfiles",
            200,
            envelope(
                "<trt:GetProfilesResponse><trt:Profiles token=\"main\">\
                 <tt:Name>main</tt:Name></trt:Profiles></trt:GetProfilesResponse>",
            ),
        )
        .await;
        let subscribe = if device.subscribe {
            (
                200,
                envelope(&format!(
                    "<tev:CreatePullPointSubscriptionResponse><tev:SubscriptionReference>\
                     <wsa:Address>{uri}/onvif/Subscription?Idx=7</wsa:Address>\
                     </tev:SubscriptionReference>\
                     <wsnt:TerminationTime>2026-12-01T12:01:00Z</wsnt:TerminationTime>\
                     </tev:CreatePullPointSubscriptionResponse>"
                )),
            )
        } else {
            (500, fault.clone())
        };
        answer(
            &server,
            device,
            "<tev:CreatePullPointSubscription",
            subscribe.0,
            subscribe.1,
        )
        .await;
        let pull = if device.pull {
            (
                200,
                envelope(
                    "<tev:PullMessagesResponse><wsnt:NotificationMessage>\
                     <wsnt:Topic>tns1:RuleEngine/CellMotionDetector/Motion</wsnt:Topic>\
                     <wsnt:Message><tt:Message UtcTime=\"2026-12-01T12:00:05Z\">\
                     <tt:Data><tt:SimpleItem Name=\"IsMotion\" Value=\"true\"/></tt:Data>\
                     </tt:Message></wsnt:Message></wsnt:NotificationMessage>\
                     </tev:PullMessagesResponse>",
                ),
            )
        } else {
            (500, fault)
        };
        answer(&server, device, "<tev:PullMessages", pull.0, pull.1).await;
        // A subscription that was opened is closed, whatever the pull did.
        request("<wsnt:Unsubscribe", device.login)
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                envelope("<wsnt:UnsubscribeResponse/>"),
                "application/soap+xml",
            ))
            .expect(u64::from(device.events && device.subscribe))
            .mount(&server)
            .await;
        server
    }

    /// The doctor against an unreachable RTSP camera, so only the ONVIF
    /// stage does any work.
    async fn doctor(device_service: Url) -> Observations {
        let mut main = h264_camera(160, 96, 10);
        main.refuse = true;
        let scratch = tempfile::tempdir().unwrap();
        let client = OnvifClient::new(device_service).with_timeout(Duration::from_secs(5));
        diagnose(DoctorPlan {
            main: Arc::new(main),
            sub: None,
            probe_timeout: Duration::from_secs(5),
            record_window: None,
            analysis_window: Duration::from_secs(1),
            detector: DetectorPlan::None,
            onvif: Some((client, Duration::from_secs(1))),
            snapshot: None,
            scratch: scratch.path().to_path_buf(),
        })
        .await
    }

    fn device_service(server: &MockServer) -> Url {
        Url::parse(&format!("{}/onvif/device_service", server.uri())).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_device_with_pull_point_events_passes_both_onvif_checks() {
        let server = serve(FULL).await;
        let obs = doctor(device_service(&server)).await;
        assert_eq!(check(&obs, CheckId::OnvifDevice), (Status::Pass, vec![]));
        assert_eq!(check(&obs, CheckId::OnvifEvents), (Status::Pass, vec![]));
        let onvif = obs.onvif.done().unwrap();
        assert_eq!(onvif.device.device.manufacturer, "ExampleCorp");
        assert_eq!(onvif.device.profiles, vec!["S".to_string()]);
        assert_eq!(onvif.events.done().unwrap().motion_notifications, 1);

        // Everything the device advertised is known to the report, which
        // redacts it although the command line never named it.
        let subscription = format!("{}/onvif/Subscription?Idx=7", server.uri());
        assert!(
            obs.addressed.iter().any(|u| u.as_str() == subscription),
            "{:?}",
            obs.addressed
        );
        let urls = StreamUrls {
            main: Url::parse("rtsp://cam.example/stream").unwrap(),
            sub: None,
            transport: RtspTransport::Tcp,
        };
        let assessment = assess(&obs);
        let report = build_report(
            &obs,
            &assessment,
            &urls,
            &Redactor::new(),
            "0.0.0",
            jiff::Timestamp::now(),
        );
        let json = serde_json::to_string(&report).unwrap();
        let host_port = server.uri().trim_start_matches("http://").to_string();
        assert!(!json.contains(&host_port), "{json}");
        assert_eq!(report.onvif.events, Some(true));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_device_without_an_events_service_warns() {
        let server = serve(Device {
            events: false,
            ..FULL
        })
        .await;
        let obs = doctor(device_service(&server)).await;
        assert_eq!(check(&obs, CheckId::OnvifDevice).0, Status::Pass);
        assert_eq!(
            check(&obs, CheckId::OnvifEvents),
            (Status::Warn, vec!["onvif_events_unsupported".to_string()])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_subscription_warns() {
        let server = serve(Device {
            subscribe: false,
            ..FULL
        })
        .await;
        let obs = doctor(device_service(&server)).await;
        assert_eq!(
            check(&obs, CheckId::OnvifEvents),
            (Status::Warn, vec!["onvif_events_failed".to_string()])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_pull_warns_and_still_unsubscribes() {
        let server = serve(Device {
            pull: false,
            ..FULL
        })
        .await;
        let obs = doctor(device_service(&server)).await;
        assert_eq!(
            check(&obs, CheckId::OnvifEvents),
            (Status::Warn, vec!["onvif_events_failed".to_string()])
        );
        // `serve`'s unsubscribe expectation is verified as `server` drops.
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreachable_device_warns_and_skips_events() {
        // A dropped `MockServer` would not do: it goes back to a pool, where
        // it keeps answering.
        let (_held, port) = held_port();
        let url = format!("http://127.0.0.1:{port}/onvif/device_service");
        let obs = doctor(Url::parse(&url).unwrap()).await;
        assert_eq!(
            check(&obs, CheckId::OnvifDevice),
            (Status::Warn, vec!["onvif_unreachable".to_string()])
        );
        let Stage::Failed { detail, .. } = &obs.onvif else {
            panic!("{:?}", obs.onvif);
        };
        assert!(detail.starts_with("onvif transport error"), "{detail}");
        assert_eq!(check(&obs, CheckId::OnvifEvents).0, Status::Skip);
    }

    /// Issue #107: `rtsp://user:pass@` is the only credential given, and
    /// the device refuses anonymous requests. The run built from the
    /// command line signs ONVIF in with the URL's user and password, and
    /// neither reaches the report.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inline_rtsp_credentials_sign_in_to_onvif() {
        let server = serve(Device {
            login: Some("admin"),
            ..FULL
        })
        .await;
        // Port 1 refuses at once, so only the ONVIF stage does any work.
        let args = DoctorArgs {
            url: Url::parse("rtsp://admin:s3cr%40t@127.0.0.1:1/stream").unwrap(),
            sub_url: None,
            user: None,
            password_env: None,
            transport: TransportArg::Tcp,
            timeout: 5,
            record_seconds: 0,
            analysis_seconds: 1,
            model: None,
            onvif: Some(device_service(&server)),
            no_onvif: false,
            events_seconds: 1,
            snapshot: None,
            output: None,
        };
        let scratch = tempfile::tempdir().unwrap();
        let (plan, redactor) = prepare(&args, scratch.path()).unwrap();
        let obs = diagnose(plan).await;
        assert_eq!(check(&obs, CheckId::OnvifDevice), (Status::Pass, vec![]));
        assert_eq!(check(&obs, CheckId::OnvifEvents), (Status::Pass, vec![]));

        let urls = StreamUrls {
            main: args.url.clone(),
            sub: None,
            transport: RtspTransport::Tcp,
        };
        let report = build_report(
            &obs,
            &assess(&obs),
            &urls,
            &redactor,
            "0.0.0",
            jiff::Timestamp::now(),
        );
        let json = serde_json::to_string(&report).unwrap();
        for secret in ["s3cr@t", "s3cr%40t", "admin"] {
            assert!(!json.contains(secret), "{secret} leaked: {json}");
        }
    }
}

// ---------------------------------------------------------------------------
// mediamtx fixtures (`mise run e2e:mediamtx`)
// ---------------------------------------------------------------------------

mod mediamtx {
    use std::path::Path;
    use std::process::{Child, Command, Stdio};

    use falcon_core::RtspTransport;
    use url::Url;

    use super::*;

    /// Kills the fixture processes when the test ends, pass or fail.
    struct Fleet(Vec<Child>);

    impl Drop for Fleet {
        fn drop(&mut self) {
            for child in &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn start_mediamtx(dir: &Path, port: u16) -> Child {
        let config = dir.join("mediamtx.yml");
        std::fs::write(
            &config,
            format!(
                "logLevel: error\nrtspAddress: 127.0.0.1:{port}\nrtspTransports: [tcp]\n\
                 rtmp: no\nhls: no\nwebrtc: no\nsrt: no\nmoq: no\napi: no\nmetrics: no\n\
                 pprof: no\nplayback: no\npaths:\n  all_others:\n"
            ),
        )
        .unwrap();
        Command::new("mediamtx")
            .arg(&config)
            // mediamtx writes a self-signed certificate into its working
            // directory; keep it out of the source tree.
            .current_dir(dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("mediamtx must be on PATH (mise run e2e:mediamtx installs it)")
    }

    /// Publish an endless test pattern with `codec_args` to `url`.
    fn publish(url: &str, size: &str, codec_args: &[&str]) -> Child {
        Command::new("ffmpeg")
            .args(["-loglevel", "error", "-re", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=size={size}:rate=15"))
            .args(codec_args)
            .args([
                "-pix_fmt",
                "yuv420p",
                "-f",
                "rtsp",
                "-rtsp_transport",
                "tcp",
                url,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("ffmpeg must be on PATH")
    }

    const H264: &[&str] = &[
        "-c:v", "libx264", "-preset", "veryfast", "-g", "15", "-bf", "0",
    ];
    const H264_B: &[&str] = &[
        "-c:v", "libx264", "-preset", "veryfast", "-g", "15", "-bf", "2",
    ];
    const H265: &[&str] = &[
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        "keyint=15:bframes=0:log-level=error",
    ];

    /// Publish `main` (and `sub`) and run the doctor against them over RTSP.
    async fn doctor(main: &[&str], sub: Option<&[&str]>) -> Observations {
        let dir = tempfile::tempdir().unwrap();
        let (_held, port) = held_port();
        let mut fleet = Fleet(vec![start_mediamtx(dir.path(), port)]);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let main_url = format!("rtsp://127.0.0.1:{port}/main");
        let sub_url = format!("rtsp://127.0.0.1:{port}/sub");
        fleet.0.push(publish(&main_url, "1280x720", main));
        if let Some(sub) = sub {
            fleet.0.push(publish(&sub_url, "640x360", sub));
        }
        tokio::time::sleep(Duration::from_secs(3)).await;

        let ingest = |url: &str| {
            falcon_cli::doctor::rtsp_ingest(&Url::parse(url).unwrap(), RtspTransport::Tcp, None)
                .unwrap()
        };
        let plan = DoctorPlan {
            main: ingest(&main_url),
            sub: sub.map(|_| ingest(&sub_url)),
            probe_timeout: Duration::from_secs(15),
            record_window: Some(Duration::from_secs(6)),
            analysis_window: Duration::from_secs(3),
            detector: DetectorPlan::None,
            onvif: None,
            snapshot: None,
            scratch: dir.path().join("scratch"),
        };
        std::fs::create_dir_all(&plan.scratch).unwrap();
        let obs = diagnose(plan).await;
        drop(fleet);
        obs
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs mediamtx and ffmpeg: mise run e2e:mediamtx"]
    async fn mediamtx_h264_main_and_sub_pass() {
        let obs = doctor(H264, Some(H264)).await;
        let assessment = assess(&obs);
        assert_eq!(assessment.verdict, Verdict::Pass, "{assessment:#?}");
        assert!(obs.record.done().unwrap().decoded_pictures.unwrap() > 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs mediamtx and ffmpeg: mise run e2e:mediamtx"]
    async fn mediamtx_h265_main_with_h264_sub_passes() {
        let obs = doctor(H265, Some(H264)).await;
        let assessment = assess(&obs);
        assert_eq!(assessment.verdict, Verdict::Pass, "{assessment:#?}");
        assert_eq!(obs.main.as_ref().unwrap().codec, VideoCodec::H265);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs mediamtx and ffmpeg: mise run e2e:mediamtx"]
    async fn mediamtx_b_frames_warn() {
        let obs = doctor(H264_B, Some(H264)).await;
        assert_eq!(
            check(&obs, CheckId::BFrames).1,
            vec!["b_frames_present".to_string()]
        );
        assert_eq!(assess(&obs).verdict, Verdict::Warn);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs mediamtx and ffmpeg: mise run e2e:mediamtx"]
    async fn mediamtx_missing_substream_warns() {
        let obs = doctor(H264, None).await;
        assert_eq!(
            check(&obs, CheckId::RtspSub).1,
            vec!["substream_missing".to_string()]
        );
        assert_eq!(assess(&obs).verdict, Verdict::Warn);
    }
}
