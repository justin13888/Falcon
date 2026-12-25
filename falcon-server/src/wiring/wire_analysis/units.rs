//! Access units, as the analyzer takes them.

use falcon_ingest::{KeyframeNotice, with_parameter_sets};
use falcon_media::{FrameKind, MediaFrame, VideoCodec};
use falcon_vision::{AnalysisAccessUnit, KeyframeCodec};

fn codec(codec: VideoCodec) -> KeyframeCodec {
    // Exhaustive: a new stream codec fails to compile here rather than
    // reaching the analyzer mislabelled.
    match codec {
        VideoCodec::H264 => KeyframeCodec::H264,
        VideoCodec::H265 => KeyframeCodec::H265,
    }
}

/// A substream video frame as an analysis access unit.
pub(crate) fn unit_from_frame(frame: MediaFrame) -> Option<AnalysisAccessUnit> {
    let FrameKind::Video(video) = frame.kind else {
        return None;
    };
    Some(AnalysisAccessUnit {
        codec: codec(video),
        payload: frame.payload,
        pts: frame.pts,
        keyframe: frame.is_keyframe,
        received_at: frame.received_at,
    })
}

/// A main-stream keyframe as an analysis access unit, its parameter sets
/// in-band so the analyzer's decoder can start on it.
pub(crate) fn unit_from_keyframe(notice: &KeyframeNotice) -> AnalysisAccessUnit {
    AnalysisAccessUnit {
        codec: codec(notice.codec),
        payload: with_parameter_sets(&notice.params, &notice.payload),
        pts: notice.pts,
        keyframe: true,
        received_at: notice.received_at,
    }
}
