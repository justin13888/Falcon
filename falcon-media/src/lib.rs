//! Falcon media: the frame contract, H.264/H.265 bitstream parsing and the
//! fMP4 muxer, the segment cutter, and the ports media crosses (the motion
//! gate and the live-frame sink). Pure: no network, storage or
//! database IO (adr/0029-crate-topology.pkl).

mod error;
#[doc(hidden)]
pub mod fixtures;
mod frame;
pub mod h265;
mod live;
mod motion;
mod muxer;
pub mod nal;
mod segmenter;
pub mod sps;

pub use error::StreamError;
pub use frame::{
    AudioCodec, AudioParameters, FrameKind, MediaFrame, ParameterSets, PcmLaw, StreamParameters,
    VideoCodec,
};
pub use live::LiveFrameSink;
pub use motion::{AlwaysRecord, MotionDecision, MotionGate};
pub use muxer::{
    ConcatSegmentMuxer, Mp4SegmentMuxer, SegmentMuxer, StreamCodecInfo, avc_codec_string,
    codec_info_from_init, hevc_codec_string, init_video_codec,
};
pub use segmenter::{CutConfig, PartCut, SegmentCutter, SegmentOpen};
