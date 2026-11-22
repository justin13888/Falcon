//! Falcon ingest: camera sources (RTSP via retina, synthetic test
//! patterns), the keyframe and audio tees, the stream probe, and the ONVIF
//! client with WS-Discovery (adr/0029-crate-topology.pkl).

mod factory;
mod ingest;
mod keyframe;
mod onvif;
mod pipeline;
mod probe;

pub use factory::{
    BuiltCameraIngest, IngestKind, UnsupportedCameraScheme, build_camera_ingest,
    construct_camera_ingest, select_ingest_kind, synthetic_cadence,
};
pub use ingest::{CameraIngest, FrameStream, RetinaCameraIngest, SyntheticCameraIngest};
pub use keyframe::{KeyframeBroadcaster, KeyframeNotice, KeyframeStream};
pub use onvif::{
    Capabilities, DeviceInformation, DiscoveredDevice, MediaProfile, MotionNotification,
    OnvifClient, OnvifError, PanTilt, PtzPreset, PtzVector, PullPointSubscription,
    SubscriptionTerm,
};
// WS-Discovery, re-exported as a module because callers want both
// `discover` (multicast) and `probe` (directed).
pub use onvif::discovery;
pub use pipeline::{AudioFrameNotice, tee_audio, tee_keyframes};
pub use probe::{
    OnvifObservation, ParameterSetsLocation, StreamObservation, probe_onvif, probe_stream,
};
