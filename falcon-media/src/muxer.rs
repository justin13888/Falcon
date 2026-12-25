//! Segment muxer trait + implementations.
//!
//! A muxer turns a sequence of Annex-B framed access units into the bytes
//! that go to storage and to the HLS server.
//!
//! - [`Mp4SegmentMuxer`] is the production implementation: it emits valid
//!   fragmented ISO-BMFF (fMP4) in-process — no `ffmpeg`, no external
//!   process, no transcoding (see stream/recording.md D3). The init
//!   segment is `ftyp + moov` with an `avcC` (H.264) or `hvcC` (H.265)
//!   built from the stream's parameter sets, dispatched on
//!   `StreamParameters.video_codec`; each media segment is
//!   `styp + moof + mdat` with the Annex-B access units repackaged as
//!   4-byte length-prefixed NALs (AVCC/HVCC form).
//! - [`ConcatSegmentMuxer`] is a **test fixture** that simply concatenates
//!   NAL bytes. Its output is not a playable container, so it declares an
//!   honest `application/octet-stream` content type and is only used where
//!   the storage round-trip / indexing logic is what matters.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;

use crate::error::StreamError;
use crate::frame::{FrameKind, MediaFrame, StreamParameters};

mod annexb;
mod audio;
mod boxes;
mod codec;
mod concat;
mod dimensions;
mod fragment;
mod hevc;
mod init;

use boxes::{close_box, open_box};
pub use codec::{StreamCodecInfo, avc_codec_string, codec_info_from_init, init_video_codec};
pub use concat::ConcatSegmentMuxer;
use dimensions::{BitReader, remove_emulation_prevention};
use fragment::{build_audio_run, build_media_segment, dur_nanos, ticks_90k};
pub use hevc::hevc_codec_string;
use init::build_init_segment;

/// Build a serializable segment payload from an ordered batch of frames.
#[async_trait]
pub trait SegmentMuxer: Send + Sync + 'static {
    /// Build an initialization segment (fMP4 init or equivalent) from the
    /// stream parameters. Some implementations may return an empty `Bytes`
    /// if the wire format doesn't need a separate init.
    async fn init_segment(&self, params: &StreamParameters) -> Result<Bytes, StreamError>;

    /// Build a media segment from a batch of frames. The recorder calls
    /// this once per ~2-second window of video, cut on keyframe boundary.
    /// `duration` is the wall-clock duration the segment covers.
    async fn build_segment(
        &self,
        params: &StreamParameters,
        frames: &[MediaFrame],
        duration: Duration,
    ) -> Result<Bytes, StreamError>;

    /// Build one **partial fragment** of a segment — an LL-HLS part
    /// ([stream/hls.md] `EXT-X-PART`).
    ///
    /// A segment is the byte-exact concatenation of its parts, in order, so
    /// a part is a self-contained `moof`+`mdat` continuing the same track
    /// after the same init segment. `first_in_segment` selects whether the
    /// segment-type box that opens a segment is written, so concatenating
    /// the parts reproduces exactly what a single `build_segment` call over
    /// the same frames would have produced structurally.
    ///
    /// The default implementation treats every part as a whole segment,
    /// which is correct for muxers that do not fragment
    /// ([`ConcatSegmentMuxer`]).
    async fn build_part(
        &self,
        params: &StreamParameters,
        frames: &[MediaFrame],
        duration: Duration,
        first_in_segment: bool,
    ) -> Result<Bytes, StreamError> {
        let _ = first_in_segment;
        self.build_segment(params, frames, duration).await
    }

    /// `content-type` the muxer's segments should be served as.
    fn content_type(&self) -> &'static str;

    /// Stable name for metric labels (e.g. `fmp4`, `concat`).
    fn name(&self) -> &'static str;
}

// ===========================================================================
// Mp4SegmentMuxer — the production fMP4 muxer (stream/recording.md D3)
// ===========================================================================

/// Movie timescale (for `mvhd`); the media (video) timescale is 90 kHz.
const MOVIE_TIMESCALE: u32 = 1000;
/// Video media timescale in ticks per second (stream/recording.md Design).
const VIDEO_TIMESCALE: u32 = 90_000;
/// The video track's id.
const TRACK_ID: u32 = 1;
/// The audio track's id, when the camera supplies audio
/// (stream/recording.md "Audio track"). The audio track's timescale is the
/// stream's own sample rate, never 90 kHz.
const AUDIO_TRACK_ID: u32 = 2;
/// Fallback per-sample duration (in 90 kHz ticks) when a segment carries a
/// single sample and thus has no inter-sample DTS delta to reuse: 1/30 s.
const FALLBACK_SAMPLE_DURATION: u32 = VIDEO_TIMESCALE / 30;
/// Dimensions used when neither the stream parameters nor the SPS yield a
/// usable resolution (keeps the muxer total on garbage input).
const FALLBACK_WIDTH: u32 = 1920;
const FALLBACK_HEIGHT: u32 = 1080;

/// `trun` sample flags for a sync sample (IDR keyframe): `sample_depends_on
/// = 2` (I-picture), `sample_is_non_sync_sample = 0`.
const SAMPLE_FLAG_SYNC: u32 = 0x0200_0000;
/// `trun` sample flags for a non-sync sample: `sample_depends_on = 1`
/// (P/B picture), `sample_is_non_sync_sample = 1`.
const SAMPLE_FLAG_NON_SYNC: u32 = 0x0101_0000;

/// Production fMP4 muxer. Repackages Annex-B access units into fragmented
/// ISO-BMFF entirely in-process (stream/recording.md D3): no decode, no
/// re-encode, no external binary — just `avcC` construction and `moof`
/// bookkeeping.
///
/// The `mfhd.sequence_number` must equal `recorder segment sequence + 1`
/// (stream/recording.md Design), but the [`SegmentMuxer`] trait does not
/// hand the recorder's sequence to `build_segment`. Since the recorder calls
/// [`init_segment`](SegmentMuxer::init_segment) exactly once at the start of
/// each recording (before any `build_segment`), we reset an internal counter
/// there and increment it per media segment — recovering the pinned
/// `recorder_seq + 1`, reset per recording.
#[derive(Debug, Clone)]
pub struct Mp4SegmentMuxer {
    /// Next `mfhd.sequence_number`, shared across clones of this camera's
    /// muxer. Reset to 0 by `init_segment`; `build_segment` post-increments.
    next_sequence: Arc<AtomicU32>,
    /// The recording's tfdt origin: the first dts (90 kHz ticks) seen since
    /// the last `init_segment` (a fresh init segment == a new recording).
    /// `tfdt.baseMediaDecodeTime` is pinned relative to the RECORDING's first
    /// frame (stream/recording.md), not the stream origin — after a parameter
    /// rollover the stream dts keeps climbing but the new recording restarts
    /// at 0. [`UNSET_BASE_DTS`] marks "no frame seen yet".
    base_dts: Arc<AtomicU64>,
    /// The same recording origin kept in nanoseconds, set together with
    /// [`base_dts`](Self::base_dts). The audio track's `tfdt` is derived
    /// from this shared origin, expressed in the audio timescale
    /// (stream/recording.md "Audio track": both tracks' `tfdt`s share the
    /// ingest PTS origin), without the 90 kHz rounding the video field
    /// carries.
    base_dts_nanos: Arc<AtomicU64>,
}

/// Sentinel for [`Mp4SegmentMuxer::base_dts`]: no frame seen since the last
/// (re)initialization. A real 90 kHz tick value can never reach `u64::MAX`.
const UNSET_BASE_DTS: u64 = u64::MAX;

impl Default for Mp4SegmentMuxer {
    fn default() -> Self {
        Self {
            next_sequence: Arc::new(AtomicU32::new(0)),
            base_dts: Arc::new(AtomicU64::new(UNSET_BASE_DTS)),
            base_dts_nanos: Arc::new(AtomicU64::new(UNSET_BASE_DTS)),
        }
    }
}

impl Mp4SegmentMuxer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// One `moof`+`mdat` fragment: a whole segment when it is the only one,
    /// or one LL-HLS part when a segment is cut into several. `with_styp`
    /// writes the segment-type box that opens a segment, so exactly the
    /// first part of each segment carries it and concatenating a segment's
    /// parts reproduces a single-fragment segment's structure.
    ///
    /// `mfhd.sequence_number` comes from one monotonic per-recording
    /// fragment counter shared by both callers ([stream/recording.md]
    /// "Media segment"): with one part per segment it reproduces the
    /// `recorder_seq + 1` numbering exactly, and with several it keeps
    /// climbing rather than repeating.
    fn build_fragment(
        &self,
        params: &StreamParameters,
        frames: &[MediaFrame],
        duration: Duration,
        with_styp: bool,
    ) -> Result<Bytes, StreamError> {
        // Audio frames ride in the same batch (stream/recording.md "Audio
        // track"); the video path below sees only the video frames, so a
        // camera without audio is byte-identical to the audio-free muxer.
        let video: Vec<MediaFrame> = frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::Video(_)))
            .cloned()
            .collect();
        let audio_frames: Vec<&MediaFrame> = frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::Audio(_)))
            .collect();

        // recorder_seq starts at 0; mfhd is 1-based (recorder_seq + 1).
        let sequence = self.next_sequence.fetch_add(1, Ordering::SeqCst) + 1;
        // Rebase tfdt onto the recording's first frame: the first dts seen
        // after (re)initialization becomes the origin. The nanosecond copy is
        // the same origin for the audio track's tfdt, in its own timescale.
        let first_dts = video.first().map(|f| ticks_90k(f.dts)).unwrap_or(0);
        let first_dts_nanos = video.first().map(|f| dur_nanos(f.dts)).unwrap_or(0);
        let origin = match self.base_dts.compare_exchange(
            UNSET_BASE_DTS,
            first_dts,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => first_dts,
            Err(existing) => existing,
        };
        let origin_nanos = match self.base_dts_nanos.compare_exchange(
            UNSET_BASE_DTS,
            first_dts_nanos,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => first_dts_nanos,
            Err(existing) => existing,
        };
        let base_media_decode_time = first_dts.saturating_sub(origin);
        // A segment only carries an audio traf when the session declared
        // audio AND this batch holds audio frames — an empty trun would be
        // structurally invalid (stream/recording.md "Audio track").
        let audio_run = match (&params.audio, audio_frames.is_empty()) {
            (Some(audio), false) => Some(build_audio_run(audio, &audio_frames, origin_nanos)),
            _ => None,
        };
        Ok(Bytes::from(build_media_segment(
            sequence,
            &video,
            duration,
            base_media_decode_time,
            audio_run.as_ref(),
            with_styp,
        )))
    }
}

#[async_trait]
impl SegmentMuxer for Mp4SegmentMuxer {
    async fn init_segment(&self, params: &StreamParameters) -> Result<Bytes, StreamError> {
        // A fresh recording restarts the fragment sequence and the tfdt
        // origin (stream/recording.md: baseMediaDecodeTime is relative to the
        // recording's first frame).
        self.next_sequence.store(0, Ordering::SeqCst);
        self.base_dts.store(UNSET_BASE_DTS, Ordering::SeqCst);
        self.base_dts_nanos.store(UNSET_BASE_DTS, Ordering::SeqCst);
        Ok(Bytes::from(build_init_segment(params)?))
    }

    async fn build_segment(
        &self,
        params: &StreamParameters,
        frames: &[MediaFrame],
        duration: Duration,
    ) -> Result<Bytes, StreamError> {
        self.build_fragment(params, frames, duration, true)
    }

    async fn build_part(
        &self,
        params: &StreamParameters,
        frames: &[MediaFrame],
        duration: Duration,
        first_in_segment: bool,
    ) -> Result<Bytes, StreamError> {
        self.build_fragment(params, frames, duration, first_in_segment)
    }

    fn content_type(&self) -> &'static str {
        "video/mp4"
    }

    fn name(&self) -> &'static str {
        "fmp4"
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
