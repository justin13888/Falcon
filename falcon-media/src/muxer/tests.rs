use std::time::Duration;

use jiff::Timestamp;

use super::annexb::{annexb_to_avcc, annexb_to_hvcc};
use super::audio::write_audio_sample_entry;
use super::codec::{codec_info_from_params, find_child, stsd_entries};
use super::dimensions::parse_sps_dimensions;
use super::hevc::parse_hevc_sps;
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
        let size = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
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

/// `tfdt.baseMediaDecodeTime` is relative to the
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

/// The media segment is `styp + moof + mdat`;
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

/// Parts must be **concatenable**: exactly one `styp` across the run, each
/// part a self-contained fragment, and every access unit present once in
/// order. That is what lets the recorder store a segment as the concatenation
/// of its parts — the byte-equality of *that* is asserted in `recorder.rs`,
/// against the object actually written.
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

/// One part per segment must reproduce the pre-LL-HLS fragment numbering
/// exactly — `mfhd.sequence_number == recorder_seq + 1` — so the renegotiated
/// pin is a generalization rather than a change for the common case.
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

// ---- H.264 byte-identity regression ----
//
// Golden bytes generated from the muxer BEFORE the H.265 dispatch was
// introduced (commit 66988d2): the H.264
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
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x1f, 0xd9, 0x00, 0xa0, 0x3d, 0xb0, 0x11, 0x00,
        0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x0f, 0x18, 0x32, 0x48,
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

// ---- H.265 ----

fn annexb(nal: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(nal.len() + 4);
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(nal);
    Bytes::from(out)
}

fn h265_params() -> StreamParameters {
    use crate::fixtures::h265 as ps;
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
    use crate::fixtures::h265 as ps;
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
    for (expect_type, expect_nal) in [(32u8, &ps::VPS[..]), (33, &ps::SPS[..]), (34, &ps::PPS[..])]
    {
        assert_eq!(hvcc[i] & 0x3f, expect_type);
        assert_eq!(hvcc[i] & 0x80, 0x80, "array_completeness (hvc1)");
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
    // The bandwidth rule is NOT halved for HEVC: floored resolution-based
    // estimate.
    assert_eq!(from_init.bandwidth(), 500_000);
}

#[test]
fn hevc_unparsable_sps_yields_no_codec_info_but_hvc1_entry() {
    // Garbage SPS: the init still carries an hvc1 entry (so HLS can pick the
    // pinned HEVC fallback constant) but no codec string is derived —
    // "hvc1.0.0.L0" would be a lie.
    let params = StreamParameters {
        video_codec: Some(VideoCodec::H265),
        sps: vec![annexb(&[0x42, 0x01])],
        pps: vec![annexb(&crate::fixtures::h265::PPS)],
        vps: vec![annexb(&crate::fixtures::h265::VPS)],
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
    use crate::fixtures::h265 as ps;
    // Access unit: AUD + VPS + SPS + PPS + prefix SEI + IDR head. Only the SEI
    // and the slice may reach mdat; their bytes are untouched.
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
    use crate::fixtures::h265 as ps;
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

// ---- Audio track ----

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
        0x67, 0x42, 0xc0, 0x1f, 0xd9, 0x00, 0x50, 0x05, 0xbb, 0x01, 0x6c, 0x80, 0x00, 0x00, 0x03,
        0x00, 0x80, 0x00, 0x00, 0x1e, 0x07, 0x8c, 0x18, 0xcb,
    ];
    assert_eq!(parse_sps_dimensions(&sps), Some((1280, 720)));
}

/// MSB-first bits, for parameter sets no encoder would write.
#[derive(Default)]
struct Bits(Vec<bool>);

impl Bits {
    fn u(mut self, n: u32, value: u32) -> Self {
        self.0
            .extend((0..n).rev().map(|bit| (value >> bit) & 1 == 1));
        self
    }

    /// Unsigned Exp-Golomb.
    fn ue(self, value: u32) -> Self {
        let zeros = (value + 1).ilog2();
        self.u(zeros, 0).u(zeros + 1, value + 1)
    }

    fn bytes(mut self) -> Vec<u8> {
        self.0.resize(self.0.len().next_multiple_of(8), false);
        let byte = |bits: &[bool]| {
            bits.iter()
                .fold(0, |byte, &bit| (byte << 1) | u8::from(bit))
        };
        self.0.chunks(8).map(byte).collect()
    }
}

/// A Baseline SPS of a size in macroblocks and a crop.
fn h264_sps(width: u32, height: u32, crop: [u32; 4]) -> Vec<u8> {
    let head = Bits::default().u(8, 0x67).u(8, 66).u(8, 0).u(8, 31);
    let head = head.ue(0).ue(0).ue(2).ue(1).u(1, 0);
    let size = head.ue(width - 1).ue(height - 1).u(1, 1).u(1, 1).u(1, 1);
    crop.into_iter().fold(size, Bits::ue).u(1, 1).bytes()
}

/// A Main SPS of a size in samples and a crop.
fn h265_sps(width: u32, height: u32, crop: [u32; 4]) -> Vec<u8> {
    let head = Bits::default().u(16, 0x4201).u(8, 1).u(8, 1);
    let head = head.u(32, u32::MAX).u(32, u32::MAX).u(16, 0xffff).u(8, 60);
    let size = head.ue(0).ue(1).ue(width).ue(height).u(1, 1);
    let crop = crop.into_iter().fold(size, Bits::ue);
    crop.ue(0).ue(0).u(1, 1).bytes()
}

/// A size or a crop past what 32 bits hold is no size. It is not one that
/// wrapped round until it looked right.
#[test]
fn a_picture_size_that_overflows_is_none() {
    let h265 = |sps: &[u8]| parse_hevc_sps(sps).map(|info| (info.width, info.height));
    let (none, most) = ([0; 4], u32::MAX - 1);
    assert_eq!(
        parse_sps_dimensions(&h264_sps(80, 45, [0, 0, 0, 4])),
        Some((1280, 712))
    );
    assert_eq!(h265(&h265_sps(1280, 720, [0, 0, 0, 4])), Some((1280, 712)));

    let huge = 1 << 28;
    for (width, height) in [(huge + 80, 45), (80, huge + 45)] {
        let sps = h264_sps(width, height, none);
        assert_eq!(parse_sps_dimensions(&sps), None, "{width}x{height}");
    }
    for crop in [
        [most, 2, 0, 0],
        [0, 0, most, 2],
        [1 << 31, 0, 0, 0],
        [0, 0, 1 << 31, 0],
    ] {
        let sps = h264_sps(80, 45, crop);
        assert_eq!(parse_sps_dimensions(&sps), None, "H.264 less {crop:?}");
        let sps = h265_sps(1280, 720, crop);
        assert_eq!(h265(&sps), None, "H.265 less {crop:?}");
    }
}

/// Emulation prevention is removed after however many zeros.
#[test]
fn emulation_prevention_is_removed_after_any_run_of_zeros() {
    for zeros in [2, 255, 256, 257, 600] {
        let mut data = vec![0; zeros];
        data.extend([3, 1]);
        let removed = remove_emulation_prevention(&data);
        assert_eq!((removed.len(), removed.last()), (zeros + 1, Some(&1)));
    }
}
