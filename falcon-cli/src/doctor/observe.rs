//! What one doctor run observed, stage by stage.
//!
//! These are the verdict's only input: [`super::assess`] reads nothing
//! else, so a run recorded here can be judged again without a camera or a
//! network.

use falcon_ingest::{OnvifObservation, StreamObservation};
use falcon_media::VideoCodec;
use url::Url;

/// How a stage of the run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Stage<T> {
    /// The stage ran and observed `T`.
    Done(T),
    /// The stage did not run; `code` says why (`--no-onvif`, no model, an
    /// earlier stage it needs failed).
    Skipped(&'static str),
    /// The stage ran and could not finish. `code` is machine-readable;
    /// `detail` is the underlying error, redacted before it is published.
    Failed { code: &'static str, detail: String },
}

impl<T> Stage<T> {
    /// The observation, when the stage finished.
    pub fn done(&self) -> Option<&T> {
        match self {
            Self::Done(value) => Some(value),
            Self::Skipped(_) | Self::Failed { .. } => None,
        }
    }

    /// A failed stage carrying `detail`.
    pub fn failed(code: &'static str, detail: impl std::fmt::Display) -> Self {
        Self::Failed {
            code,
            detail: detail.to_string(),
        }
    }
}

/// Everything one run observed.
#[derive(Debug, Clone, PartialEq)]
pub struct Observations {
    /// The main (recorded) stream's probe. `Err` carries the failure.
    pub main: Result<StreamObservation, String>,
    /// The substream's probe; `None` when no substream was given.
    pub sub: Option<Result<StreamObservation, String>>,
    /// The record-and-demux stage on the main stream.
    pub record: Stage<RecordObservation>,
    /// Decode, motion and snapshot on the analysis source.
    pub analysis: Stage<AnalysisObservation>,
    /// One inference pass on the last analysed frame.
    pub inference: Stage<InferenceObservation>,
    /// ONVIF device identity and capabilities.
    pub onvif: Stage<OnvifObservations>,
    /// Endpoints the run was sent to that the command line did not name:
    /// the service XAddrs and pull point an ONVIF device advertised. The
    /// report redacts everything that identifies them, as it does for the
    /// URLs it was given.
    pub addressed: Vec<Url>,
}

/// B-frame evidence gathered from the main stream's access units.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BFrameEvidence {
    /// H.264 access units whose first slice is a B slice.
    pub b_slices: u64,
    /// Access units whose presentation time is earlier than the one before
    /// it: frames delivered out of display order.
    pub pts_reorders: u64,
}

impl BFrameEvidence {
    /// Whether the stream carries B-frames.
    #[must_use]
    pub fn present(&self) -> bool {
        self.b_slices > 0 || self.pts_reorders > 0
    }
}

/// What recording the main stream through the real recorder produced.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordObservation {
    /// How long the recorder was run, in seconds.
    pub requested_seconds: u64,
    /// Access units handed to the recorder.
    pub frames: u64,
    /// Keyframes among them.
    pub keyframes: u64,
    /// B-frame evidence from the same access units.
    pub b_frames: BFrameEvidence,
    /// Recordings the recorder opened (more than one means it rolled over
    /// on a parameter-set change).
    pub recordings: u32,
    /// Fragments the recorder indexed.
    pub fragments: u32,
    /// Distinct chunks those fragments were written to.
    pub chunks: u32,
    /// Every recording's init segment parsed back to a video codec.
    pub init_ok: bool,
    /// Fragments read back from their chunk and demuxed whole.
    pub fragments_verified: u32,
    /// Video samples the demuxed fragments hold.
    pub samples: u64,
    /// Fragments after the first of their recording whose first sample is
    /// not a sync sample. A recording's first fragment may start mid-GOP:
    /// the session joined a live stream between keyframes.
    pub unaligned_fragments: u32,
    /// Media time the demuxed fragments cover, in seconds.
    pub media_seconds: f64,
    /// Pictures decoded from the first recorded fragment; `None` when the
    /// stream is not H.264 and there is no decoder to try.
    pub decoded_pictures: Option<u32>,
    /// Why a fragment failed to read or demux, one entry per fragment.
    pub errors: Vec<String>,
}

/// Which stream analysis decodes, as the server would choose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnalysisSource {
    /// Every access unit of the substream.
    Substream,
    /// Only the main stream's keyframes: the camera has no substream.
    MainKeyframes,
}

impl AnalysisSource {
    /// The report spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Substream => "substream",
            Self::MainKeyframes => "main_keyframes",
        }
    }
}

/// What decoding the analysis source produced.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalysisObservation {
    pub source: AnalysisSource,
    pub codec: VideoCodec,
    /// Access units handed to the decoder.
    pub frames_fed: u64,
    /// Pictures the decoder produced.
    pub frames_decoded: u64,
    /// Access units the decoder rejected.
    pub decode_errors: u64,
    /// Decoded picture size.
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Pictures the sampler admitted to motion detection.
    pub frames_sampled: u64,
    /// Sampled pictures with at least one motion region.
    pub motion_frames: u64,
    /// Most motion regions one picture yielded.
    pub max_regions: u32,
    /// The JPEG still encoded from the last decoded picture.
    pub snapshot: Option<SnapshotObservation>,
}

/// A JPEG still encoded from a decoded picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotObservation {
    pub width: u32,
    pub height: u32,
    pub jpeg_bytes: u64,
}

/// One inference pass over the last analysed picture.
#[derive(Debug, Clone, PartialEq)]
pub struct InferenceObservation {
    /// The detector's stable name.
    pub detector: String,
    /// The execution provider that ran it (`cpu`, `openvino`), when known.
    pub provider: Option<String>,
    /// Regions submitted: the motion regions, or the whole picture when
    /// there were none.
    pub regions: u32,
    /// Objects found.
    pub detections: u32,
    /// Their labels, sorted and deduplicated.
    pub labels: Vec<String>,
    /// Time from submission to result.
    pub latency_ms: u64,
}

/// The ONVIF half of the run.
#[derive(Debug, Clone, PartialEq)]
pub struct OnvifObservations {
    /// Device identity, scopes, profiles and audio, as the compatibility
    /// probe reads them.
    pub device: OnvifObservation,
    /// A pull-point subscription opened against the events service.
    pub events: Stage<EventsObservation>,
}

/// What the pull-point subscription returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventsObservation {
    /// Motion notifications pulled during the window.
    pub motion_notifications: u32,
}
