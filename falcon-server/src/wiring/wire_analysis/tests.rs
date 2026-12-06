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

/// A camera's motion regions use its own `motion_luma_threshold`, the one
/// per-pixel noise knob the recording gate also reads.
#[tokio::test]
async fn regions_use_the_cameras_luma_threshold() {
    let infra = testkit::TestInfra::new().await.unwrap();
    let rig = test_rig(Arc::new(NoDetector), &infra.repos, &infra.bus);
    let mut cfg = testkit::synthetic_camera_config(CameraId::new());
    cfg.motion_luma_threshold = 40;
    assert_eq!(rig.analyzer_config(&cfg).regions.luma_threshold, 40);
    cfg.motion_luma_threshold = 7;
    assert_eq!(rig.analyzer_config(&cfg).regions.luma_threshold, 7);
}

/// The analysis queue degrades `cv:persistence` under its own cause, never
/// the motion-gate pump's, so neither queue's drain recovers the other.
#[test]
fn the_analysis_queue_has_its_own_health_cause() {
    use crate::wiring::wire_vision::{AUDIO_WRITES_CAUSE, PUMP_WRITES_CAUSE};
    assert_ne!(ANALYSIS_WRITES_CAUSE, PUMP_WRITES_CAUSE);
    assert_ne!(ANALYSIS_WRITES_CAUSE, AUDIO_WRITES_CAUSE);
}
