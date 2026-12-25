//! The init segment: `ftyp`, and a `moov` describing each track.

use super::annexb::strip_start_code;
use super::audio::write_audio_trak;
use super::boxes::{close_box, open_box, write_full_box_with, write_unity_matrix};
use super::codec::track_dimensions;
use super::{AUDIO_TRACK_ID, MOVIE_TIMESCALE, TRACK_ID, VIDEO_TIMESCALE, hevc};
use crate::error::StreamError;
use crate::frame::{AudioParameters, StreamParameters, VideoCodec};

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

pub(super) fn build_init_segment(params: &StreamParameters) -> Result<Vec<u8>, StreamError> {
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
