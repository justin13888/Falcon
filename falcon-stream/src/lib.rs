//! Falcon video streaming: RTSP / synthetic ingest, per-camera supervised
//! pipeline, fMP4 recorder, retention sweeper, and an HLS server. (Standard
//! HLS today; LL-HLS is the planned latency path — see stream/hls.md D1.)

pub mod error;
pub mod frame;
pub mod hls;
pub mod ingest;
pub mod keyframe;
pub mod motion;
pub mod muxer;
pub mod onvif;
pub mod orphan;
pub mod pipeline;
pub mod probe;
pub mod recorder;
pub mod retention;
pub mod supervisor;

#[cfg(test)]
mod test_helpers;

pub use error::StreamError;
pub use frame::{AudioCodec, FrameKind, MediaFrame, ParameterSets, StreamParameters, VideoCodec};
pub use hls::{HlsAssembler, HlsRegistry, WindowEntry};
pub use ingest::{CameraIngest, FrameStream, RetinaCameraIngest, SyntheticCameraIngest};
pub use keyframe::{KeyframeBroadcaster, KeyframeNotice, KeyframeStream};
pub use motion::{
    AlwaysRecord, LumaDeltaConfig, LumaDeltaGate, MotionDecision, MotionGate, PayloadDeltaGate,
};
pub use muxer::{
    ConcatSegmentMuxer, Mp4SegmentMuxer, SegmentMuxer, StreamCodecInfo, avc_codec_string,
    codec_info_from_init, codec_info_from_params,
};
pub use onvif::{OnvifClient, OnvifError};
pub use orphan::{OrphanConfig, OrphanSweeper};
pub use pipeline::tee_keyframes;
pub use probe::{
    OnvifObservation, ParameterSetsLocation, StreamObservation, probe_onvif, probe_stream,
};
pub use recorder::{Recorder, RecorderConfig};
pub use retention::{CameraRetention, EvictionConfig, RetentionConfig, RetentionSweeper};
pub use supervisor::{BackoffConfig, CameraSupervisor, SupervisorConfig};

#[cfg(any(test, feature = "mocks"))]
pub use ingest::MockCameraIngest;
#[cfg(any(test, feature = "mocks"))]
pub use motion::MockMotionGate;
#[cfg(any(test, feature = "mocks"))]
pub use muxer::MockSegmentMuxer;
