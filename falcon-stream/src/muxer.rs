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
use crate::frame::{
    AudioCodec, AudioParameters, FrameKind, MediaFrame, PcmLaw, StreamParameters, VideoCodec,
};

mod hevc;

pub use hevc::hevc_codec_string;

/// Build a serializable segment payload from an ordered batch of frames.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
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

// ---------------------------------------------------------------------------
// Init segment: ftyp + moov
// ---------------------------------------------------------------------------

/// Video sample description for the init segment's `stsd`: which sample
/// entry (`avc1`/`hvc1`) is written and from which parameter sets
/// (stream/recording.md "fMP4 muxing"). Parameter-set slices are bare NALs
/// (start codes stripped).
enum VideoSampleDesc<'a> {
    Avc {
        sps: &'a [&'a [u8]],
        pps: &'a [&'a [u8]],
    },
    Hevc {
        vps: &'a [&'a [u8]],
        sps: &'a [&'a [u8]],
        pps: &'a [&'a [u8]],
    },
}

/// Reject a value the fMP4 16.16 fixed-point fields cannot hold: `v << 16`
/// on a `u32` silently wraps for `v >= 65536`, producing an init segment
/// that lies to every player. Both the `tkhd` width/height and the audio
/// sample entry's `samplerate` are stream-controlled (SPS / SDP), so the
/// guard is a typed refusal, not an assertion.
fn ensure_16_16(field: &'static str, value: u32) -> Result<(), StreamError> {
    if value > u32::from(u16::MAX) {
        return Err(StreamError::UnrepresentableParameter { field, value });
    }
    Ok(())
}

fn build_init_segment(params: &StreamParameters) -> Result<Vec<u8>, StreamError> {
    let mut buf = Vec::with_capacity(1024);

    let sps: Vec<&[u8]> = params.sps.iter().map(|n| strip_start_code(n)).collect();
    let pps: Vec<&[u8]> = params.pps.iter().map(|n| strip_start_code(n)).collect();

    if let Some(audio) = &params.audio {
        ensure_16_16("audio sample_rate", audio.sample_rate)?;
    }

    // Dispatch on the recording's codec (stream/recording.md Design: "the
    // sample-entry choice follows `StreamParameters.video_codec`"). Anything
    // that is not explicitly H.265 takes the H.264 path unchanged.
    if params.video_codec == Some(VideoCodec::H265) {
        let vps: Vec<&[u8]> = params.vps.iter().map(|n| strip_start_code(n)).collect();
        let (width, height) = hevc::track_dimensions_hevc(params, &sps);
        ensure_16_16("video width", width)?;
        ensure_16_16("video height", height)?;
        write_ftyp(&mut buf, None);
        let desc = VideoSampleDesc::Hevc {
            vps: &vps,
            sps: &sps,
            pps: &pps,
        };
        write_moov(&mut buf, &desc, width, height, params.audio.as_ref());
    } else {
        let (width, height) = track_dimensions(params, &sps);
        ensure_16_16("video width", width)?;
        ensure_16_16("video height", height)?;
        write_ftyp(&mut buf, Some(b"avc1"));
        let desc = VideoSampleDesc::Avc {
            sps: &sps,
            pps: &pps,
        };
        write_moov(&mut buf, &desc, width, height, params.audio.as_ref());
    }
    Ok(buf)
}

/// `ftyp`. The H.264 path advertises the `avc1` structural brand; the H.265
/// path advertises no codec brand (ISO/IEC 14496-15 defines no `hvc1` file
/// brand — the fourcc is a sample entry, not a brand) and relies on the
/// codec-independent `isom`/`iso5`/`iso6`/`mp41` set.
fn write_ftyp(buf: &mut Vec<u8>, codec_brand: Option<&[u8; 4]>) {
    let start = open_box(buf, b"ftyp");
    buf.extend_from_slice(b"isom"); // major_brand
    buf.extend_from_slice(&512u32.to_be_bytes()); // minor_version
    buf.extend_from_slice(b"isom");
    buf.extend_from_slice(b"iso5");
    buf.extend_from_slice(b"iso6");
    if let Some(brand) = codec_brand {
        buf.extend_from_slice(brand);
    }
    buf.extend_from_slice(b"mp41");
    close_box(buf, start);
}

fn write_moov(
    buf: &mut Vec<u8>,
    desc: &VideoSampleDesc<'_>,
    width: u32,
    height: u32,
    audio: Option<&AudioParameters>,
) {
    let start = open_box(buf, b"moov");
    // A camera with no audio produces exactly the audio-free bytes: the only
    // moov differences with audio are the extra trak/trex and next_track_ID
    // (stream/recording.md "Audio track").
    write_mvhd(buf, if audio.is_some() { 3 } else { 2 });
    write_trak(buf, desc, width, height);
    if let Some(audio) = audio {
        write_audio_trak(buf, audio);
    }
    write_mvex(buf, audio.is_some());
    close_box(buf, start);
}

fn write_mvhd(buf: &mut Vec<u8>, next_track_id: u32) {
    let start = open_box(buf, b"mvhd");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version 0 + flags
    buf.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    buf.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    buf.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes()); // duration (fragmented => 0)
    buf.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    buf.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    buf.extend_from_slice(&0u16.to_be_bytes()); // reserved
    buf.extend_from_slice(&[0u8; 8]); // reserved (2 x u32)
    write_unity_matrix(buf);
    buf.extend_from_slice(&[0u8; 24]); // pre_defined (6 x u32)
    buf.extend_from_slice(&next_track_id.to_be_bytes());
    close_box(buf, start);
}

fn write_trak(buf: &mut Vec<u8>, desc: &VideoSampleDesc<'_>, width: u32, height: u32) {
    let start = open_box(buf, b"trak");
    write_tkhd(buf, width, height);
    write_mdia(buf, desc, width, height);
    close_box(buf, start);
}

fn write_tkhd(buf: &mut Vec<u8>, width: u32, height: u32) {
    let start = open_box(buf, b"tkhd");
    // flags 0x000007: track_enabled | in_movie | in_preview
    buf.extend_from_slice(&[0, 0x00, 0x00, 0x07]);
    buf.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    buf.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    buf.extend_from_slice(&TRACK_ID.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes()); // reserved
    buf.extend_from_slice(&0u32.to_be_bytes()); // duration
    buf.extend_from_slice(&[0u8; 8]); // reserved (2 x u32)
    buf.extend_from_slice(&0u16.to_be_bytes()); // layer
    buf.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    buf.extend_from_slice(&0u16.to_be_bytes()); // volume (0 for video)
    buf.extend_from_slice(&0u16.to_be_bytes()); // reserved
    write_unity_matrix(buf);
    buf.extend_from_slice(&(width << 16).to_be_bytes()); // width 16.16
    buf.extend_from_slice(&(height << 16).to_be_bytes()); // height 16.16
    close_box(buf, start);
}

fn write_mdia(buf: &mut Vec<u8>, desc: &VideoSampleDesc<'_>, width: u32, height: u32) {
    let start = open_box(buf, b"mdia");
    write_mdhd(buf);
    write_hdlr(buf);
    write_minf(buf, desc, width, height);
    close_box(buf, start);
}

fn write_mdhd(buf: &mut Vec<u8>) {
    let start = open_box(buf, b"mdhd");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version 0 + flags
    buf.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    buf.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    buf.extend_from_slice(&VIDEO_TIMESCALE.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes()); // duration
    buf.extend_from_slice(&0x55c4u16.to_be_bytes()); // language 'und'
    buf.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    close_box(buf, start);
}

fn write_hdlr(buf: &mut Vec<u8>) {
    let start = open_box(buf, b"hdlr");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    buf.extend_from_slice(b"vide"); // handler_type
    buf.extend_from_slice(&[0u8; 12]); // reserved (3 x u32)
    buf.extend_from_slice(b"VideoHandler\0");
    close_box(buf, start);
}

fn write_minf(buf: &mut Vec<u8>, desc: &VideoSampleDesc<'_>, width: u32, height: u32) {
    let start = open_box(buf, b"minf");
    // vmhd
    let vmhd = open_box(buf, b"vmhd");
    buf.extend_from_slice(&[0, 0x00, 0x00, 0x01]); // flags 1
    buf.extend_from_slice(&[0u8; 8]); // graphicsmode + opcolor (3 x u16)
    close_box(buf, vmhd);
    // dinf > dref > url
    let dinf = open_box(buf, b"dinf");
    let dref = open_box(buf, b"dref");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&1u32.to_be_bytes()); // entry_count
    let url = open_box(buf, b"url ");
    buf.extend_from_slice(&[0, 0x00, 0x00, 0x01]); // flags 1: self-contained
    close_box(buf, url);
    close_box(buf, dref);
    close_box(buf, dinf);
    // stbl
    write_stbl(buf, desc, width, height);
    close_box(buf, start);
}

fn write_stbl(buf: &mut Vec<u8>, desc: &VideoSampleDesc<'_>, width: u32, height: u32) {
    let start = open_box(buf, b"stbl");
    write_stsd(buf, desc, width, height);
    // Empty sample tables — samples live in the fragments.
    write_full_box_with(buf, b"stts", &0u32.to_be_bytes()); // entry_count 0
    write_full_box_with(buf, b"stsc", &0u32.to_be_bytes());
    // stsz: sample_size 0, sample_count 0
    write_full_box_with(buf, b"stsz", &[0u8; 8]);
    write_full_box_with(buf, b"stco", &0u32.to_be_bytes());
    close_box(buf, start);
}

fn write_stsd(buf: &mut Vec<u8>, desc: &VideoSampleDesc<'_>, width: u32, height: u32) {
    let start = open_box(buf, b"stsd");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&1u32.to_be_bytes()); // entry_count
    match desc {
        VideoSampleDesc::Avc { sps, pps } => write_avc1(buf, sps, pps, width, height),
        VideoSampleDesc::Hevc { vps, sps, pps } => write_hvc1(buf, vps, sps, pps, width, height),
    }
    close_box(buf, start);
}

fn write_avc1(buf: &mut Vec<u8>, sps: &[&[u8]], pps: &[&[u8]], width: u32, height: u32) {
    let start = open_visual_sample_entry(buf, b"avc1", width, height);
    write_avcc(buf, sps, pps);
    close_box(buf, start);
}

/// `hvc1` sample entry embedding an `hvcC` (stream/recording.md D10: `hvc1`,
/// not `hev1` — parameter sets live only in the `hvcC`).
fn write_hvc1(
    buf: &mut Vec<u8>,
    vps: &[&[u8]],
    sps: &[&[u8]],
    pps: &[&[u8]],
    width: u32,
    height: u32,
) {
    let start = open_visual_sample_entry(buf, b"hvc1", width, height);
    hevc::write_hvcc(buf, vps, sps, pps);
    close_box(buf, start);
}

/// Open a VisualSampleEntry box (ISO 14496-12 §12.1.3) and write its fixed
/// 78-byte header; the caller appends the codec configuration box and closes
/// the box. Identical for `avc1` and `hvc1`.
fn open_visual_sample_entry(buf: &mut Vec<u8>, fourcc: &[u8; 4], width: u32, height: u32) -> usize {
    let start = open_box(buf, fourcc);
    // SampleEntry
    buf.extend_from_slice(&[0u8; 6]); // reserved
    buf.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    // VisualSampleEntry
    buf.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    buf.extend_from_slice(&0u16.to_be_bytes()); // reserved
    buf.extend_from_slice(&[0u8; 12]); // pre_defined (3 x u32)
    buf.extend_from_slice(&(width as u16).to_be_bytes());
    buf.extend_from_slice(&(height as u16).to_be_bytes());
    buf.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72dpi
    buf.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72dpi
    buf.extend_from_slice(&0u32.to_be_bytes()); // reserved
    buf.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    buf.extend_from_slice(&[0u8; 32]); // compressorname (empty, length-prefixed)
    buf.extend_from_slice(&0x0018u16.to_be_bytes()); // depth
    buf.extend_from_slice(&0xffffu16.to_be_bytes()); // pre_defined = -1
    start
}

fn write_avcc(buf: &mut Vec<u8>, sps: &[&[u8]], pps: &[&[u8]]) {
    let start = open_box(buf, b"avcC");
    // AVCDecoderConfigurationRecord. profile/compat/level come from the SPS
    // (bytes after the 1-byte NAL header); zeros if there is no SPS.
    let (profile, compat, level) = sps
        .first()
        .and_then(|s| (s.len() >= 4).then(|| (s[1], s[2], s[3])))
        .unwrap_or((0, 0, 0));
    buf.push(1); // configurationVersion
    buf.push(profile); // AVCProfileIndication
    buf.push(compat); // profile_compatibility
    buf.push(level); // AVCLevelIndication
    buf.push(0xff); // 6 bits reserved + lengthSizeMinusOne = 3
    buf.push(0xe0 | (sps.len() as u8 & 0x1f)); // 3 bits reserved + numOfSPS
    for s in sps {
        buf.extend_from_slice(&(s.len() as u16).to_be_bytes());
        buf.extend_from_slice(s);
    }
    buf.push(pps.len() as u8); // numOfPPS
    for p in pps {
        buf.extend_from_slice(&(p.len() as u16).to_be_bytes());
        buf.extend_from_slice(p);
    }
    close_box(buf, start);
}

fn write_mvex(buf: &mut Vec<u8>, with_audio: bool) {
    let start = open_box(buf, b"mvex");
    write_trex(buf, TRACK_ID);
    if with_audio {
        write_trex(buf, AUDIO_TRACK_ID);
    }
    close_box(buf, start);
}

fn write_trex(buf: &mut Vec<u8>, track_id: u32) {
    let trex = open_box(buf, b"trex");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&track_id.to_be_bytes());
    buf.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    buf.extend_from_slice(&0u32.to_be_bytes()); // default_sample_duration
    buf.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
    buf.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
    close_box(buf, trex);
}

// ---------------------------------------------------------------------------
// Audio track (stream/recording.md "Audio track") — passthrough only, D6.
// ---------------------------------------------------------------------------

/// Second `trak` for the camera's audio stream. Timescale is the stream's
/// own sample rate (48000 for Opus, the AAC stream's rate for `mp4a`, 8000
/// for G.711) — never 90 kHz (stream/recording.md "Audio track").
fn write_audio_trak(buf: &mut Vec<u8>, audio: &AudioParameters) {
    let start = open_box(buf, b"trak");
    write_audio_tkhd(buf);
    write_audio_mdia(buf, audio);
    close_box(buf, start);
}

fn write_audio_tkhd(buf: &mut Vec<u8>) {
    let start = open_box(buf, b"tkhd");
    // flags 0x000007: track_enabled | in_movie | in_preview
    buf.extend_from_slice(&[0, 0x00, 0x00, 0x07]);
    buf.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    buf.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    buf.extend_from_slice(&AUDIO_TRACK_ID.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes()); // reserved
    buf.extend_from_slice(&0u32.to_be_bytes()); // duration
    buf.extend_from_slice(&[0u8; 8]); // reserved (2 x u32)
    buf.extend_from_slice(&0u16.to_be_bytes()); // layer
    buf.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    buf.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0 (audio)
    buf.extend_from_slice(&0u16.to_be_bytes()); // reserved
    write_unity_matrix(buf);
    buf.extend_from_slice(&0u32.to_be_bytes()); // width (0 for audio)
    buf.extend_from_slice(&0u32.to_be_bytes()); // height
    close_box(buf, start);
}

fn write_audio_mdia(buf: &mut Vec<u8>, audio: &AudioParameters) {
    let start = open_box(buf, b"mdia");
    // mdhd — timescale is the audio sample rate.
    let mdhd = open_box(buf, b"mdhd");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version 0 + flags
    buf.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    buf.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    buf.extend_from_slice(&audio.sample_rate.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes()); // duration
    buf.extend_from_slice(&0x55c4u16.to_be_bytes()); // language 'und'
    buf.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    close_box(buf, mdhd);
    // hdlr
    let hdlr = open_box(buf, b"hdlr");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    buf.extend_from_slice(b"soun"); // handler_type
    buf.extend_from_slice(&[0u8; 12]); // reserved (3 x u32)
    buf.extend_from_slice(b"SoundHandler\0");
    close_box(buf, hdlr);
    // minf
    let minf = open_box(buf, b"minf");
    // smhd
    let smhd = open_box(buf, b"smhd");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&0u16.to_be_bytes()); // balance
    buf.extend_from_slice(&0u16.to_be_bytes()); // reserved
    close_box(buf, smhd);
    // dinf > dref > url
    let dinf = open_box(buf, b"dinf");
    let dref = open_box(buf, b"dref");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&1u32.to_be_bytes()); // entry_count
    let url = open_box(buf, b"url ");
    buf.extend_from_slice(&[0, 0x00, 0x00, 0x01]); // flags 1: self-contained
    close_box(buf, url);
    close_box(buf, dref);
    close_box(buf, dinf);
    // stbl
    let stbl = open_box(buf, b"stbl");
    let stsd = open_box(buf, b"stsd");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&1u32.to_be_bytes()); // entry_count
    write_audio_sample_entry(buf, audio);
    close_box(buf, stsd);
    // Empty sample tables — samples live in the fragments.
    write_full_box_with(buf, b"stts", &0u32.to_be_bytes());
    write_full_box_with(buf, b"stsc", &0u32.to_be_bytes());
    write_full_box_with(buf, b"stsz", &[0u8; 8]);
    write_full_box_with(buf, b"stco", &0u32.to_be_bytes());
    close_box(buf, stbl);
    close_box(buf, minf);
    close_box(buf, start);
}

/// The audio sample entry pinned in stream/recording.md "Audio track":
/// `mp4a` + `esds` for AAC, `Opus` + `dOps` for Opus, `ulaw`/`alaw` for
/// G.711 PCM. Passthrough only — nothing here transcodes (D6).
fn write_audio_sample_entry(buf: &mut Vec<u8>, audio: &AudioParameters) {
    let (fourcc, sample_size): (&[u8; 4], u16) = match audio.codec {
        AudioCodec::Aac => (b"mp4a", 16),
        AudioCodec::Opus => (b"Opus", 16),
        // G.711 is 8-bit companded samples; the legacy sample_size field
        // doubles as bits-per-coded-sample for these QuickTime entries.
        AudioCodec::Pcm => match audio.law {
            Some(PcmLaw::Alaw) => (b"alaw", 8),
            _ => (b"ulaw", 8),
        },
    };
    let start = open_box(buf, fourcc);
    // SampleEntry
    buf.extend_from_slice(&[0u8; 6]); // reserved
    buf.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    // AudioSampleEntry (ISO 14496-12 §12.2.3)
    buf.extend_from_slice(&[0u8; 8]); // reserved (2 x u32)
    buf.extend_from_slice(&audio.channels.to_be_bytes());
    buf.extend_from_slice(&sample_size.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    buf.extend_from_slice(&0u16.to_be_bytes()); // reserved
    // samplerate as 16.16. Rates >= 65536 would wrap here; they are refused
    // with a typed error by `build_init_segment`'s `ensure_16_16` guard
    // before any box is written, so the shift is provably in range.
    buf.extend_from_slice(&(audio.sample_rate << 16).to_be_bytes());
    match audio.codec {
        AudioCodec::Aac => write_esds(buf, &audio.audio_specific_config),
        AudioCodec::Opus => write_dops(buf, audio),
        AudioCodec::Pcm => {}
    }
    close_box(buf, start);
}

/// `esds` (MP4ES_DescriptorBox): ES_Descriptor > DecoderConfigDescriptor
/// (ObjectTypeIndication 0x40, AAC) > DecSpecificInfo carrying the
/// AudioSpecificConfig verbatim from the SDP fmtp `config`
/// (stream/recording.md "Audio track").
fn write_esds(buf: &mut Vec<u8>, asc: &[u8]) {
    let start = open_box(buf, b"esds");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    // Descriptor sizes, inside out. All are < 128 so single-byte lengths
    // suffice (an ASC is a handful of bytes).
    let dec_specific_len = asc.len();
    let decoder_config_len = 13 + 2 + dec_specific_len;
    let sl_config_len = 1;
    let es_len = 3 + (2 + decoder_config_len) + (2 + sl_config_len);
    // ES_Descriptor (tag 0x03)
    buf.push(0x03);
    buf.push(es_len as u8);
    buf.extend_from_slice(&0u16.to_be_bytes()); // ES_ID
    buf.push(0); // flags: no dependencies, no URL, no OCR
    // DecoderConfigDescriptor (tag 0x04)
    buf.push(0x04);
    buf.push(decoder_config_len as u8);
    buf.push(0x40); // objectTypeIndication: Audio ISO/IEC 14496-3
    buf.push(0x15); // streamType 5 (audio) << 2 | reserved 1
    buf.extend_from_slice(&[0, 0, 0]); // bufferSizeDB
    buf.extend_from_slice(&0u32.to_be_bytes()); // maxBitrate (unknown)
    buf.extend_from_slice(&0u32.to_be_bytes()); // avgBitrate (unknown)
    // DecoderSpecificInfo (tag 0x05): the AudioSpecificConfig verbatim.
    buf.push(0x05);
    buf.push(dec_specific_len as u8);
    buf.extend_from_slice(asc);
    // SLConfigDescriptor (tag 0x06), predefined 2 ("MP4").
    buf.push(0x06);
    buf.push(sl_config_len as u8);
    buf.push(0x02);
    close_box(buf, start);
}

/// `dOps` (OpusSpecificBox, Opus-in-ISOBMFF §4.3.2). PreSkip is pinned 0:
/// the RTP passthrough has no access to the encoder's lookahead, and 0 never
/// discards audible samples (stream/recording.md "Audio track").
fn write_dops(buf: &mut Vec<u8>, audio: &AudioParameters) {
    let start = open_box(buf, b"dOps");
    buf.push(0); // Version
    buf.push(audio.channels.min(255) as u8); // OutputChannelCount
    buf.extend_from_slice(&0u16.to_be_bytes()); // PreSkip
    buf.extend_from_slice(&audio.sample_rate.to_be_bytes()); // InputSampleRate
    buf.extend_from_slice(&0u16.to_be_bytes()); // OutputGain
    buf.push(0); // ChannelMappingFamily 0 (mono/stereo)
    close_box(buf, start);
}

// ---------------------------------------------------------------------------
// Media segment: styp + moof + mdat
// ---------------------------------------------------------------------------

/// A single access unit repackaged for `mdat`, with its timing.
struct Sample {
    data: Vec<u8>,
    duration: u32,
    is_keyframe: bool,
    composition_offset: i32,
}

/// One audio sample for the segment's audio `traf`: the coded audio frame
/// verbatim (passthrough, stream/recording.md D6) and its duration in the
/// audio track's own timescale.
struct AudioSample {
    data: Bytes,
    duration: u32,
}

/// The audio half of one media segment: samples plus the audio-timescale
/// `tfdt.baseMediaDecodeTime`, derived from the same recording origin as the
/// video track's (stream/recording.md "Audio track").
struct AudioRun {
    samples: Vec<AudioSample>,
    base_media_decode_time: u64,
}

/// Build the audio run for one segment. Per-sample durations come from
/// successive DTS deltas; the last sample takes the codec's nominal frame
/// duration (AAC: the AudioSpecificConfig frame length; Opus: 20 ms; G.711:
/// one tick per payload byte — 8-bit mono samples at the track timescale).
fn build_audio_run(audio: &AudioParameters, frames: &[&MediaFrame], origin_nanos: u64) -> AudioRun {
    let rate = audio.sample_rate;
    let dts: Vec<u64> = frames.iter().map(|f| ticks(f.dts, rate)).collect();
    let n = frames.len();
    let samples = frames
        .iter()
        .enumerate()
        .map(|(i, f)| AudioSample {
            data: f.payload.clone(),
            duration: match (i + 1 < n, dts.get(i + 1), dts.get(i)) {
                (true, Some(next), Some(cur)) => next.saturating_sub(*cur) as u32,
                _ => nominal_audio_frame_ticks(audio, f.payload.len()),
            },
        })
        .collect();
    let first_dts_nanos = frames.first().map(|f| dur_nanos(f.dts)).unwrap_or(0);
    let base_media_decode_time = nanos_to_ticks(first_dts_nanos.saturating_sub(origin_nanos), rate);
    AudioRun {
        samples,
        base_media_decode_time,
    }
}

/// Nominal duration of one coded audio frame in track-timescale ticks
/// (stream/recording.md "Audio track" duration rule).
fn nominal_audio_frame_ticks(audio: &AudioParameters, payload_len: usize) -> u32 {
    match audio.codec {
        AudioCodec::Aac => audio.frame_length.unwrap_or(1024),
        // RFC 7587 default frame duration is 20 ms.
        AudioCodec::Opus => audio.sample_rate / 50,
        // G.711: 8-bit mono — one sample per payload byte.
        AudioCodec::Pcm => payload_len as u32,
    }
}

fn build_media_segment(
    sequence: u32,
    frames: &[MediaFrame],
    seg_duration: Duration,
    base_media_decode_time: u64,
    audio: Option<&AudioRun>,
    with_styp: bool,
) -> Vec<u8> {
    let samples = build_samples(frames, seg_duration);

    let mut out = Vec::with_capacity(64 + samples.iter().map(|s| s.data.len() + 20).sum::<usize>());
    // Only the first fragment of a segment opens it with a `styp`; later
    // parts continue the same segment (stream/hls.md `EXT-X-PART`).
    if with_styp {
        write_styp(&mut out);
    }

    // Build the moof into a scratch buffer so we can compute its length and
    // patch each trun's data_offset before appending it and the mdat.
    let mut moof = Vec::with_capacity(128 + samples.len() * 16);
    let (data_offset_pos, audio_offset_pos) =
        write_moof(&mut moof, sequence, base_media_decode_time, &samples, audio);
    // default-base-is-moof: data_offset is relative to the moof start; the
    // mdat payload begins right after the moof and the 8-byte mdat header.
    // Interleaving is per-fragment run, video first then audio
    // (stream/recording.md "Audio track"): the video trun points at the
    // start of the mdat payload, the audio trun just past the video bytes.
    let video_bytes: usize = samples.iter().map(|s| s.data.len()).sum();
    let data_offset = (moof.len() + 8) as i32;
    moof[data_offset_pos..data_offset_pos + 4].copy_from_slice(&data_offset.to_be_bytes());
    if let Some(pos) = audio_offset_pos {
        let audio_offset = (moof.len() + 8 + video_bytes) as i32;
        moof[pos..pos + 4].copy_from_slice(&audio_offset.to_be_bytes());
    }
    out.extend_from_slice(&moof);

    // mdat: the video run, then the audio run.
    let mdat = open_box(&mut out, b"mdat");
    for s in &samples {
        out.extend_from_slice(&s.data);
    }
    if let Some(run) = audio {
        for s in &run.samples {
            out.extend_from_slice(&s.data);
        }
    }
    close_box(&mut out, mdat);
    out
}

fn build_samples(frames: &[MediaFrame], seg_duration: Duration) -> Vec<Sample> {
    let dts: Vec<u64> = frames.iter().map(|f| ticks_90k(f.dts)).collect();
    let n = frames.len();
    frames
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let duration = if i + 1 < n {
                dts[i + 1].saturating_sub(dts[i]) as u32
            } else if i > 0 {
                // Last sample reuses the previous DTS delta.
                dts[i].saturating_sub(dts[i - 1]) as u32
            } else {
                // Single-sample segment: no delta to reuse.
                let d = ticks_90k(seg_duration) as u32;
                if d > 0 { d } else { FALLBACK_SAMPLE_DURATION }
            };
            let composition_offset = (ticks_90k(f.pts) as i64 - ticks_90k(f.dts) as i64) as i32;
            // Codec dispatch per frame: H.265 access units additionally drop
            // parameter-set and AUD NALs from mdat (hvc1 places the sets in
            // the hvcC, stream/recording.md D10); everything else takes the
            // H.264 conversion unchanged.
            let data = match f.kind {
                FrameKind::Video(VideoCodec::H265) => annexb_to_hvcc(&f.payload),
                _ => annexb_to_avcc(&f.payload),
            };
            Sample {
                data,
                duration,
                is_keyframe: f.is_keyframe,
                composition_offset,
            }
        })
        .collect()
}

fn write_styp(buf: &mut Vec<u8>) {
    let start = open_box(buf, b"styp");
    buf.extend_from_slice(b"msdh"); // major_brand
    buf.extend_from_slice(&0u32.to_be_bytes()); // minor_version
    // Only `msdh`: `msix` would promise a `sidx` box that is never written
    // (the doc pins `styp + moof + mdat`, stream/recording.md).
    buf.extend_from_slice(b"msdh");
    close_box(buf, start);
}

/// Writes the `moof` box. Returns the absolute offsets (within `buf`) of the
/// video `trun`'s 4-byte `data_offset` field — and the audio `trun`'s, when
/// an audio run is present — which the caller patches once the final `moof`
/// length is known.
fn write_moof(
    buf: &mut Vec<u8>,
    sequence: u32,
    base_media_decode_time: u64,
    samples: &[Sample],
    audio: Option<&AudioRun>,
) -> (usize, Option<usize>) {
    let start = open_box(buf, b"moof");
    // mfhd
    let mfhd = open_box(buf, b"mfhd");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&sequence.to_be_bytes());
    close_box(buf, mfhd);
    // traf (video)
    let traf = open_box(buf, b"traf");
    // tfhd — flags 0x020000: default-base-is-moof (no other optional fields)
    let tfhd = open_box(buf, b"tfhd");
    buf.extend_from_slice(&[0, 0x02, 0x00, 0x00]);
    buf.extend_from_slice(&TRACK_ID.to_be_bytes());
    close_box(buf, tfhd);
    // tfdt (version 1, 64-bit baseMediaDecodeTime)
    let tfdt = open_box(buf, b"tfdt");
    buf.extend_from_slice(&[1, 0, 0, 0]); // version 1 + flags
    buf.extend_from_slice(&base_media_decode_time.to_be_bytes());
    close_box(buf, tfdt);
    // trun
    let data_offset_pos = write_trun(buf, samples);
    close_box(buf, traf);
    // traf (audio) — same moof, interleaved per fragment
    // (stream/recording.md "Audio track").
    let audio_offset_pos = audio.map(|run| {
        let traf = open_box(buf, b"traf");
        let tfhd = open_box(buf, b"tfhd");
        buf.extend_from_slice(&[0, 0x02, 0x00, 0x00]); // default-base-is-moof
        buf.extend_from_slice(&AUDIO_TRACK_ID.to_be_bytes());
        close_box(buf, tfhd);
        let tfdt = open_box(buf, b"tfdt");
        buf.extend_from_slice(&[1, 0, 0, 0]); // version 1 + flags
        buf.extend_from_slice(&run.base_media_decode_time.to_be_bytes());
        close_box(buf, tfdt);
        let pos = write_audio_trun(buf, &run.samples);
        close_box(buf, traf);
        pos
    });
    close_box(buf, start);
    (data_offset_pos, audio_offset_pos)
}

/// Audio `trun`: version 0, data-offset + sample-duration + sample-size
/// present. No per-sample flags (every audio sample is a sync sample under
/// the `trex` defaults) and no composition offsets (audio pts == dts).
fn write_audio_trun(buf: &mut Vec<u8>, samples: &[AudioSample]) -> usize {
    let start = open_box(buf, b"trun");
    // flags: 0x000001 data-offset | 0x000100 duration | 0x000200 size
    buf.extend_from_slice(&[0, 0x00, 0x03, 0x01]);
    buf.extend_from_slice(&(samples.len() as u32).to_be_bytes()); // sample_count
    let data_offset_pos = buf.len();
    buf.extend_from_slice(&0i32.to_be_bytes()); // data_offset (patched later)
    for s in samples {
        buf.extend_from_slice(&s.duration.to_be_bytes());
        buf.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
    }
    close_box(buf, start);
    data_offset_pos
}

fn write_trun(buf: &mut Vec<u8>, samples: &[Sample]) -> usize {
    let start = open_box(buf, b"trun");
    // version 1 (signed composition offsets); flags:
    //   0x000001 data-offset-present
    //   0x000100 sample-duration-present
    //   0x000200 sample-size-present
    //   0x000400 sample-flags-present
    //   0x000800 sample-composition-time-offsets-present
    buf.extend_from_slice(&[1, 0x00, 0x0f, 0x01]);
    buf.extend_from_slice(&(samples.len() as u32).to_be_bytes()); // sample_count
    let data_offset_pos = buf.len();
    buf.extend_from_slice(&0i32.to_be_bytes()); // data_offset (patched later)
    for s in samples {
        let flags = if s.is_keyframe {
            SAMPLE_FLAG_SYNC
        } else {
            SAMPLE_FLAG_NON_SYNC
        };
        buf.extend_from_slice(&s.duration.to_be_bytes());
        buf.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
        buf.extend_from_slice(&flags.to_be_bytes());
        buf.extend_from_slice(&s.composition_offset.to_be_bytes());
    }
    close_box(buf, start);
    data_offset_pos
}

// ---------------------------------------------------------------------------
// Box-writing helpers
// ---------------------------------------------------------------------------

/// Open a box: writes a placeholder size and the 4-byte type, returning the
/// index of the size field for [`close_box`] to patch.
fn open_box(buf: &mut Vec<u8>, box_type: &[u8; 4]) -> usize {
    let pos = buf.len();
    buf.extend_from_slice(&[0, 0, 0, 0]); // size placeholder
    buf.extend_from_slice(box_type);
    pos
}

/// Patch a box's size field with the number of bytes written since [`open_box`].
fn close_box(buf: &mut [u8], start: usize) {
    let size = (buf.len() - start) as u32;
    buf[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

/// Write a FullBox (version 0, flags 0) whose body is exactly `body`.
fn write_full_box_with(buf: &mut Vec<u8>, box_type: &[u8; 4], body: &[u8]) {
    let start = open_box(buf, box_type);
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(body);
    close_box(buf, start);
}

fn write_unity_matrix(buf: &mut Vec<u8>) {
    const M: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
    for v in M {
        buf.extend_from_slice(&v.to_be_bytes());
    }
}

// ---------------------------------------------------------------------------
// Annex-B <-> length-prefixed (AVCC/HVCC) repackaging
// ---------------------------------------------------------------------------

/// Repackage one Annex-B access unit into AVCC (4-byte big-endian
/// length-prefixed) form. Every NAL is kept — the H.264 path never filters
/// (stream/recording.md Design).
fn annexb_to_avcc(au: &[u8]) -> Vec<u8> {
    annexb_to_length_prefixed(au, |_| true)
}

/// Repackage one Annex-B H.265 access unit into HVCC form, dropping
/// VPS/SPS/PPS (32/33/34) and AUD (35) NALs: the `hvc1` sample entry
/// promises the parameter sets live only in the `hvcC`
/// (stream/recording.md D10). Slice data is untouched.
fn annexb_to_hvcc(au: &[u8]) -> Vec<u8> {
    annexb_to_length_prefixed(au, |nal| !hevc::is_hevc_config_nal(nal))
}

/// Walk the Annex-B start codes of one access unit and rewrite each kept NAL
/// as a 4-byte big-endian length prefix + NAL bytes. The walk is
/// codec-independent — it never interprets NAL payloads beyond the caller's
/// `keep` filter. Handles both 3- and 4-byte start codes and multi-NAL
/// access units. Empty NALs are skipped; input with no start code is treated
/// as a single NAL. Never panics (stream/recording.md: garbage in, valid
/// boxes out).
fn annexb_to_length_prefixed(au: &[u8], keep: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(au.len() + 8);
    let mut nal_start = match find_start_code(au, 0) {
        Some((_, after)) => after,
        // No start code: treat the whole payload as one NAL.
        None => {
            if !au.is_empty() && keep(au) {
                out.extend_from_slice(&(au.len() as u32).to_be_bytes());
                out.extend_from_slice(au);
            }
            return out;
        }
    };
    loop {
        let (next_sc, next_nal) = match find_start_code(au, nal_start) {
            Some(x) => x,
            None => (au.len(), au.len()),
        };
        // Trim any trailing zero byte(s) belonging to the *next* 4-byte start
        // code's leading zero. RBSP trailing bits guarantee a NAL never
        // legitimately ends in 0x00, so this is safe.
        let mut end = next_sc;
        while end > nal_start && au[end - 1] == 0 {
            end -= 1;
        }
        let nal = &au[nal_start..end];
        if !nal.is_empty() && keep(nal) {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
        if next_nal >= au.len() {
            break;
        }
        nal_start = next_nal;
    }
    out
}

/// Find the next Annex-B start code (`00 00 01`) at or after `from`,
/// returning `(start_code_index, nal_start_index)`.
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            return Some((i, i + 3));
        }
        i += 1;
    }
    None
}

/// Strip a leading Annex-B start code (`00 00 01` or `00 00 00 01`) from a
/// NAL, returning the raw NAL bytes (NAL header included). Returns the input
/// unchanged if it carries no start code.
fn strip_start_code(nal: &[u8]) -> &[u8] {
    if nal.len() >= 4 && nal[0] == 0 && nal[1] == 0 && nal[2] == 0 && nal[3] == 1 {
        &nal[4..]
    } else if nal.len() >= 3 && nal[0] == 0 && nal[1] == 0 && nal[2] == 1 {
        &nal[3..]
    } else {
        nal
    }
}

fn ticks_90k(d: Duration) -> u64 {
    ticks(d, VIDEO_TIMESCALE)
}

/// Duration → ticks at an arbitrary timescale (the audio track runs on its
/// own sample rate, stream/recording.md "Audio track").
fn ticks(d: Duration, timescale: u32) -> u64 {
    ((d.as_nanos() * u128::from(timescale)) / 1_000_000_000) as u64
}

/// Duration → whole nanoseconds, saturating (u64 nanoseconds cover ~584
/// years of media time).
fn dur_nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Nanoseconds → ticks at a timescale.
fn nanos_to_ticks(nanos: u64, timescale: u32) -> u64 {
    ((u128::from(nanos) * u128::from(timescale)) / 1_000_000_000) as u64
}

// ---------------------------------------------------------------------------
// SPS-derived codec info (CODECS string + resolution) — stream/hls.md
// ---------------------------------------------------------------------------

/// Codec + resolution derived from a stream's SPS, used to render the HLS
/// master playlist's `CODECS` and `BANDWIDTH` attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamCodecInfo {
    /// RFC 6381 codec string, e.g. `avc1.42c01f`.
    pub codec: String,
    pub width: u32,
    pub height: u32,
}

impl StreamCodecInfo {
    /// Resolution-based bandwidth estimate (stream/hls.md): the pixel count
    /// scaled by a lumped bits-per-pixel factor of 2, floored so tiny/unknown
    /// resolutions still advertise a plausible variant.
    #[must_use]
    pub fn bandwidth(&self) -> u64 {
        (u64::from(self.width) * u64::from(self.height) * 2).max(500_000)
    }
}

/// Derive the RFC 6381 `avc1.PPCCLL` codec string from an SPS NAL
/// (profile_idc / constraint-flags / level_idc = the 3 bytes after the NAL
/// header). Returns `None` if the SPS is too short.
#[must_use]
pub fn avc_codec_string(sps_annexb: &[u8]) -> Option<String> {
    let sps = strip_start_code(sps_annexb);
    if sps.len() < 4 {
        return None;
    }
    Some(format!("avc1.{:02x}{:02x}{:02x}", sps[1], sps[2], sps[3]))
}

/// Derive codec + resolution from stream parameters, dispatching on
/// `video_codec` exactly as the muxer does. Total: falls back to parsed SPS
/// dimensions, then to a default resolution; returns `None` when the SPS is
/// unusable for a codec string.
///
/// Test-only since the HLS master playlist moved to init-segment-derived
/// codec info (`codec_info_from_init`, stream/hls.md D7): it survives as the
/// params-side cross-check in the init round-trip tests below — no
/// production path derives codec info without an init segment anymore.
#[cfg(test)]
fn codec_info_from_params(params: &StreamParameters) -> Option<StreamCodecInfo> {
    let sps: Vec<&[u8]> = params.sps.iter().map(|n| strip_start_code(n)).collect();
    if params.video_codec == Some(VideoCodec::H265) {
        let codec = hevc::hevc_codec_string_from_sps(sps.first()?)?;
        let (width, height) = hevc::track_dimensions_hevc(params, &sps);
        return Some(StreamCodecInfo {
            codec,
            width,
            height,
        });
    }
    let codec = avc_codec_string(params.sps.first()?)?;
    let (width, height) = track_dimensions(params, &sps);
    Some(StreamCodecInfo {
        codec,
        width,
        height,
    })
}

/// Walk `moov > trak > mdia > minf > stbl > stsd` of an fMP4 init segment
/// and return the sample-entry list (past the stsd FullBox header).
fn stsd_entries(init: &[u8]) -> Option<&[u8]> {
    let moov = find_child(init, b"moov")?;
    let trak = find_child(moov, b"trak")?;
    let mdia = find_child(trak, b"mdia")?;
    let minf = find_child(mdia, b"minf")?;
    let stbl = find_child(minf, b"stbl")?;
    let stsd = find_child(stbl, b"stsd")?;
    // stsd is a FullBox with an entry_count before its child sample entries.
    stsd.get(8..)
}

/// The video codec an fMP4 init segment declares, by its sample entry's
/// four-character code (`avc1` → H.264, `hvc1` → H.265). Used by the HLS
/// fallback selection (stream/hls.md D7): only a stream *known* to be HEVC
/// may fall back to the HEVC codec string.
#[must_use]
pub fn init_video_codec(init: &[u8]) -> Option<VideoCodec> {
    let entries = stsd_entries(init)?;
    if find_child(entries, b"avc1").is_some() {
        Some(VideoCodec::H264)
    } else if find_child(entries, b"hvc1").is_some() {
        Some(VideoCodec::H265)
    } else {
        None
    }
}

/// Derive codec + resolution from an fMP4 init segment produced by
/// [`Mp4SegmentMuxer`], dispatching on the sample entry's four-character
/// code (`avc1` → `avcC`, `hvc1` → `hvcC`; stream/hls.md D7). Returns
/// `None` on any structural surprise.
#[must_use]
pub fn codec_info_from_init(init: &[u8]) -> Option<StreamCodecInfo> {
    let entries = stsd_entries(init)?;
    if let Some(avc1) = find_child(entries, b"avc1") {
        // avc1: 78 bytes of sample-entry header precede the child boxes;
        // width and height are u16s at offsets 24 and 26.
        let width = u16::from_be_bytes([*avc1.get(24)?, *avc1.get(25)?]);
        let height = u16::from_be_bytes([*avc1.get(26)?, *avc1.get(27)?]);
        let avc1_children = avc1.get(78..)?;
        let avcc = find_child(avc1_children, b"avcC")?;
        let profile = *avcc.get(1)?;
        let compat = *avcc.get(2)?;
        let level = *avcc.get(3)?;
        return Some(StreamCodecInfo {
            codec: format!("avc1.{profile:02x}{compat:02x}{level:02x}"),
            width: u32::from(width),
            height: u32::from(height),
        });
    }
    // hvc1: same VisualSampleEntry layout, hvcC child.
    let hvc1 = find_child(entries, b"hvc1")?;
    let width = u16::from_be_bytes([*hvc1.get(24)?, *hvc1.get(25)?]);
    let height = u16::from_be_bytes([*hvc1.get(26)?, *hvc1.get(27)?]);
    let hvc1_children = hvc1.get(78..)?;
    let hvcc = find_child(hvc1_children, b"hvcC")?;
    let codec = hevc_codec_string(hvcc)?;
    Some(StreamCodecInfo {
        codec,
        width: u32::from(width),
        height: u32::from(height),
    })
}

/// Return the payload of the first child box of `data` with the given type.
fn find_child<'a>(data: &'a [u8], want: &[u8; 4]) -> Option<&'a [u8]> {
    let mut i = 0;
    while i + 8 <= data.len() {
        let size = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        let box_type = &data[i + 4..i + 8];
        // A size of 0 means "to end of file"; 1 means a 64-bit largesize.
        let end = match size {
            0 => data.len(),
            1 => return None, // 64-bit boxes are never emitted by our muxer.
            s if s >= 8 && i + s <= data.len() => i + s,
            _ => return None,
        };
        if box_type == want {
            return data.get(i + 8..end);
        }
        i = end;
    }
    None
}

/// Choose the track's pixel dimensions (stream/recording.md Design: from the
/// SPS). The stream parameters carry the ingest's own SPS-derived resolution
/// (retina's `pixel_dimensions`, the synthetic source's configured size), so
/// they are preferred; a direct SPS parse is the fallback when they are
/// absent, and a default keeps the muxer total on garbage input. Always
/// returns a non-zero resolution.
fn track_dimensions(params: &StreamParameters, sps: &[&[u8]]) -> (u32, u32) {
    match (params.width, params.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
        _ => sps
            .first()
            .and_then(|s| parse_sps_dimensions(s))
            .filter(|&(w, h)| w > 0 && h > 0)
            .unwrap_or((FALLBACK_WIDTH, FALLBACK_HEIGHT)),
    }
}

/// Best-effort H.264 SPS width/height parse (baseline/main/high without a
/// scaling matrix). Returns `None` on anything it cannot parse — the caller
/// falls back to the stream parameters, so garbage input never panics.
fn parse_sps_dimensions(sps: &[u8]) -> Option<(u32, u32)> {
    // sps[0] is the NAL header; the SPS RBSP follows. Remove emulation
    // prevention bytes across the RBSP before bit-reading.
    if sps.len() < 4 {
        return None;
    }
    let rbsp = remove_emulation_prevention(&sps[1..]);
    let mut r = BitReader::new(&rbsp);

    let profile_idc = r.u(8)? as u8;
    let _constraint = r.u(8)?; // constraint_set flags + reserved
    let _level_idc = r.u(8)?;
    let _sps_id = r.ue()?;

    let mut chroma_format_idc = 1u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.u(1)?; // separate_colour_plane_flag
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.u(1)?; // qpprime_y_zero_transform_bypass_flag
        if r.u(1)? == 1 {
            // seq_scaling_matrix_present — bail rather than mis-skip lists.
            return None;
        }
    }

    r.ue()?; // log2_max_frame_num_minus4
    let pic_order_cnt_type = r.ue()?;
    if pic_order_cnt_type == 0 {
        r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
    } else if pic_order_cnt_type == 1 {
        r.u(1)?; // delta_pic_order_always_zero_flag
        r.se()?; // offset_for_non_ref_pic
        r.se()?; // offset_for_top_to_bottom_field
        let n = r.ue()?;
        for _ in 0..n {
            r.se()?;
        }
    }
    r.ue()?; // max_num_ref_frames
    r.u(1)?; // gaps_in_frame_num_value_allowed_flag
    let pic_width_in_mbs_minus1 = r.ue()?;
    let pic_height_in_map_units_minus1 = r.ue()?;
    let frame_mbs_only_flag = r.u(1)?;
    if frame_mbs_only_flag == 0 {
        r.u(1)?; // mb_adaptive_frame_field_flag
    }
    r.u(1)?; // direct_8x8_inference_flag
    let (mut crop_l, mut crop_r, mut crop_t, mut crop_b) = (0u32, 0u32, 0u32, 0u32);
    if r.u(1)? == 1 {
        crop_l = r.ue()?;
        crop_r = r.ue()?;
        crop_t = r.ue()?;
        crop_b = r.ue()?;
    }

    let width_mbs = pic_width_in_mbs_minus1 + 1;
    let height_map = pic_height_in_map_units_minus1 + 1;
    let width = width_mbs * 16;
    let height = (2 - frame_mbs_only_flag) * height_map * 16;

    // Chroma subsampling for the crop units.
    let (sub_w, sub_h) = match chroma_format_idc {
        0 => (1, 1), // monochrome
        1 => (2, 2), // 4:2:0
        2 => (2, 1), // 4:2:2
        _ => (1, 1), // 4:4:4
    };
    let crop_unit_x = if chroma_format_idc == 0 { 1 } else { sub_w };
    let crop_unit_y = if chroma_format_idc == 0 {
        2 - frame_mbs_only_flag
    } else {
        sub_h * (2 - frame_mbs_only_flag)
    };
    let width = width.checked_sub(crop_unit_x * (crop_l + crop_r))?;
    let height = height.checked_sub(crop_unit_y * (crop_t + crop_b))?;
    Some((width, height))
}

/// Remove emulation-prevention bytes (`00 00 03` -> `00 00`) from an RBSP.
/// H.264 and H.265 share the byte pattern, so one routine serves both.
fn remove_emulation_prevention(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0u8;
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        if zeros >= 2 && b == 3 && i + 1 < data.len() && data[i + 1] <= 3 {
            // Skip the emulation_prevention_three_byte.
            zeros = 0;
            i += 1;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
        i += 1;
    }
    out
}

/// Minimal MSB-first bit reader over a byte slice. Every read is bounds
/// checked and returns `None` past the end, keeping the SPS parser total.
struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = self.data.get(self.bit_pos / 8)?;
            let bit = (byte >> (7 - (self.bit_pos % 8))) & 1;
            v = (v << 1) | u32::from(bit);
            self.bit_pos += 1;
        }
        Some(v)
    }

    /// Unsigned Exp-Golomb.
    fn ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while self.u(1)? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let rest = self.u(leading_zeros)?;
        Some((1u32 << leading_zeros) - 1 + rest)
    }

    /// Signed Exp-Golomb.
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        let sign = if k % 2 == 0 { -1i64 } else { 1i64 };
        Some((sign * ((k as i64 + 1) / 2)) as i32)
    }
}

// ===========================================================================
// ConcatSegmentMuxer — test fixture (stream/recording.md)
// ===========================================================================

/// Test fixture that emits Annex-B NALs back to back.
///
/// The output is not a valid container, so it declares an honest
/// `application/octet-stream` content type. Only used where the storage
/// round-trip / indexing logic is what matters, never in production.
#[derive(Debug, Clone, Default)]
pub struct ConcatSegmentMuxer;

impl ConcatSegmentMuxer {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl SegmentMuxer for ConcatSegmentMuxer {
    async fn init_segment(&self, params: &StreamParameters) -> Result<Bytes, StreamError> {
        // Init segment = SPS + PPS (+VPS) concatenated.
        let mut buf = Vec::with_capacity(
            estimate_size(&params.sps) + estimate_size(&params.pps) + estimate_size(&params.vps),
        );
        for nal in &params.vps {
            buf.extend_from_slice(nal);
        }
        for nal in &params.sps {
            buf.extend_from_slice(nal);
        }
        for nal in &params.pps {
            buf.extend_from_slice(nal);
        }
        Ok(Bytes::from(buf))
    }

    async fn build_segment(
        &self,
        _params: &StreamParameters,
        frames: &[MediaFrame],
        _duration: Duration,
    ) -> Result<Bytes, StreamError> {
        let total: usize = frames.iter().map(|f| f.payload.len()).sum();
        let mut buf = Vec::with_capacity(total);
        for frame in frames {
            buf.extend_from_slice(&frame.payload);
        }
        Ok(Bytes::from(buf))
    }

    fn content_type(&self) -> &'static str {
        "application/octet-stream"
    }

    fn name(&self) -> &'static str {
        "concat"
    }
}

fn estimate_size(nals: &[Bytes]) -> usize {
    nals.iter().map(|n| n.len()).sum()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::time::Duration;

    use jiff::Timestamp;

    use super::*;
    use crate::frame::{FrameKind, VideoCodec};

    fn frame_at(payload: &[u8], is_key: bool, pts_ms: u64, dts_ms: u64) -> MediaFrame {
        MediaFrame {
            payload: Bytes::copy_from_slice(payload),
            kind: FrameKind::Video(VideoCodec::H264),
            pts: Duration::from_millis(pts_ms),
            dts: Duration::from_millis(dts_ms),
            is_keyframe: is_key,
            received_at: Timestamp::now(),
        }
    }

    fn frame(payload: &[u8], is_key: bool) -> MediaFrame {
        frame_at(payload, is_key, 0, 0)
    }

    fn h264_params() -> StreamParameters {
        StreamParameters {
            video_codec: Some(VideoCodec::H264),
            // profile_idc=66, constraint=0xc0, level_idc=31 -> avc1.42c01f
            sps: vec![Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x1f, 0x8c, 0x8d, 0x40,
            ])],
            pps: vec![Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80,
            ])],
            vps: vec![],
            width: Some(1280),
            height: Some(720),
            framerate: Some(30.0),
            audio: None,
        }
    }

    /// Walk the top-level boxes of `data`, returning `(type, payload)` pairs.
    fn top_level_boxes(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 8 <= data.len() {
            let size =
                u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
            let ty = [data[i + 4], data[i + 5], data[i + 6], data[i + 7]];
            assert!(
                size >= 8 && i + size <= data.len(),
                "box {ty:?} size {size}"
            );
            out.push((ty, &data[i + 8..i + size]));
            i += size;
        }
        assert_eq!(i, data.len(), "boxes must tile the buffer exactly");
        out
    }

    // (a) Init segment parses as ftyp + moov; media segment as styp+moof+mdat.
    #[tokio::test]
    async fn init_segment_is_ftyp_then_moov() {
        let muxer = Mp4SegmentMuxer::new();
        let init = muxer.init_segment(&h264_params()).await.unwrap();
        let boxes = top_level_boxes(&init);
        assert_eq!(boxes[0].0, *b"ftyp");
        assert_eq!(boxes[1].0, *b"moov");
        assert_eq!(boxes.len(), 2);
        // moov contains a mvex (fragmented) and a trak.
        assert!(find_child(boxes[1].1, b"mvex").is_some());
        assert!(find_child(boxes[1].1, b"trak").is_some());
    }

    #[tokio::test]
    async fn media_segment_is_styp_moof_mdat() {
        let muxer = Mp4SegmentMuxer::new();
        let frames = [
            frame_at(&[0, 0, 0, 1, 0x65, 1, 2, 3], true, 0, 0),
            frame_at(&[0, 0, 0, 1, 0x41, 9, 9], false, 33, 33),
        ];
        let seg = muxer
            .build_segment(&h264_params(), &frames, Duration::from_millis(66))
            .await
            .unwrap();
        let boxes = top_level_boxes(&seg);
        assert_eq!(boxes[0].0, *b"styp");
        assert_eq!(boxes[1].0, *b"moof");
        assert_eq!(boxes[2].0, *b"mdat");
        // moof contains mfhd + traf(tfhd,tfdt,trun).
        let moof = boxes[1].1;
        assert!(find_child(moof, b"mfhd").is_some());
        let traf = find_child(moof, b"traf").unwrap();
        assert!(find_child(traf, b"tfhd").is_some());
        assert!(find_child(traf, b"tfdt").is_some());
        assert!(find_child(traf, b"trun").is_some());
    }

    // (b) Annex-B -> AVCC repackaging, multi-NAL AUs and 3-byte start codes.
    #[test]
    fn repackage_single_4byte_nal() {
        let out = annexb_to_avcc(&[0, 0, 0, 1, 0xAA, 0xBB, 0xCC]);
        assert_eq!(out, vec![0, 0, 0, 3, 0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn repackage_multi_nal_access_unit() {
        // Two NALs, second introduced by a 4-byte start code.
        let au = [
            0, 0, 0, 1, 0x67, 0x10, // NAL 1 (len 2)
            0, 0, 0, 1, 0x41, 0x20, 0x30, // NAL 2 (len 3)
        ];
        let out = annexb_to_avcc(&au);
        assert_eq!(
            out,
            vec![0, 0, 0, 2, 0x67, 0x10, 0, 0, 0, 3, 0x41, 0x20, 0x30]
        );
    }

    #[test]
    fn repackage_three_byte_start_codes() {
        let au = [
            0, 0, 1, 0x67, 0xAA, // NAL 1 (len 2), 3-byte start code
            0, 0, 1, 0x41, 0xBB, 0xCC, // NAL 2 (len 3)
        ];
        let out = annexb_to_avcc(&au);
        assert_eq!(
            out,
            vec![0, 0, 0, 2, 0x67, 0xAA, 0, 0, 0, 3, 0x41, 0xBB, 0xCC]
        );
    }

    #[test]
    fn repackage_garbage_without_start_code_is_one_nal() {
        // Total on garbage: no panic, wraps the whole payload as a NAL.
        let out = annexb_to_avcc(&[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(out, vec![0, 0, 0, 4, 0xDE, 0xAD, 0xBE, 0xEF]);
    }

    // (c) baseMediaDecodeTime progression across sequential segments.
    #[tokio::test]
    async fn base_media_decode_time_tracks_first_dts() {
        let muxer = Mp4SegmentMuxer::new();
        let params = h264_params();
        // Segment starting at dts=0 and one starting at dts=2s.
        let seg0 = muxer
            .build_segment(
                &params,
                &[frame_at(&[0, 0, 0, 1, 0x65, 1], true, 0, 0)],
                Duration::from_millis(33),
            )
            .await
            .unwrap();
        let seg1 = muxer
            .build_segment(
                &params,
                &[frame_at(&[0, 0, 0, 1, 0x65, 1], true, 2000, 2000)],
                Duration::from_millis(33),
            )
            .await
            .unwrap();
        assert_eq!(read_base_media_decode_time(&seg0), 0);
        // 2s at 90 kHz = 180000 ticks.
        assert_eq!(read_base_media_decode_time(&seg1), 180_000);
    }

    /// recording.md pins `tfdt.baseMediaDecodeTime` relative to the
    /// RECORDING's first frame. A parameter rollover starts a new recording on
    /// the same muxer (`init_segment` is called again, sequence restarts), but
    /// the stream dts keeps climbing — the new recording's first segment must
    /// still start at tfdt 0.
    #[tokio::test]
    async fn tfdt_rebases_to_zero_after_rollover() {
        let muxer = Mp4SegmentMuxer::new();
        let params = h264_params();
        let _ = muxer.init_segment(&params).await.unwrap();
        let seg0 = muxer
            .build_segment(
                &params,
                &[frame_at(&[0, 0, 0, 1, 0x65, 1], true, 0, 0)],
                Duration::from_millis(33),
            )
            .await
            .unwrap();
        let seg1 = muxer
            .build_segment(
                &params,
                &[frame_at(&[0, 0, 0, 1, 0x65, 1], true, 2000, 2000)],
                Duration::from_millis(33),
            )
            .await
            .unwrap();
        assert_eq!(read_base_media_decode_time(&seg0), 0);
        assert_eq!(read_base_media_decode_time(&seg1), 180_000);

        // Rollover: fresh init segment == new recording. dts continues at 10s.
        let _ = muxer.init_segment(&params).await.unwrap();
        let seg2 = muxer
            .build_segment(
                &params,
                &[frame_at(&[0, 0, 0, 1, 0x65, 1], true, 10_000, 10_000)],
                Duration::from_millis(33),
            )
            .await
            .unwrap();
        assert_eq!(
            read_base_media_decode_time(&seg2),
            0,
            "the new recording's first segment must rebase tfdt to 0"
        );
        // And subsequent segments are relative to the new origin.
        let seg3 = muxer
            .build_segment(
                &params,
                &[frame_at(&[0, 0, 0, 1, 0x65, 1], true, 12_000, 12_000)],
                Duration::from_millis(33),
            )
            .await
            .unwrap();
        assert_eq!(read_base_media_decode_time(&seg3), 180_000);
    }

    /// stream/recording.md pins the media segment as `styp + moof + mdat`;
    /// `styp` must not advertise the `msix` compatible brand, which promises
    /// a `sidx` box the muxer never writes.
    #[tokio::test]
    async fn styp_does_not_advertise_msix_without_sidx() {
        let muxer = Mp4SegmentMuxer::new();
        let seg = muxer
            .build_segment(
                &h264_params(),
                &[frame_at(&[0, 0, 0, 1, 0x65, 1], true, 0, 0)],
                Duration::from_millis(33),
            )
            .await
            .unwrap();
        let boxes = top_level_boxes(&seg);
        assert_eq!(boxes[0].0, *b"styp");
        // styp payload: major_brand(4) minor_version(4) compatible_brands...
        let styp = boxes[0].1;
        assert!(
            !styp.chunks(4).any(|b| b == b"msix"),
            "msix promises a sidx box that is never written"
        );
        assert!(
            !boxes.iter().any(|(t, _)| t == b"sidx"),
            "sanity: no sidx box is emitted"
        );
    }

    fn read_base_media_decode_time(seg: &[u8]) -> u64 {
        let boxes = top_level_boxes(seg);
        let moof = boxes.iter().find(|(t, _)| t == b"moof").unwrap().1;
        let traf = find_child(moof, b"traf").unwrap();
        let tfdt = find_child(traf, b"tfdt").unwrap();
        // FullBox header 4 bytes, version 1 => u64 baseMediaDecodeTime.
        u64::from_be_bytes([
            tfdt[4], tfdt[5], tfdt[6], tfdt[7], tfdt[8], tfdt[9], tfdt[10], tfdt[11],
        ])
    }

    // (d) CODECS string derivation from a known SPS.
    #[test]
    fn codec_string_from_known_sps() {
        // profile 66 (0x42) / compat 0xc0 / level 31 (0x1f) -> avc1.42c01f
        let sps = [0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x1f];
        assert_eq!(avc_codec_string(&sps).unwrap(), "avc1.42c01f");
    }

    #[test]
    fn codec_info_roundtrips_through_init_segment() {
        let params = h264_params();
        let info = codec_info_from_params(&params).unwrap();
        assert_eq!(info.codec, "avc1.42c01f");
        // The same info must be recoverable from the fMP4 init segment.
        let init = build_init_segment(&params).unwrap();
        let from_init = codec_info_from_init(&init).unwrap();
        assert_eq!(from_init.codec, "avc1.42c01f");
        assert_eq!(
            (from_init.width, from_init.height),
            (info.width, info.height)
        );
        assert!(info.bandwidth() >= 500_000);
    }

    /// The fMP4 16.16 fixed-point guards: an SDP-controlled audio sample
    /// rate >= 65536 (or a video dimension that large) used to wrap in
    /// `value << 16`, writing an init segment that lies to every player.
    /// The muxer now refuses with a typed error before writing any box.
    #[tokio::test]
    async fn init_segment_refuses_16_16_overflow() {
        let base = h264_params();

        // Audio sample rate out of range (96 kHz AAC).
        let mut params = base.clone();
        params.audio = Some(AudioParameters {
            codec: AudioCodec::Aac,
            sample_rate: 96_000,
            channels: 2,
            audio_specific_config: Bytes::from_static(&[0x12, 0x10]),
            frame_length: Some(1024),
            law: None,
        });
        let err = Mp4SegmentMuxer::new()
            .init_segment(&params)
            .await
            .unwrap_err(); // 96 kHz cannot be represented in the 16.16 field
        assert!(
            matches!(
                err,
                StreamError::UnrepresentableParameter {
                    field: "audio sample_rate",
                    value: 96_000,
                }
            ),
            "{err}"
        );

        // Video dimensions out of range (params-declared, bounded but cheap).
        let mut params = base.clone();
        params.width = Some(70_000);
        params.height = Some(100);
        let err = Mp4SegmentMuxer::new()
            .init_segment(&params)
            .await
            .unwrap_err(); // a 70000-wide tkhd would wrap
        assert!(
            matches!(
                err,
                StreamError::UnrepresentableParameter {
                    field: "video width",
                    value: 70_000,
                }
            ),
            "{err}"
        );

        // In-range parameters are untouched by the guard.
        let mut params = base;
        params.audio = Some(AudioParameters {
            codec: AudioCodec::Aac,
            sample_rate: 48_000,
            channels: 2,
            audio_specific_config: Bytes::from_static(&[0x11, 0x90]),
            frame_length: Some(1024),
            law: None,
        });
        assert!(Mp4SegmentMuxer::new().init_segment(&params).await.is_ok());
    }

    #[test]
    fn muxer_is_total_on_synthetic_fake_nals() {
        // The synthetic ingest emits a 4-byte SPS and "NAL"-tagged payloads
        // that will never decode. Muxing must still yield well-formed boxes.
        let params = StreamParameters {
            video_codec: Some(VideoCodec::H264),
            sps: vec![Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1f,
            ])],
            pps: vec![Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80,
            ])],
            vps: vec![],
            width: Some(640),
            height: Some(480),
            framerate: Some(30.0),
            audio: None,
        };
        let init = build_init_segment(&params).unwrap();
        let boxes = top_level_boxes(&init); // asserts exact tiling
        assert_eq!(boxes[0].0, *b"ftyp");
        // Falls back to params dimensions (640x480) since the fake SPS is
        // too short to parse.
        let info = codec_info_from_init(&init).unwrap();
        assert_eq!((info.width, info.height), (640, 480));

        let seg = build_media_segment(
            1,
            &[frame(b"\x00\x00\x00\x01NALgarbage", true)],
            Duration::from_millis(33),
            0,
            None,
            true,
        );
        let sboxes = top_level_boxes(&seg);
        assert_eq!(sboxes[0].0, *b"styp");
    }

    /// Parts must be **concatenable**: exactly one `styp` across the run,
    /// each part a self-contained fragment, and every access unit present
    /// once in order. That is what lets the recorder store a segment as the
    /// concatenation of its parts ([stream/hls.md] `EXT-X-PART`) — the
    /// byte-equality of *that* is asserted in `recorder.rs`, against the
    /// object actually written.
    ///
    /// Note the concatenation is deliberately **not** compared against a
    /// single-fragment `build_segment` over the same frames: that form
    /// carries one `moof` where the part run carries several, so it is a
    /// different (equally valid) encoding of the same media, not the same
    /// bytes.
    #[tokio::test]
    async fn parts_concatenate_into_one_well_formed_segment() {
        let params = h264_params();
        let frames = [
            frame_at(&[0, 0, 0, 1, 0x65, 1, 2], true, 0, 0),
            frame_at(&[0, 0, 0, 1, 0x41, 3], false, 33, 33),
            frame_at(&[0, 0, 0, 1, 0x41, 4], false, 66, 66),
            frame_at(&[0, 0, 0, 1, 0x41, 5], false, 99, 99),
        ];

        let whole_muxer = Mp4SegmentMuxer::new();
        whole_muxer.init_segment(&params).await.unwrap();
        let whole = whole_muxer
            .build_segment(&params, &frames, Duration::from_millis(132))
            .await
            .unwrap();

        let part_muxer = Mp4SegmentMuxer::new();
        part_muxer.init_segment(&params).await.unwrap();
        let first = part_muxer
            .build_part(&params, &frames[..2], Duration::from_millis(66), true)
            .await
            .unwrap();
        let second = part_muxer
            .build_part(&params, &frames[2..], Duration::from_millis(66), false)
            .await
            .unwrap();

        // Structure: the segment opens with exactly one styp, and the
        // continuation part opens with none.
        assert_eq!(top_level_boxes(&first)[0].0, *b"styp");
        assert_eq!(
            top_level_boxes(&second)[0].0,
            *b"moof",
            "a continuation part must not re-open the segment"
        );

        let concatenated: Vec<u8> = first.iter().chain(second.iter()).copied().collect();
        let boxes = top_level_boxes(&concatenated);
        let kinds: Vec<[u8; 4]> = boxes.iter().map(|b| b.0).collect();
        assert_eq!(
            kinds,
            vec![*b"styp", *b"moof", *b"mdat", *b"moof", *b"mdat"],
            "two parts concatenate into one styp and two fragments"
        );

        // Every sample the single-fragment segment carried is present, in
        // order, across the concatenation.
        for f in &frames {
            let payload: &[u8] = &f.payload[4..];
            assert!(
                concatenated.windows(payload.len()).any(|w| w == payload),
                "sample bytes must survive the split"
            );
        }
        // The single-fragment form is a different encoding of the same
        // media, not the same bytes — one `moof` instead of several.
        assert!(!whole.is_empty());
        assert!(
            concatenated.len() > whole.len(),
            "each continuation part adds its own moof header"
        );
    }

    /// One part per segment must reproduce the pre-LL-HLS fragment
    /// numbering exactly — `mfhd.sequence_number == recorder_seq + 1` — so
    /// the renegotiated pin ([stream/recording.md] "Media segment") is a
    /// generalization rather than a change for the common case.
    #[tokio::test]
    async fn a_single_part_segment_keeps_the_original_fragment_numbering() {
        let params = h264_params();
        let frames = [frame_at(&[0, 0, 0, 1, 0x65, 1], true, 0, 0)];
        let muxer = Mp4SegmentMuxer::new();
        muxer.init_segment(&params).await.unwrap();
        for expected in 1..=3u32 {
            let seg = muxer
                .build_segment(&params, &frames, Duration::from_millis(33))
                .await
                .unwrap();
            assert_eq!(mfhd_sequence(&seg), expected);
        }
    }

    /// Read `mfhd.sequence_number` out of the first `moof`. The `mfhd` body
    /// is a 4-byte version/flags word followed by the sequence number.
    fn mfhd_sequence(fragment: &[u8]) -> u32 {
        let (_, moof) = top_level_boxes(fragment)
            .into_iter()
            .find(|b| b.0 == *b"moof")
            .expect("fragment carries a moof");
        let (_, mfhd) = child_boxes(moof)
            .into_iter()
            .find(|b| b.0 == *b"mfhd")
            .expect("moof carries an mfhd");
        u32::from_be_bytes(mfhd[4..8].try_into().expect("4 bytes"))
    }

    #[test]
    fn trun_data_offset_points_at_mdat_payload() {
        let seg = build_media_segment(
            5,
            &[
                frame_at(&[0, 0, 0, 1, 0x65, 1, 2], true, 0, 0),
                frame_at(&[0, 0, 0, 1, 0x41, 3], false, 33, 33),
            ],
            Duration::from_millis(66),
            0,
            None,
            true,
        );
        let boxes = top_level_boxes(&seg);
        // moof starts after styp; data_offset is relative to moof start.
        let styp_len = 8 + boxes[0].1.len();
        let moof_len = 8 + boxes[1].1.len();
        let moof = boxes[1].1;
        let traf = find_child(moof, b"traf").unwrap();
        let trun = find_child(traf, b"trun").unwrap();
        // trun payload: version/flags(4) sample_count(4) data_offset(4)...
        let data_offset = i32::from_be_bytes([trun[8], trun[9], trun[10], trun[11]]);
        // data_offset points past the moof + mdat header (8 bytes).
        assert_eq!(data_offset as usize, moof_len + 8);
        // Sanity: the mdat payload really begins there (relative to moof).
        // First sample: NAL 0x65,1,2 -> AVCC length prefix 3 then 0x65.
        let mdat_abs = styp_len + moof_len + 8;
        assert_eq!(&seg[mdat_abs..mdat_abs + 5], &[0, 0, 0, 3, 0x65]);
    }

    // ConcatSegmentMuxer fixture behavior.
    #[tokio::test]
    async fn concat_is_honest_octet_stream() {
        let muxer = ConcatSegmentMuxer;
        assert_eq!(muxer.content_type(), "application/octet-stream");
        assert_eq!(muxer.name(), "concat");
    }

    #[tokio::test]
    async fn concat_build_segment_concatenates_frames() {
        let muxer = ConcatSegmentMuxer;
        let params = StreamParameters::default();
        let frames = [frame(&[10, 20], true), frame(&[30, 40, 50], false)];
        let seg = muxer
            .build_segment(&params, &frames, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(seg.as_ref(), &[10, 20, 30, 40, 50]);
    }

    // ---- H.264 byte-identity regression (S61) ----
    //
    // Golden bytes generated from the muxer BEFORE the H.265 dispatch was
    // introduced (commit 66988d2, the S60 integration branch): the H.264
    // path must remain byte-identical forever. Inputs mirror the ffprobe
    // integration fixture: the genuine 640x480 SPS/PPS, one keyframe AU
    // (SPS+PPS+IDR) at 0 ms, one inter AU at 33 ms, and a second segment at
    // 2000 ms exercising the tfdt rebase.
    const GOLDEN_H264_INIT: &str = "000000246674797069736f6d0000020069736f6d69736f3569736f36617663316d703431000002776d6f6f760000006c6d766864000000000000000000000000000003e8000000000001000001000000000000000000000000010000000000000000000000000000000100000000000000000000000000004000000000000000000000000000000000000000000000000000000000000002000001db7472616b0000005c746b6864000000070000000000000000000000010000000000000000000000000000000000000000000000000001000000000000000000000000000000010000000000000000000000000000400000000280000001e00000000001776d646961000000206d64686400000000000000000000000000015f900000000055c400000000002d68646c72000000000000000076696465000000000000000000000000566964656f48616e646c657200000001226d696e6600000014766d68640000000100000000000000000000002464696e660000001c6472656600000000000000010000000c75726c2000000001000000e27374626c000000967374736400000000000000010000008661766331000000000000000100000000000000000000000000000000028001e0004800000048000000000000000100000000000000000000000000000000000000000000000000000000000000000018ffff00000030617663430142c01fffe100186742c01fd900a03db0110000030001000003003c0f18324801000568cb83cb200000001073747473000000000000000000000010737473630000000000000000000000147374737a000000000000000000000000000000107374636f0000000000000000000000286d7665780000002074726578000000000000000100000001000000000000000000000000";
    const GOLDEN_H264_SEG0: &str = "00000014737479706d736468000000006d736468000000786d6f6f66000000106d66686400000000000000010000006074726166000000107466686400020000000000010000001474666474010000000000000000000000000000347472756e01000f01000000020000008000000b9a0000002e020000000000000000000b9a0000000801010000000000000000003e6d646174000000186742c01fd900a03db0110000030001000003003c0f1832480000000568cb83cb2000000005658884001000000004419a0020";
    const GOLDEN_H264_SEG1: &str = "00000014737479706d736468000000006d736468000000786d6f6f66000000106d6668640000000000000002000000607472616600000010746668640002000000000001000000147466647401000000000000000002bf20000000347472756e01000f01000000020000008000000b9a0000002e020000000000000000000b9a0000000801010000000000000000003e6d646174000000186742c01fd900a03db0110000030001000003003c0f1832480000000568cb83cb2000000005658884001000000004419a0020";

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[tokio::test]
    async fn h264_output_is_byte_identical_to_pre_hevc_golden() {
        // The exact fixture the goldens were generated from.
        const SPS: &[u8] = &[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x1f, 0xd9, 0x00, 0xa0, 0x3d, 0xb0, 0x11,
            0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x0f, 0x18, 0x32, 0x48,
        ];
        const PPS: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x68, 0xcb, 0x83, 0xcb, 0x20];
        let params = StreamParameters {
            video_codec: Some(VideoCodec::H264),
            sps: vec![Bytes::copy_from_slice(SPS)],
            pps: vec![Bytes::copy_from_slice(PPS)],
            vps: vec![],
            width: Some(640),
            height: Some(480),
            framerate: Some(30.0),
            audio: None,
        };
        let muxer = Mp4SegmentMuxer::new();
        let init = muxer.init_segment(&params).await.unwrap();
        assert_eq!(hex(&init), GOLDEN_H264_INIT, "init segment drifted");

        let mut idr = Vec::new();
        idr.extend_from_slice(SPS);
        idr.extend_from_slice(PPS);
        idr.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x10]);
        let inter = [0, 0, 0, 1, 0x41, 0x9a, 0x00, 0x20];
        let seg0 = muxer
            .build_segment(
                &params,
                &[frame_at(&idr, true, 0, 0), frame_at(&inter, false, 33, 33)],
                Duration::from_millis(66),
            )
            .await
            .unwrap();
        assert_eq!(hex(&seg0), GOLDEN_H264_SEG0, "media segment drifted");
        let seg1 = muxer
            .build_segment(
                &params,
                &[
                    frame_at(&idr, true, 2000, 2000),
                    frame_at(&inter, false, 2033, 2033),
                ],
                Duration::from_millis(66),
            )
            .await
            .unwrap();
        assert_eq!(hex(&seg1), GOLDEN_H264_SEG1, "second segment drifted");
    }

    #[tokio::test]
    async fn unknown_codec_takes_the_h264_path_byte_identically() {
        // video_codec: None (e.g. a partially-populated synthetic stream)
        // must not select the HEVC path.
        let mut params = h264_params();
        params.video_codec = None;
        let with_codec = Mp4SegmentMuxer::new()
            .init_segment(&h264_params())
            .await
            .unwrap();
        let without = Mp4SegmentMuxer::new().init_segment(&params).await.unwrap();
        assert_eq!(with_codec, without);
    }

    // ---- H.265 (S61) ----

    fn annexb(nal: &[u8]) -> Bytes {
        let mut out = Vec::with_capacity(nal.len() + 4);
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        Bytes::from(out)
    }

    fn h265_params() -> StreamParameters {
        use crate::test_helpers::h265 as ps;
        StreamParameters {
            video_codec: Some(VideoCodec::H265),
            sps: vec![annexb(&ps::SPS)],
            pps: vec![annexb(&ps::PPS)],
            vps: vec![annexb(&ps::VPS)],
            // Left unset so the muxer must derive 320x240 from the SPS.
            width: None,
            height: None,
            framerate: Some(30.0),
            audio: None,
        }
    }

    fn h265_frame(payload: &[u8], is_key: bool, ms: u64) -> MediaFrame {
        MediaFrame {
            payload: Bytes::copy_from_slice(payload),
            kind: FrameKind::Video(VideoCodec::H265),
            pts: Duration::from_millis(ms),
            dts: Duration::from_millis(ms),
            is_keyframe: is_key,
            received_at: Timestamp::now(),
        }
    }

    #[test]
    fn hevc_init_carries_hvc1_with_structured_hvcc() {
        use crate::test_helpers::h265 as ps;
        let init = build_init_segment(&h265_params()).unwrap();
        let boxes = top_level_boxes(&init); // asserts exact tiling
        assert_eq!(boxes[0].0, *b"ftyp");
        // No avc1 brand on the HEVC path.
        assert!(!boxes[0].1.chunks(4).any(|b| b == b"avc1"));
        assert_eq!(boxes[1].0, *b"moov");

        let entries = stsd_entries(&init).unwrap();
        assert!(find_child(entries, b"avc1").is_none());
        let hvc1 = find_child(entries, b"hvc1").unwrap();
        // Sample-entry dimensions derived from the SPS (320x240).
        assert_eq!(u16::from_be_bytes([hvc1[24], hvc1[25]]), 320);
        assert_eq!(u16::from_be_bytes([hvc1[26], hvc1[27]]), 240);
        let hvcc = find_child(&hvc1[78..], b"hvcC").unwrap();

        // HEVCDecoderConfigurationRecord layout (ISO 14496-15 §8.3.3.1).
        assert_eq!(hvcc[0], 1, "configurationVersion");
        assert_eq!(hvcc[1], 0x01, "space 0, main tier, profile_idc 1");
        assert_eq!(&hvcc[2..6], &[0x60, 0, 0, 0], "compatibility flags");
        assert_eq!(&hvcc[6..12], &[0x90, 0, 0, 0, 0, 0], "constraint flags");
        assert_eq!(hvcc[12], 60, "general_level_idc");
        assert_eq!(hvcc[16] & 0x03, 1, "chroma_format_idc 4:2:0");
        assert_eq!(hvcc[21] & 0x03, 3, "lengthSizeMinusOne = 3");
        assert_eq!(hvcc[22], 3, "numOfArrays");
        // Array 1: VPS (type 32), completeness set, 1 NAL of the right size.
        let mut i = 23;
        for (expect_type, expect_nal) in
            [(32u8, &ps::VPS[..]), (33, &ps::SPS[..]), (34, &ps::PPS[..])]
        {
            assert_eq!(hvcc[i] & 0x3f, expect_type);
            assert_eq!(hvcc[i] & 0x80, 0x80, "array_completeness (hvc1, D10)");
            assert_eq!(u16::from_be_bytes([hvcc[i + 1], hvcc[i + 2]]), 1);
            let len = u16::from_be_bytes([hvcc[i + 3], hvcc[i + 4]]) as usize;
            assert_eq!(&hvcc[i + 5..i + 5 + len], expect_nal, "NAL bytes verbatim");
            i += 5 + len;
        }
        assert_eq!(i, hvcc.len(), "arrays tile the record exactly");
    }

    #[test]
    fn hevc_codec_info_roundtrips_through_init_segment() {
        let params = h265_params();
        let info = codec_info_from_params(&params).unwrap();
        assert_eq!(info.codec, "hvc1.1.6.L60.90");
        assert_eq!((info.width, info.height), (320, 240));

        let init = build_init_segment(&params).unwrap();
        assert_eq!(init_video_codec(&init), Some(VideoCodec::H265));
        let from_init = codec_info_from_init(&init).unwrap();
        assert_eq!(from_init.codec, "hvc1.1.6.L60.90");
        assert_eq!((from_init.width, from_init.height), (320, 240));
        // The bandwidth rule is NOT halved for HEVC (stream/hls.md): floored
        // resolution-based estimate.
        assert_eq!(from_init.bandwidth(), 500_000);
    }

    #[test]
    fn hevc_unparsable_sps_yields_no_codec_info_but_hvc1_entry() {
        // Garbage SPS: the init still carries an hvc1 entry (so HLS can pick
        // the pinned HEVC fallback constant) but no codec string is derived —
        // "hvc1.0.0.L0" would be a lie (stream/hls.md D7).
        let params = StreamParameters {
            video_codec: Some(VideoCodec::H265),
            sps: vec![annexb(&[0x42, 0x01])],
            pps: vec![annexb(&crate::test_helpers::h265::PPS)],
            vps: vec![annexb(&crate::test_helpers::h265::VPS)],
            width: Some(640),
            height: Some(360),
            framerate: None,
            audio: None,
        };
        let init = build_init_segment(&params).unwrap();
        top_level_boxes(&init); // still well-formed boxes
        assert_eq!(init_video_codec(&init), Some(VideoCodec::H265));
        assert_eq!(codec_info_from_init(&init), None);
    }

    #[test]
    fn hevc_mdat_drops_parameter_sets_and_aud_keeps_slices() {
        use crate::test_helpers::h265 as ps;
        // Access unit: AUD + VPS + SPS + PPS + prefix SEI + IDR head. Only
        // the SEI and the slice may reach mdat (recording.md D10); their
        // bytes are untouched.
        let mut au = Vec::new();
        for nal in [
            &[0x46, 0x01, 0x50][..], // AUD (type 35)
            &ps::VPS[..],
            &ps::SPS[..],
            &ps::PPS[..],
            &[0x4e, 0x01, 0xaa, 0x80][..], // prefix SEI (type 39)
            &ps::IDR_HEAD[..],
        ] {
            au.extend_from_slice(&[0, 0, 0, 1]);
            au.extend_from_slice(nal);
        }
        let out = annexb_to_hvcc(&au);
        let mut expected = Vec::new();
        expected.extend_from_slice(&4u32.to_be_bytes());
        expected.extend_from_slice(&[0x4e, 0x01, 0xaa, 0x80]);
        expected.extend_from_slice(&(ps::IDR_HEAD.len() as u32).to_be_bytes());
        expected.extend_from_slice(&ps::IDR_HEAD);
        assert_eq!(out, expected);

        // The same AU through the H.264 conversion keeps every NAL — the
        // filter is H.265-only.
        let unfiltered = annexb_to_avcc(&au);
        assert!(unfiltered.len() > out.len());
    }

    #[tokio::test]
    async fn hevc_media_segment_is_wellformed_and_filtered() {
        use crate::test_helpers::h265 as ps;
        let muxer = Mp4SegmentMuxer::new();
        let params = h265_params();
        let _ = muxer.init_segment(&params).await.unwrap();
        let mut idr_au = Vec::new();
        for nal in [&ps::VPS[..], &ps::SPS[..], &ps::PPS[..], &ps::IDR_HEAD[..]] {
            idr_au.extend_from_slice(&[0, 0, 0, 1]);
            idr_au.extend_from_slice(nal);
        }
        let seg = muxer
            .build_segment(
                &params,
                &[h265_frame(&idr_au, true, 0)],
                Duration::from_millis(33),
            )
            .await
            .unwrap();
        let boxes = top_level_boxes(&seg);
        assert_eq!(boxes[0].0, *b"styp");
        assert_eq!(boxes[1].0, *b"moof");
        assert_eq!(boxes[2].0, *b"mdat");
        // mdat: exactly the length-prefixed IDR head, parameter sets gone.
        let mut expected = Vec::new();
        expected.extend_from_slice(&(ps::IDR_HEAD.len() as u32).to_be_bytes());
        expected.extend_from_slice(&ps::IDR_HEAD);
        assert_eq!(boxes[2].1, &expected[..]);
    }

    // ---- Audio track (S67) ----

    use crate::frame::{AudioCodec, AudioParameters, PcmLaw};

    fn aac_audio_params() -> AudioParameters {
        AudioParameters {
            codec: AudioCodec::Aac,
            sample_rate: 48_000,
            channels: 1,
            // AAC-LC, 48 kHz, mono.
            audio_specific_config: Bytes::from_static(&[0x11, 0x88]),
            frame_length: Some(1024),
            law: None,
        }
    }

    fn audio_frame(payload: &[u8], ms: u64) -> MediaFrame {
        MediaFrame {
            payload: Bytes::copy_from_slice(payload),
            kind: FrameKind::Audio(AudioCodec::Aac),
            pts: Duration::from_millis(ms),
            dts: Duration::from_millis(ms),
            is_keyframe: false,
            received_at: Timestamp::now(),
        }
    }

    /// Walk the child boxes of a payload, returning every `(type, payload)`.
    fn child_boxes(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
        top_level_boxes(data)
    }

    #[tokio::test]
    async fn audio_init_carries_second_trak_with_mp4a_esds() {
        let mut params = h264_params();
        params.audio = Some(aac_audio_params());
        let init = Mp4SegmentMuxer::new().init_segment(&params).await.unwrap();
        let boxes = top_level_boxes(&init); // asserts exact tiling
        let moov = boxes[1].1;
        let traks: Vec<&[u8]> = child_boxes(moov)
            .into_iter()
            .filter(|(t, _)| t == b"trak")
            .map(|(_, p)| p)
            .collect();
        assert_eq!(traks.len(), 2, "video trak + audio trak");

        // mvhd next_track_ID = 3 (payload offset 92: after version/flags,
        // times, timescale, duration, rate, volume, reserved, matrix,
        // pre_defined).
        let mvhd = find_child(moov, b"mvhd").unwrap();
        assert_eq!(&mvhd[mvhd.len() - 4..], &3u32.to_be_bytes());

        // The audio trak: mdhd timescale is the sample rate, hdlr 'soun',
        // stsd carries an mp4a entry embedding the esds with the ASC.
        let mdia = find_child(traks[1], b"mdia").unwrap();
        let mdhd = find_child(mdia, b"mdhd").unwrap();
        assert_eq!(&mdhd[12..16], &48_000u32.to_be_bytes(), "audio timescale");
        let hdlr = find_child(mdia, b"hdlr").unwrap();
        assert_eq!(&hdlr[8..12], b"soun");
        let minf = find_child(mdia, b"minf").unwrap();
        assert!(find_child(minf, b"smhd").is_some());
        let stbl = find_child(minf, b"stbl").unwrap();
        let stsd = find_child(stbl, b"stsd").unwrap();
        let mp4a = find_child(&stsd[8..], b"mp4a").unwrap();
        // AudioSampleEntry: channelcount at offset 16, samplerate 16.16 at 24.
        assert_eq!(u16::from_be_bytes([mp4a[16], mp4a[17]]), 1);
        assert_eq!(
            u32::from_be_bytes([mp4a[24], mp4a[25], mp4a[26], mp4a[27]]),
            48_000 << 16
        );
        let esds = find_child(&mp4a[28..], b"esds").unwrap();
        // The ASC bytes must appear verbatim inside the esds.
        assert!(
            esds.windows(2).any(|w| w == [0x11, 0x88]),
            "esds must carry the AudioSpecificConfig verbatim"
        );
        // ObjectTypeIndication 0x40 right after the DecoderConfig tag+len.
        let otipos = esds.iter().position(|&b| b == 0x04).unwrap();
        assert_eq!(esds[otipos + 2], 0x40);

        // mvex declares both tracks fragmented.
        let mvex = find_child(moov, b"mvex").unwrap();
        let trexes: Vec<&[u8]> = child_boxes(mvex)
            .into_iter()
            .filter(|(t, _)| t == b"trex")
            .map(|(_, p)| p)
            .collect();
        assert_eq!(trexes.len(), 2);
        assert_eq!(&trexes[0][4..8], &1u32.to_be_bytes());
        assert_eq!(&trexes[1][4..8], &2u32.to_be_bytes());
    }

    #[tokio::test]
    async fn audio_init_without_audio_is_byte_identical() {
        // The audio-free path must not change at all (the golden test pins
        // the exact bytes; this pins the equivalence explicitly).
        let with_none = Mp4SegmentMuxer::new()
            .init_segment(&h264_params())
            .await
            .unwrap();
        let mut params = h264_params();
        params.audio = None;
        let again = Mp4SegmentMuxer::new().init_segment(&params).await.unwrap();
        assert_eq!(with_none, again);
        // And exactly one trak/trex.
        let boxes = top_level_boxes(&with_none);
        let traks = child_boxes(boxes[1].1)
            .into_iter()
            .filter(|(t, _)| t == b"trak")
            .count();
        assert_eq!(traks, 1);
    }

    #[test]
    fn opus_and_g711_sample_entries() {
        let mut opus = aac_audio_params();
        opus.codec = AudioCodec::Opus;
        opus.audio_specific_config = Bytes::new();
        opus.frame_length = None;
        let mut buf = Vec::new();
        write_audio_sample_entry(&mut buf, &opus);
        let entry = child_boxes(&buf);
        assert_eq!(entry[0].0, *b"Opus");
        let dops = find_child(&entry[0].1[28..], b"dOps").unwrap();
        assert_eq!(dops[0], 0, "dOps version");
        assert_eq!(dops[1], 1, "OutputChannelCount");
        assert_eq!(&dops[4..8], &48_000u32.to_be_bytes(), "InputSampleRate");

        for (law, fourcc) in [(PcmLaw::Ulaw, b"ulaw"), (PcmLaw::Alaw, b"alaw")] {
            let pcm = AudioParameters {
                codec: AudioCodec::Pcm,
                sample_rate: 8_000,
                channels: 1,
                audio_specific_config: Bytes::new(),
                frame_length: None,
                law: Some(law),
            };
            let mut buf = Vec::new();
            write_audio_sample_entry(&mut buf, &pcm);
            let entry = child_boxes(&buf);
            assert_eq!(&entry[0].0, fourcc);
            // 8-bit legacy sample_size for G.711.
            assert_eq!(u16::from_be_bytes([entry[0].1[18], entry[0].1[19]]), 8);
        }
    }

    #[tokio::test]
    async fn media_segment_interleaves_audio_traf_and_mdat_run() {
        let mut params = h264_params();
        params.audio = Some(aac_audio_params());
        let muxer = Mp4SegmentMuxer::new();
        let _ = muxer.init_segment(&params).await.unwrap();

        let video0 = frame_at(&[0, 0, 0, 1, 0x65, 1, 2, 3], true, 0, 0);
        let video1 = frame_at(&[0, 0, 0, 1, 0x41, 9], false, 33, 33);
        let a0 = audio_frame(&[0xAA, 0xAB], 0);
        let a1 = audio_frame(&[0xBB], 21);
        let frames = [video0, video1, a0, a1];
        let seg = muxer
            .build_segment(&params, &frames, Duration::from_millis(66))
            .await
            .unwrap();
        let boxes = top_level_boxes(&seg);
        let moof = boxes[1].1;
        let trafs: Vec<&[u8]> = child_boxes(moof)
            .into_iter()
            .filter(|(t, _)| t == b"traf")
            .map(|(_, p)| p)
            .collect();
        assert_eq!(trafs.len(), 2, "video traf + audio traf");

        // Audio traf: track 2, trun with 2 samples carrying duration+size.
        let tfhd = find_child(trafs[1], b"tfhd").unwrap();
        assert_eq!(&tfhd[4..8], &2u32.to_be_bytes());
        let trun = find_child(trafs[1], b"trun").unwrap();
        assert_eq!(u32::from_be_bytes([trun[4], trun[5], trun[6], trun[7]]), 2);
        // sample 0: duration = dts delta 21ms at 48kHz = 1008 ticks, size 2.
        let s0_dur = u32::from_be_bytes([trun[12], trun[13], trun[14], trun[15]]);
        let s0_size = u32::from_be_bytes([trun[16], trun[17], trun[18], trun[19]]);
        assert_eq!(s0_dur, 1008);
        assert_eq!(s0_size, 2);
        // sample 1 (last): nominal AAC frame length.
        let s1_dur = u32::from_be_bytes([trun[20], trun[21], trun[22], trun[23]]);
        assert_eq!(s1_dur, 1024);

        // mdat: video run first, audio payloads verbatim after it.
        let mdat = boxes[2].1;
        assert!(
            mdat.ends_with(&[0xAA, 0xAB, 0xBB]),
            "audio bytes passthrough"
        );

        // The audio trun's data_offset points at the audio run.
        let audio_offset = i32::from_be_bytes([trun[8], trun[9], trun[10], trun[11]]) as usize;
        let styp_len = 8 + boxes[0].1.len();
        let audio_abs = styp_len + audio_offset;
        assert_eq!(&seg[audio_abs..audio_abs + 3], &[0xAA, 0xAB, 0xBB]);
    }

    #[tokio::test]
    async fn audio_tfdt_shares_the_video_origin() {
        let mut params = h264_params();
        params.audio = Some(aac_audio_params());
        let muxer = Mp4SegmentMuxer::new();
        let _ = muxer.init_segment(&params).await.unwrap();
        // First segment establishes the recording origin at dts 0.
        let _ = muxer
            .build_segment(
                &params,
                &[frame_at(&[0, 0, 0, 1, 0x65, 1], true, 0, 0)],
                Duration::from_millis(33),
            )
            .await
            .unwrap();
        // Second segment at 2 s with an audio frame at 2 s: the audio tfdt
        // is 2 s in the AUDIO timescale (96000 ticks at 48 kHz).
        let seg = muxer
            .build_segment(
                &params,
                &[
                    frame_at(&[0, 0, 0, 1, 0x65, 1], true, 2000, 2000),
                    audio_frame(&[0x01], 2000),
                ],
                Duration::from_millis(33),
            )
            .await
            .unwrap();
        let boxes = top_level_boxes(&seg);
        let trafs: Vec<&[u8]> = child_boxes(boxes[1].1)
            .into_iter()
            .filter(|(t, _)| t == b"traf")
            .map(|(_, p)| p)
            .collect();
        let video_tfdt = find_child(trafs[0], b"tfdt").unwrap();
        let audio_tfdt = find_child(trafs[1], b"tfdt").unwrap();
        let read_u64 =
            |b: &[u8]| u64::from_be_bytes([b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11]]);
        assert_eq!(read_u64(video_tfdt), 180_000, "2 s at 90 kHz");
        assert_eq!(read_u64(audio_tfdt), 96_000, "2 s at 48 kHz");
    }

    #[tokio::test]
    async fn segment_without_audio_frames_has_single_traf() {
        // Audio declared in the session but a batch with no audio frames:
        // no empty traf is emitted.
        let mut params = h264_params();
        params.audio = Some(aac_audio_params());
        let muxer = Mp4SegmentMuxer::new();
        let _ = muxer.init_segment(&params).await.unwrap();
        let seg = muxer
            .build_segment(
                &params,
                &[frame_at(&[0, 0, 0, 1, 0x65, 1], true, 0, 0)],
                Duration::from_millis(33),
            )
            .await
            .unwrap();
        let boxes = top_level_boxes(&seg);
        let trafs = child_boxes(boxes[1].1)
            .into_iter()
            .filter(|(t, _)| t == b"traf")
            .count();
        assert_eq!(trafs, 1);
    }

    #[test]
    fn sps_dimension_parse_basic() {
        // A real 1280x720 baseline SPS (from a common test stream). The
        // parse must succeed and recover the exact dimensions — an
        // `if let Some` wrapper would pass vacuously on a parser regression.
        let sps = [
            0x67, 0x42, 0xc0, 0x1f, 0xd9, 0x00, 0x50, 0x05, 0xbb, 0x01, 0x6c, 0x80, 0x00, 0x00,
            0x03, 0x00, 0x80, 0x00, 0x00, 0x1e, 0x07, 0x8c, 0x18, 0xcb,
        ];
        assert_eq!(parse_sps_dimensions(&sps), Some((1280, 720)));
    }
}
