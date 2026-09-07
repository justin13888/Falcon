//! Falcon video streaming: RTSP / synthetic ingest, per-camera supervised
//! pipeline, fMP4 recorder, retention sweeper, and an HLS server. (Standard
//! HLS today; LL-HLS is the planned latency path — see stream/hls.md D1.)

mod error;
mod frame;
mod hls;
mod ingest;
mod keyframe;
mod motion;
mod muxer;
mod onvif;
mod orphan;
mod pipeline;
mod probe;
mod recorder;
mod retention;
mod supervisor;

#[cfg(test)]
mod test_helpers;

pub use error::StreamError;
pub use frame::{
    AudioCodec, AudioParameters, FrameKind, MediaFrame, ParameterSets, PcmLaw, StreamParameters,
    VideoCodec,
};
pub use hls::{HlsAssembler, HlsRegistry, WindowEntry};
pub use ingest::{CameraIngest, FrameStream, RetinaCameraIngest, SyntheticCameraIngest};
pub use keyframe::{KeyframeBroadcaster, KeyframeNotice, KeyframeStream};
pub use motion::onvif::{
    OnvifBackedGate, OnvifMotionFanout, OnvifMotionGate, OnvifMotionSink, OnvifMotionSource,
};
pub use motion::{
    ANALYSIS_HEIGHT, ANALYSIS_WIDTH, AlwaysRecord, AnalysisCapability, LumaDeltaConfig,
    LumaDeltaGate, MotionDecision, MotionGate, MotionZone, PayloadDeltaGate,
    STARVATION_FAIL_OPEN_KEYFRAMES, VERDICT_WAIT_TIMEOUT,
};
pub use muxer::{
    ConcatSegmentMuxer, Mp4SegmentMuxer, SegmentMuxer, StreamCodecInfo, avc_codec_string,
    codec_info_from_init, hevc_codec_string, init_video_codec,
};
pub use onvif::{
    Capabilities, DeviceInformation, DiscoveredDevice, MediaProfile, MotionNotification,
    OnvifClient, OnvifError, PanTilt, PtzPreset, PtzVector, PullPointSubscription,
    SubscriptionTerm,
};
// WS-Discovery, re-exported as a module because callers want both
// `discover` (multicast) and `probe` (directed). architecture.md's public
// surface list has named `onvif::discovery` since S74; it was never
// actually re-exported here, which is why nothing in the workspace could
// call it and the whole module compiled to dead code.
pub use onvif::discovery;
pub use orphan::{OrphanConfig, OrphanSweeper};
pub use pipeline::{AudioFrameNotice, tee_audio, tee_keyframes};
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
