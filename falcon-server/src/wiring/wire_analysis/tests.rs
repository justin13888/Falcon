#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use bytes::Bytes;
use falcon_media::{AudioCodec, StreamParameters};
use jiff::Timestamp;

use super::*;

/// The tracker reports at the configured confidence and the detector keeps
/// the weaker candidates the second association needs, never fewer.
#[test]
fn tracker_reports_at_the_configured_confidence() {
    let mut detection = DetectionConfig::default();
    let t = tracker_config(&detection);
    assert!((t.high_confidence - detection.confidence_threshold).abs() < f32::EPSILON);
    assert!(t.low_confidence <= t.high_confidence);
    detection.confidence_threshold = 0.1;
    let t = tracker_config(&detection);
    assert!(t.low_confidence <= 0.1 + f32::EPSILON);
}

/// A main-stream keyframe reaches the analyzer with its SDP parameter sets
/// in front, so a fresh decoder can start on it.
#[test]
fn keyframe_units_carry_their_parameter_sets() {
    let notice = KeyframeNotice {
        camera_id: CameraId::new(),
        codec: VideoCodec::H264,
        payload: Bytes::from_static(&[0, 0, 0, 1, 0x65, 9]),
        pts: std::time::Duration::from_secs(3),
        received_at: Timestamp::now(),
        params: Arc::new(StreamParameters {
            sps: vec![Bytes::from_static(&[0, 0, 0, 1, 0x67])],
            pps: vec![Bytes::from_static(&[0, 0, 0, 1, 0x68])],
            ..StreamParameters::default()
        }),
    };
    let unit = unit_from_keyframe(&notice);
    assert!(unit.keyframe);
    assert_eq!(unit.codec, KeyframeCodec::H264);
    assert_eq!(
        &unit.payload[..],
        &[0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65, 9]
    );
}

#[test]
fn only_video_frames_become_units() {
    let frame = |kind| MediaFrame {
        payload: Bytes::from_static(&[1]),
        kind,
        pts: std::time::Duration::ZERO,
        dts: std::time::Duration::ZERO,
        is_keyframe: false,
        received_at: Timestamp::now(),
    };
    assert!(unit_from_frame(frame(FrameKind::Video(VideoCodec::H265))).is_some());
    assert!(unit_from_frame(frame(FrameKind::Audio(AudioCodec::Aac))).is_none());
}

/// Every combination: an analysed camera reads its substream when it has
/// one and its main-stream keyframes otherwise, and a keyframe broadcaster
/// exists exactly when keyframe analysis or the motion-gate pump reads it.
#[test]
fn each_chain_reads_analysis_from_the_right_stream() {
    use AnalysisSource::{MainKeyframes, None, Substream};
    for analysed in [false, true] {
        for substream in [false, true] {
            for pump in [false, true] {
                let plan = chain_analysis(analysed, substream, pump);
                let source = match (analysed, substream) {
                    (false, _) => None,
                    (true, true) => Substream,
                    (true, false) => MainKeyframes,
                };
                assert_eq!(
                    plan,
                    ChainAnalysis {
                        source,
                        broadcaster: pump || source == MainKeyframes,
                    },
                    "analysed {analysed}, substream {substream}, pump {pump}"
                );
            }
        }
    }
}

/// Detects nothing; the test below never reaches inference.
struct NoDetector;

impl BatchDetector for NoDetector {
    fn detect_batch(
        &self,
        crops: &[image::RgbImage],
    ) -> Result<Vec<Vec<falcon_vision::Detection>>, CvError> {
        Ok(vec![Vec::new(); crops.len()])
    }
    fn input_size(&self) -> u32 {
        320
    }
    fn name(&self) -> &'static str {
        "none"
    }
}

/// #31, adr/0054: a camera analyzer that dies (a panic unwinds its task,
/// which drops it as an abort does) is made again on the same analysis
/// channel, and the outage degrades the camera's `cv:camera:{id}` until the
/// new analyzer has run stably. Without this an events-mode camera's review
/// items stop for good while it looks healthy.
#[tokio::test]
async fn a_dead_camera_analyzer_is_made_again_and_degrades_the_camera() {
    let infra = testkit::TestInfra::new().await.unwrap();
    let rig = test_rig(Arc::new(NoDetector), &infra.repos, &infra.bus);
    let cfg = testkit::synthetic_camera_config(CameraId::new());
    // The broadcaster's subscription keeps the feed task, and so the
    // analysis channel, open.
    let broadcaster = falcon_ingest::KeyframeBroadcaster::new(8);
    let cancel = CancellationToken::new();
    let meter = falcon_core::CameraStats::new().track(cfg.id);
    let mut tasks = rig.camera_tasks(
        &cfg,
        None,
        Some(broadcaster.subscribe()),
        None,
        &meter,
        &cancel,
    );
    let (feed_name, mut feed) = tasks.pop().unwrap();
    let (analyzer_name, mut analyzer) = tasks.pop().unwrap();
    assert_eq!(
        (analyzer_name, feed_name),
        ("camera-analyzer", "analysis-keyframes")
    );
    let feed = tokio::spawn(feed().unwrap());

    let first = tokio::spawn(analyzer().unwrap());
    tokio::task::yield_now().await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    let signal = rig.health.component(format!("cv:camera:{}", cfg.id));
    assert!(!signal.is_degraded(), "degraded before any analyzer died");
    let second = analyzer().expect("the camera's analyzer stays down after it died");
    assert!(
        signal.is_degraded(),
        "the analyzer died with the camera healthy"
    );
    let mut second = tokio::spawn(second);
    // Reading on the same, still open channel, the new analyzer runs on.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut second)
            .await
            .is_err(),
        "the restarted analyzer lost its input"
    );
    cancel.cancel();
    second.await.unwrap();
    feed.await.unwrap();
    assert!(
        !signal.is_degraded(),
        "a stopped analyzer left the camera degraded"
    );
}

/// A camera's motion regions use its own `motion_luma_threshold`, the one
/// per-pixel noise knob the recording gate also reads.
#[tokio::test]
async fn regions_use_the_cameras_luma_threshold() {
    let infra = testkit::TestInfra::new().await.unwrap();
    let rig = test_rig(Arc::new(NoDetector), &infra.repos, &infra.bus);
    let mut cfg = testkit::synthetic_camera_config(CameraId::new());
    cfg.motion_luma_threshold = 40;
    assert_eq!(rig.analyzer_config(&cfg, None).regions.luma_threshold, 40);
    cfg.motion_luma_threshold = 7;
    assert_eq!(rig.analyzer_config(&cfg, None).regions.luma_threshold, 7);
}

/// adr/0058: every `detection.motion_*` knob reaches the camera's motion
/// regions, and the settings' defaults are the detector's own.
#[tokio::test]
async fn the_motion_knobs_reach_the_regions() {
    let infra = testkit::TestInfra::new().await.unwrap();
    let mut rig = test_rig(Arc::new(NoDetector), &infra.repos, &infra.bus);
    let cfg = testkit::synthetic_camera_config(CameraId::new());
    assert_eq!(
        format!("{:?}", rig.analyzer_config(&cfg, None).regions),
        format!("{:?}", MotionRegionConfig::default())
    );

    rig.detection.motion_frame_height = 180;
    rig.detection.motion_contrast_normalization = false;
    rig.detection.motion_calibration = std::time::Duration::from_secs(3);
    rig.detection.motion_lightswitch_fraction = 0.9;
    rig.detection.motion_static_time = std::time::Duration::from_secs(45);
    rig.detection.motion_min_frames = 5;
    let regions = rig.analyzer_config(&cfg, None).regions;
    assert_eq!(regions.frame_height, 180);
    assert!(!regions.normalize_contrast);
    assert_eq!(regions.calibration, std::time::Duration::from_secs(3));
    assert!((regions.lightswitch_fraction - 0.9).abs() < f32::EPSILON);
    assert_eq!(regions.static_time, std::time::Duration::from_secs(45));
    assert_eq!(regions.min_frames, 5);
}

/// adr/0038: the camera's effective masks reach its analyzer.
#[tokio::test]
async fn the_cameras_masks_reach_its_analyzer() {
    let infra = testkit::TestInfra::new().await.unwrap();
    let rig = test_rig(Arc::new(NoDetector), &infra.repos, &infra.bus);
    let mut cfg = testkit::synthetic_camera_config(CameraId::new());
    assert!(rig.analyzer_config(&cfg, None).masks.is_empty());
    cfg.masks = vec![falcon_core::MaskConfig {
        name: "window".into(),
        polygon: vec![[0.0, 0.0], [0.2, 0.0], [0.2, 0.2]],
    }];
    assert_eq!(rig.analyzer_config(&cfg, None).masks, cfg.masks);
}

/// adr/0038: the camera's effective zones and the review gap reach its
/// analyzer.
#[tokio::test]
async fn the_cameras_zones_and_the_review_gap_reach_its_analyzer() {
    let infra = testkit::TestInfra::new().await.unwrap();
    let rig = test_rig(Arc::new(NoDetector), &infra.repos, &infra.bus);
    let mut cfg = testkit::synthetic_camera_config(CameraId::new());
    cfg.zones = vec![falcon_core::ZoneConfig {
        name: "porch".into(),
        polygon: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]],
        objects: vec!["person".into()],
        ..falcon_core::ZoneConfig::default()
    }];
    let analyzer = rig.analyzer_config(&cfg, None);
    assert_eq!(analyzer.zones, cfg.zones);
    assert_eq!(
        analyzer.review_gap,
        falcon_core::DetectionConfig::default().review_gap
    );
}

fn onvif_camera(source: falcon_core::MotionSource) -> CameraConfig {
    let mut cfg = testkit::synthetic_camera_config(CameraId::new());
    cfg.onvif_url = Some(url::Url::parse("http://cam.lan/onvif/device_service").unwrap());
    cfg.onvif_events = true;
    cfg.motion_source = source;
    cfg
}

/// adr/0035: only a device motion source gets a device trigger, and its
/// timing comes from the camera's keys, with a zero maximum never
/// expiring.
#[test]
fn a_device_motion_source_gets_a_trigger_with_the_cameras_timing() {
    use falcon_core::MotionSource;
    assert!(device_motion(&onvif_camera(MotionSource::Luma)).is_none());
    let mut no_events = onvif_camera(MotionSource::Onvif);
    no_events.onvif_events = false;
    assert!(device_motion(&no_events).is_none());

    let mut cfg = onvif_camera(MotionSource::Onvif);
    cfg.onvif_motion_hold_seconds = 0.0;
    cfg.onvif_max_alarm_seconds = 2.0;
    let device = device_motion(&cfg).unwrap();
    let t0 = std::time::Instant::now();
    device.record_at(true, t0);
    let at = |s: u64| t0 + std::time::Duration::from_secs(s);
    assert_eq!(
        device.verdict_at(at(1)),
        falcon_vision::DeviceVerdict::Motion
    );
    assert_eq!(
        device.verdict_at(at(2)),
        falcon_vision::DeviceVerdict::Still
    );

    cfg.onvif_max_alarm_seconds = 0.0;
    let device = device_motion(&cfg).unwrap();
    device.record_at(true, t0);
    assert_eq!(
        device.verdict_at(at(86_400)),
        falcon_vision::DeviceVerdict::Motion
    );
}

/// The analyzer follows the trigger it is handed, and a luma camera
/// ignores one.
#[tokio::test]
async fn the_analyzer_follows_the_cameras_motion_source() {
    use falcon_core::MotionSource;
    let infra = testkit::TestInfra::new().await.unwrap();
    let rig = test_rig(Arc::new(NoDetector), &infra.repos, &infra.bus);
    let cfg = onvif_camera(MotionSource::Onvif);
    assert!(matches!(
        rig.analyzer_config(&cfg, device_motion(&cfg)).motion,
        AnalysisMotion::Onvif(_)
    ));
    let cfg = onvif_camera(MotionSource::Both);
    assert!(matches!(
        rig.analyzer_config(&cfg, device_motion(&cfg)).motion,
        AnalysisMotion::Both(_)
    ));
    let cfg = onvif_camera(MotionSource::Luma);
    assert!(matches!(
        rig.analyzer_config(&cfg, device_motion(&onvif_camera(MotionSource::Onvif)))
            .motion,
        AnalysisMotion::Luma
    ));
}

/// The analysis queue degrades `cv:persistence` under its own cause, never
/// the motion-gate pump's, so neither queue's drain recovers the other.
#[test]
fn the_analysis_queue_has_its_own_health_cause() {
    use crate::wiring::wire_vision::{AUDIO_WRITES_CAUSE, PUMP_WRITES_CAUSE};
    assert_ne!(ANALYSIS_WRITES_CAUSE, PUMP_WRITES_CAUSE);
    assert_ne!(ANALYSIS_WRITES_CAUSE, AUDIO_WRITES_CAUSE);
}
