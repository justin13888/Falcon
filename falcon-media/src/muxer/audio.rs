//! The audio track's boxes in the init segment.

use super::AUDIO_TRACK_ID;
use super::boxes::{close_box, open_box, write_full_box_with, write_unity_matrix};
use crate::frame::{AudioCodec, AudioParameters, PcmLaw};

// ---------------------------------------------------------------------------
// Audio track (stream/recording.md "Audio track") — passthrough only, D6.
// ---------------------------------------------------------------------------

/// Second `trak` for the camera's audio stream. Timescale is the stream's
/// own sample rate (48000 for Opus, the AAC stream's rate for `mp4a`, 8000
/// for G.711) — never 90 kHz (stream/recording.md "Audio track").
pub(super) fn write_audio_trak(buf: &mut Vec<u8>, audio: &AudioParameters) {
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
pub(super) fn write_audio_sample_entry(buf: &mut Vec<u8>, audio: &AudioParameters) {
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
