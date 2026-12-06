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
