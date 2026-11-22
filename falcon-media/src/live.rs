//! The live-part port: where the recorder publishes LL-HLS partial
//! segments as it muxes them. The recorder depends only on this trait; the
//! HLS assembler in `falcon-live` implements it
//! (adr/0029-crate-topology.pkl).

use std::time::Duration;

use bytes::Bytes;
use falcon_core::RecordingId;

/// One LL-HLS partial segment, published by the recorder as soon as it is
/// muxed ([stream/hls.md] `EXT-X-PART`).
///
/// Parts live in memory only. They are never written to object storage: the
/// finished segment already carries the same bytes, and a surveillance host
/// often runs its metadata plane on flash whose write budget is a design
/// constraint ([operations/host-setup.md] "Write budget"). Publishing a part
/// therefore costs RAM bounded by the part buffer, and nothing else.
#[derive(Debug, Clone)]
pub struct MediaPart {
    /// The recording the part's segment belongs to.
    pub recording_id: RecordingId,
    /// The sequence of the segment this part belongs to.
    pub segment_sequence: u64,
    /// 0-based index within that segment.
    pub index: u32,
    /// The part's own duration.
    pub duration: Duration,
    /// Whether the part begins with a keyframe, i.e. is independently
    /// decodable (`INDEPENDENT=YES`). Only the first part of a
    /// keyframe-aligned segment is.
    pub independent: bool,
    /// The muxed `moof`+`mdat` bytes (the first part of a segment also
    /// carries its `styp`).
    pub bytes: Bytes,
}

/// Where the recorder publishes parts as it muxes them.
///
/// Kept as a trait so the recorder never depends on the assembler: a
/// recording-only deployment, and every recorder unit test, passes nothing
/// and pays nothing.
pub trait LivePartSink: Send + Sync + 'static {
    /// Publish one freshly-muxed part. Must not block: the recorder calls
    /// this on the frame path.
    fn publish_part(&self, part: MediaPart);
}
