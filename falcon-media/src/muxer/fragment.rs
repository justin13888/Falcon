//! A media segment: `styp`, `moof` and `mdat`, and the sample timing in them.

use std::time::Duration;

use bytes::Bytes;

use super::annexb::{annexb_to_avcc, annexb_to_hvcc};
use super::boxes::{close_box, open_box};
use super::{
    AUDIO_TRACK_ID, FALLBACK_SAMPLE_DURATION, SAMPLE_FLAG_NON_SYNC, SAMPLE_FLAG_SYNC, TRACK_ID,
    VIDEO_TIMESCALE,
};
use crate::frame::{AudioCodec, AudioParameters, FrameKind, MediaFrame, VideoCodec};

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
pub(super) struct AudioRun {
    samples: Vec<AudioSample>,
    base_media_decode_time: u64,
}

/// Build the audio run for one segment. Per-sample durations come from
/// successive DTS deltas; the last sample takes the codec's nominal frame
/// duration (AAC: the AudioSpecificConfig frame length; Opus: 20 ms; G.711:
/// one tick per payload byte — 8-bit mono samples at the track timescale).
pub(super) fn build_audio_run(
    audio: &AudioParameters,
    frames: &[&MediaFrame],
    origin_nanos: u64,
) -> AudioRun {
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

pub(super) fn build_media_segment(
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

pub(super) fn ticks_90k(d: Duration) -> u64 {
    ticks(d, VIDEO_TIMESCALE)
}

/// Duration → ticks at an arbitrary timescale (the audio track runs on its
/// own sample rate, stream/recording.md "Audio track").
fn ticks(d: Duration, timescale: u32) -> u64 {
    ((d.as_nanos() * u128::from(timescale)) / 1_000_000_000) as u64
}

/// Duration → whole nanoseconds, saturating (u64 nanoseconds cover ~584
/// years of media time).
pub(super) fn dur_nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Nanoseconds → ticks at a timescale.
fn nanos_to_ticks(nanos: u64, timescale: u32) -> u64 {
    ((u128::from(nanos) * u128::from(timescale)) / 1_000_000_000) as u64
}
