//! Falcon ingest: camera sources (RTSP via retina, synthetic test
//! patterns), the keyframe and audio tees, talk-back to a camera's
//! speaker, the stream probe, and the ONVIF client with WS-Discovery
//! (adr/0077).

mod factory;
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzzing;
mod ingest;
mod keyframe;
mod onvif;
mod pipeline;
mod probe;
mod substream;
mod talkback;

pub use factory::{
    BuiltCameraIngest, IngestKind, UnsupportedCameraScheme, build_camera_ingest,
    build_substream_ingest, construct_camera_ingest, select_ingest_kind, synthetic_cadence,
};
pub use ingest::{CameraIngest, FrameStream, RetinaCameraIngest, SyntheticCameraIngest};
pub use keyframe::{KeyframeBroadcaster, KeyframeNotice, KeyframeStream};
pub use onvif::{
    Capabilities, DeviceInformation, DiscoveredDevice, MediaProfile, MotionNotification,
    OnvifClient, OnvifError, PullPointSubscription, SubscriptionTerm,
};
// WS-Discovery, re-exported as a module because callers want both
// `discover` (multicast) and `probe` (directed).
pub use onvif::discovery;
pub use pipeline::{AudioFrameNotice, LiveTeeIngest, tee_audio, tee_keyframes};
pub use probe::{
    OnvifObservation, ParameterSetsLocation, StreamObservation, probe_onvif, probe_stream,
};
pub use substream::{SubstreamBackoff, run_substream, with_parameter_sets};
pub use talkback::{Speaker, TALK_SAMPLE_RATE, TalkbackError};
