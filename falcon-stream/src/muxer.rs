//! Segment muxer trait + implementations.
//!
//! A muxer turns a sequence of Annex-B framed access units into the bytes
//! that go to storage and to the HLS server.
//!
//! - [`Mp4SegmentMuxer`] is the production implementation: it emits valid
//!   fragmented ISO-BMFF (fMP4) in-process — no `ffmpeg`, no external
//!   process, no transcoding (see stream/recording.md D3). The init
//!   segment is `ftyp + moov` with an `avcC` built from the stream's
//!   SPS/PPS; each media segment is `styp + moof + mdat` with the
//!   Annex-B access units repackaged as 4-byte length-prefixed AVCC NALs.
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
use crate::frame::{MediaFrame, StreamParameters};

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
/// The single video track's id.
const TRACK_ID: u32 = 1;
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
}

/// Sentinel for [`Mp4SegmentMuxer::base_dts`]: no frame seen since the last
/// (re)initialization. A real 90 kHz tick value can never reach `u64::MAX`.
const UNSET_BASE_DTS: u64 = u64::MAX;

impl Default for Mp4SegmentMuxer {
    fn default() -> Self {
        Self {
            next_sequence: Arc::new(AtomicU32::new(0)),
            base_dts: Arc::new(AtomicU64::new(UNSET_BASE_DTS)),
        }
    }
}

impl Mp4SegmentMuxer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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
        Ok(Bytes::from(build_init_segment(params)))
    }

    async fn build_segment(
        &self,
        _params: &StreamParameters,
        frames: &[MediaFrame],
        duration: Duration,
    ) -> Result<Bytes, StreamError> {
        // recorder_seq starts at 0; mfhd is 1-based (recorder_seq + 1).
        let sequence = self.next_sequence.fetch_add(1, Ordering::SeqCst) + 1;
        // Rebase tfdt onto the recording's first frame: the first dts seen
        // after (re)initialization becomes the origin.
        let first_dts = frames.first().map(|f| ticks_90k(f.dts)).unwrap_or(0);
        let origin = match self.base_dts.compare_exchange(
            UNSET_BASE_DTS,
            first_dts,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => first_dts,
            Err(existing) => existing,
        };
        let base_media_decode_time = first_dts.saturating_sub(origin);
        Ok(Bytes::from(build_media_segment(
            sequence,
            frames,
            duration,
            base_media_decode_time,
        )))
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

fn build_init_segment(params: &StreamParameters) -> Vec<u8> {
    let mut buf = Vec::with_capacity(1024);
    write_ftyp(&mut buf);

    let sps: Vec<&[u8]> = params.sps.iter().map(|n| strip_start_code(n)).collect();
    let pps: Vec<&[u8]> = params.pps.iter().map(|n| strip_start_code(n)).collect();
    let (width, height) = track_dimensions(params, &sps);

    write_moov(&mut buf, &sps, &pps, width, height);
    buf
}

fn write_ftyp(buf: &mut Vec<u8>) {
    let start = open_box(buf, b"ftyp");
    buf.extend_from_slice(b"isom"); // major_brand
    buf.extend_from_slice(&512u32.to_be_bytes()); // minor_version
    for brand in [b"isom", b"iso5", b"iso6", b"avc1", b"mp41"] {
        buf.extend_from_slice(brand);
    }
    close_box(buf, start);
}

fn write_moov(buf: &mut Vec<u8>, sps: &[&[u8]], pps: &[&[u8]], width: u32, height: u32) {
    let start = open_box(buf, b"moov");
    write_mvhd(buf);
    write_trak(buf, sps, pps, width, height);
    write_mvex(buf);
    close_box(buf, start);
}

fn write_mvhd(buf: &mut Vec<u8>) {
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
    buf.extend_from_slice(&2u32.to_be_bytes()); // next_track_ID
    close_box(buf, start);
}

fn write_trak(buf: &mut Vec<u8>, sps: &[&[u8]], pps: &[&[u8]], width: u32, height: u32) {
    let start = open_box(buf, b"trak");
    write_tkhd(buf, width, height);
    write_mdia(buf, sps, pps, width, height);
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

fn write_mdia(buf: &mut Vec<u8>, sps: &[&[u8]], pps: &[&[u8]], width: u32, height: u32) {
    let start = open_box(buf, b"mdia");
    write_mdhd(buf);
    write_hdlr(buf);
    write_minf(buf, sps, pps, width, height);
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

fn write_minf(buf: &mut Vec<u8>, sps: &[&[u8]], pps: &[&[u8]], width: u32, height: u32) {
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
    write_stbl(buf, sps, pps, width, height);
    close_box(buf, start);
}

fn write_stbl(buf: &mut Vec<u8>, sps: &[&[u8]], pps: &[&[u8]], width: u32, height: u32) {
    let start = open_box(buf, b"stbl");
    write_stsd(buf, sps, pps, width, height);
    // Empty sample tables — samples live in the fragments.
    write_full_box_with(buf, b"stts", &0u32.to_be_bytes()); // entry_count 0
    write_full_box_with(buf, b"stsc", &0u32.to_be_bytes());
    // stsz: sample_size 0, sample_count 0
    write_full_box_with(buf, b"stsz", &[0u8; 8]);
    write_full_box_with(buf, b"stco", &0u32.to_be_bytes());
    close_box(buf, start);
}

fn write_stsd(buf: &mut Vec<u8>, sps: &[&[u8]], pps: &[&[u8]], width: u32, height: u32) {
    let start = open_box(buf, b"stsd");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&1u32.to_be_bytes()); // entry_count
    write_avc1(buf, sps, pps, width, height);
    close_box(buf, start);
}

fn write_avc1(buf: &mut Vec<u8>, sps: &[&[u8]], pps: &[&[u8]], width: u32, height: u32) {
    let start = open_box(buf, b"avc1");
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
    write_avcc(buf, sps, pps);
    close_box(buf, start);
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

fn write_mvex(buf: &mut Vec<u8>) {
    let start = open_box(buf, b"mvex");
    let trex = open_box(buf, b"trex");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&TRACK_ID.to_be_bytes());
    buf.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    buf.extend_from_slice(&0u32.to_be_bytes()); // default_sample_duration
    buf.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
    buf.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
    close_box(buf, trex);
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

fn build_media_segment(
    sequence: u32,
    frames: &[MediaFrame],
    seg_duration: Duration,
    base_media_decode_time: u64,
) -> Vec<u8> {
    let samples = build_samples(frames, seg_duration);

    let mut out = Vec::with_capacity(64 + samples.iter().map(|s| s.data.len() + 20).sum::<usize>());
    write_styp(&mut out);

    // Build the moof into a scratch buffer so we can compute its length and
    // patch trun's data_offset before appending it and the mdat.
    let mut moof = Vec::with_capacity(128 + samples.len() * 16);
    let data_offset_pos = write_moof(&mut moof, sequence, base_media_decode_time, &samples);
    // default-base-is-moof: data_offset is relative to the moof start; the
    // mdat payload begins right after the moof and the 8-byte mdat header.
    let data_offset = (moof.len() + 8) as i32;
    moof[data_offset_pos..data_offset_pos + 4].copy_from_slice(&data_offset.to_be_bytes());
    out.extend_from_slice(&moof);

    // mdat
    let mdat = open_box(&mut out, b"mdat");
    for s in &samples {
        out.extend_from_slice(&s.data);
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
            Sample {
                data: annexb_to_avcc(&f.payload),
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

/// Writes the `moof` box. Returns the absolute offset (within `buf`) of the
/// 4-byte `trun` `data_offset` field, which the caller patches once the
/// final `moof` length is known.
fn write_moof(
    buf: &mut Vec<u8>,
    sequence: u32,
    base_media_decode_time: u64,
    samples: &[Sample],
) -> usize {
    let start = open_box(buf, b"moof");
    // mfhd
    let mfhd = open_box(buf, b"mfhd");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&sequence.to_be_bytes());
    close_box(buf, mfhd);
    // traf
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
// Annex-B <-> AVCC repackaging
// ---------------------------------------------------------------------------

/// Repackage one Annex-B access unit into AVCC (4-byte big-endian
/// length-prefixed) form. Handles both 3- and 4-byte start codes and
/// multi-NAL access units. Empty NALs are skipped; input with no start code
/// is treated as a single NAL. Never panics (stream/recording.md: garbage
/// in, valid boxes out).
fn annexb_to_avcc(au: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(au.len() + 8);
    let mut nal_start = match find_start_code(au, 0) {
        Some((_, after)) => after,
        // No start code: treat the whole payload as one NAL.
        None => {
            if !au.is_empty() {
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
        if !nal.is_empty() {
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
    ((d.as_nanos() * u128::from(VIDEO_TIMESCALE)) / 1_000_000_000) as u64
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

/// Derive codec + resolution from stream parameters. Total: falls back to
/// parsed SPS dimensions, then to a default resolution, and to a synthetic
/// codec string when the SPS is unusable.
#[must_use]
pub fn codec_info_from_params(params: &StreamParameters) -> Option<StreamCodecInfo> {
    let sps0 = params.sps.first()?;
    let codec = avc_codec_string(sps0)?;
    let sps: Vec<&[u8]> = params.sps.iter().map(|n| strip_start_code(n)).collect();
    let (width, height) = track_dimensions(params, &sps);
    Some(StreamCodecInfo {
        codec,
        width,
        height,
    })
}

/// Derive codec + resolution from an fMP4 init segment produced by
/// [`Mp4SegmentMuxer`]. Walks `moov > trak > mdia > minf > stbl > stsd >
/// avc1 > avcC` to read profile/compat/level and the sample-entry
/// dimensions. Returns `None` on any structural surprise.
#[must_use]
pub fn codec_info_from_init(init: &[u8]) -> Option<StreamCodecInfo> {
    let moov = find_child(init, b"moov")?;
    let trak = find_child(moov, b"trak")?;
    let mdia = find_child(trak, b"mdia")?;
    let minf = find_child(mdia, b"minf")?;
    let stbl = find_child(minf, b"stbl")?;
    let stsd = find_child(stbl, b"stsd")?;
    // stsd is a FullBox with an entry_count before its child sample entries.
    let stsd_children = stsd.get(8..)?;
    let avc1 = find_child(stsd_children, b"avc1")?;
    // avc1: 78 bytes of sample-entry header precede the child boxes; width
    // and height are u16s at offsets 24 and 26.
    let width = u16::from_be_bytes([*avc1.get(24)?, *avc1.get(25)?]);
    let height = u16::from_be_bytes([*avc1.get(26)?, *avc1.get(27)?]);
    let avc1_children = avc1.get(78..)?;
    let avcc = find_child(avc1_children, b"avcC")?;
    let profile = *avcc.get(1)?;
    let compat = *avcc.get(2)?;
    let level = *avcc.get(3)?;
    Some(StreamCodecInfo {
        codec: format!("avc1.{profile:02x}{compat:02x}{level:02x}"),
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

/// Remove H.264 emulation-prevention bytes (`00 00 03` -> `00 00`).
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

    use chrono::Utc;

    use super::*;
    use crate::frame::{FrameKind, VideoCodec};

    fn frame_at(payload: &[u8], is_key: bool, pts_ms: u64, dts_ms: u64) -> MediaFrame {
        MediaFrame {
            payload: Bytes::copy_from_slice(payload),
            kind: FrameKind::Video(VideoCodec::H264),
            pts: Duration::from_millis(pts_ms),
            dts: Duration::from_millis(dts_ms),
            is_keyframe: is_key,
            received_at: Utc::now(),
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
        let init = build_init_segment(&params);
        let from_init = codec_info_from_init(&init).unwrap();
        assert_eq!(from_init.codec, "avc1.42c01f");
        assert_eq!(
            (from_init.width, from_init.height),
            (info.width, info.height)
        );
        assert!(info.bandwidth() >= 500_000);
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
        };
        let init = build_init_segment(&params);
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
        );
        let sboxes = top_level_boxes(&seg);
        assert_eq!(sboxes[0].0, *b"styp");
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
