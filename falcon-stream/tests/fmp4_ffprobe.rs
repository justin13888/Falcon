//! End-to-end container validation for [`Mp4SegmentMuxer`].
//!
//! Builds an init segment plus one media segment, concatenates them into a
//! single `.mp4`, and — when `ffprobe` is installed — asserts that ffprobe
//! parses the container and reports an H.264 video track with the expected
//! resolution. When ffprobe is absent the test is skipped (the box-tree unit
//! tests in `muxer.rs` remain the structural gate).
//!
//! The HEVC half additionally needs `ffmpeg` with `libx265` to synthesize a
//! genuine Annex-B bitstream at test time (nothing large is checked in); it
//! is skipped when either tool is missing.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    clippy::indexing_slicing
)]

use std::io::Write as _;
use std::process::Command;
use std::time::Duration;

use bytes::Bytes;
use falcon_stream::{
    AudioCodec, AudioParameters, FrameKind, MediaFrame, Mp4SegmentMuxer, PcmLaw, SegmentMuxer,
    StreamParameters, VideoCodec, codec_info_from_init,
};
use jiff::Timestamp;

fn ffprobe_available() -> bool {
    Command::new("ffprobe")
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// A genuine 640x480 baseline profile-66 / level-3.1 SPS (`avc1.42c01f`) and
/// its matching PPS, in Annex-B form (extracted from an x264 encode of a
/// 640x480 stream). ffprobe derives the reported resolution from the SPS in
/// the `avcC`, not from the sample-entry fields, so the SPS must genuinely
/// encode the resolution the fixture pins.
const SPS: &[u8] = &[
    0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x1f, 0xd9, 0x00, 0xa0, 0x3d, 0xb0, 0x11, 0x00, 0x00,
    0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x0f, 0x18, 0x32, 0x48,
];
const PPS: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x68, 0xcb, 0x83, 0xcb, 0x20];

fn params() -> StreamParameters {
    StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![Bytes::from_static(SPS)],
        pps: vec![Bytes::from_static(PPS)],
        vps: vec![],
        width: Some(640),
        height: Some(480),
        framerate: Some(30.0),
        audio: None,
    }
}

fn frame(payload: &[u8], is_key: bool, ms: u64) -> MediaFrame {
    MediaFrame {
        payload: Bytes::copy_from_slice(payload),
        kind: FrameKind::Video(VideoCodec::H264),
        pts: Duration::from_millis(ms),
        dts: Duration::from_millis(ms),
        is_keyframe: is_key,
        received_at: Timestamp::now(),
    }
}

#[tokio::test]
async fn init_plus_segment_validates_with_ffprobe() {
    if !ffprobe_available() {
        eprintln!(
            "ffprobe not installed; skipping container validation (box-tree unit tests still cover structure)"
        );
        return;
    }

    let muxer = Mp4SegmentMuxer::new();
    let params = params();
    let init = muxer.init_segment(&params).await.unwrap();

    // A keyframe access unit (SPS + PPS + an IDR NAL) followed by a P frame.
    let mut idr = Vec::new();
    idr.extend_from_slice(SPS);
    idr.extend_from_slice(PPS);
    idr.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x10]); // IDR slice
    let inter = [0, 0, 0, 1, 0x41, 0x9a, 0x00, 0x20];
    let frames = [frame(&idr, true, 0), frame(&inter, false, 33)];
    let seg = muxer
        .build_segment(&params, &frames, Duration::from_millis(66))
        .await
        .unwrap();

    // init.mp4 = init segment ++ media segment.
    let mut file = tempfile::Builder::new().suffix(".mp4").tempfile().unwrap();
    file.write_all(&init).unwrap();
    file.write_all(&seg).unwrap();
    file.flush().unwrap();

    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(file.path())
        .output()
        .expect("run ffprobe");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "ffprobe failed (status {:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    assert!(
        stdout.contains("codec_name=h264"),
        "expected an h264 video stream, got:\n{stdout}\nstderr:\n{stderr}"
    );
    // Our own parser must also recover an h264 track from the same init.
    let info = codec_info_from_init(&init).expect("init parses");
    assert!(info.codec.starts_with("avc1."), "codec: {}", info.codec);
    // ffprobe must report a concrete, positive resolution from the container.
    let dim = |key: &str| -> u32 {
        stdout
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    };
    // The fixture pins 640x480 (params() and the SPS); assert the exact
    // resolution rather than merely "positive", so a dimension-plumbing bug
    // (e.g. sample entry ignoring params) actually fails.
    assert_eq!(
        (dim("width="), dim("height=")),
        (640, 480),
        "expected the pinned 640x480 resolution, got:\n{stdout}"
    );
}

// ---------------------------------------------------------------------------
// HEVC (S61)
// ---------------------------------------------------------------------------

fn ffmpeg_has_libx265() -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("libx265"))
        .unwrap_or(false)
}

/// Split an Annex-B HEVC bitstream into bare NALs (start codes stripped).
fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(data.len(), |&next| next - 3);
        // Trim the trailing zero of a 4-byte start code.
        while end > start && data[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            nals.push(&data[start..end]);
        }
    }
    nals
}

fn hevc_nal_type(nal: &[u8]) -> u8 {
    (nal[0] >> 1) & 0x3f
}

fn annexb(nal: &[u8]) -> Bytes {
    let mut out = vec![0u8, 0, 0, 1];
    out.extend_from_slice(nal);
    Bytes::from(out)
}

/// The full HEVC pipeline against real tools: encode a 322x242 test pattern
/// with x265 (322 is not CU-aligned, so the SPS carries a conformance window
/// the muxer must apply), remux the Annex-B access units through
/// [`Mp4SegmentMuxer`], and have ffprobe validate the init+segment
/// concatenation — asserting codec `hevc` and the exact cropped resolution.
#[tokio::test]
async fn hevc_init_plus_segment_validates_with_ffprobe() {
    if !ffprobe_available() || !ffmpeg_has_libx265() {
        eprintln!(
            "ffprobe/ffmpeg(libx265) not available; skipping HEVC container validation (muxer unit tests still cover structure)"
        );
        return;
    }

    // Synthesize a tiny all-intra HEVC elementary stream.
    let raw = tempfile::Builder::new().suffix(".hevc").tempfile().unwrap();
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=322x242:rate=30",
            "-frames:v",
            "3",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "libx265",
            "-x265-params",
            "keyint=1:min-keyint=1:no-open-gop=1:log-level=error",
            "-f",
            "hevc",
            "-y",
        ])
        .arg(raw.path())
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg encode failed");
    let bitstream = std::fs::read(raw.path()).unwrap();

    // Build StreamParameters from the stream's own parameter sets, and group
    // NALs into access units: each VCL NAL closes the unit it ends.
    let nals = split_nals(&bitstream);
    let mut params = StreamParameters {
        video_codec: Some(VideoCodec::H265),
        sps: vec![],
        pps: vec![],
        vps: vec![],
        // Force the muxer to derive dimensions from the SPS (with cropping).
        width: None,
        height: None,
        framerate: Some(30.0),
        audio: None,
    };
    let mut access_units: Vec<Vec<u8>> = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    for nal in &nals {
        match hevc_nal_type(nal) {
            32 if params.vps.is_empty() => params.vps.push(annexb(nal)),
            33 if params.sps.is_empty() => params.sps.push(annexb(nal)),
            34 if params.pps.is_empty() => params.pps.push(annexb(nal)),
            _ => {}
        }
        current.extend_from_slice(&[0, 0, 0, 1]);
        current.extend_from_slice(nal);
        if hevc_nal_type(nal) < 32 {
            access_units.push(std::mem::take(&mut current));
        }
    }
    assert!(!params.vps.is_empty() && !params.sps.is_empty() && !params.pps.is_empty());
    assert_eq!(access_units.len(), 3, "expected 3 encoded frames");

    let muxer = Mp4SegmentMuxer::new();
    let init = muxer.init_segment(&params).await.unwrap();
    let frames: Vec<MediaFrame> = access_units
        .iter()
        .enumerate()
        .map(|(i, au)| MediaFrame {
            payload: Bytes::copy_from_slice(au),
            kind: FrameKind::Video(VideoCodec::H265),
            pts: Duration::from_millis(i as u64 * 33),
            dts: Duration::from_millis(i as u64 * 33),
            // All-intra encode: every access unit is an IRAP.
            is_keyframe: true,
            received_at: Timestamp::now(),
        })
        .collect();
    let seg = muxer
        .build_segment(&params, &frames, Duration::from_millis(100))
        .await
        .unwrap();

    // Our own derivation must see an hvc1 track at the CROPPED resolution.
    let info = codec_info_from_init(&init).expect("init parses");
    assert!(info.codec.starts_with("hvc1."), "codec: {}", info.codec);
    assert_eq!(
        (info.width, info.height),
        (322, 242),
        "conformance cropping"
    );

    let mut file = tempfile::Builder::new().suffix(".mp4").tempfile().unwrap();
    file.write_all(&init).unwrap();
    file.write_all(&seg).unwrap();
    file.flush().unwrap();

    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(file.path())
        .output()
        .expect("run ffprobe");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "ffprobe failed (status {:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    assert!(
        stdout.contains("codec_name=hevc"),
        "expected an hevc video stream, got:\n{stdout}\nstderr:\n{stderr}"
    );
    let dim = |key: &str| -> u32 {
        stdout
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    };
    assert_eq!(
        (dim("width="), dim("height=")),
        (322, 242),
        "expected the conformance-cropped 322x242, got:\n{stdout}"
    );
    assert!(
        stderr.trim().is_empty(),
        "ffprobe reported bitstream errors:\n{stderr}"
    );
}

// ---------------------------------------------------------------------------
// Audio track (S67)
// ---------------------------------------------------------------------------

fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn ffmpeg_has_libopus() -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("libopus"))
        .unwrap_or(false)
}

fn audio_frame(payload: &[u8], codec: AudioCodec, pts: Duration) -> MediaFrame {
    MediaFrame {
        payload: Bytes::copy_from_slice(payload),
        kind: FrameKind::Audio(codec),
        pts,
        dts: pts,
        is_keyframe: false,
        received_at: Timestamp::now(),
    }
}

/// One second of the H.264 fixture video: an IDR access unit at 0 followed
/// by inter frames every 33 ms.
fn one_second_of_video() -> Vec<MediaFrame> {
    let mut idr = Vec::new();
    idr.extend_from_slice(SPS);
    idr.extend_from_slice(PPS);
    idr.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x10]);
    let inter = [0, 0, 0, 1, 0x41, 0x9a, 0x00, 0x20];
    (0..30)
        .map(|i| frame(if i == 0 { &idr } else { &inter[..] }, i == 0, i * 33))
        .collect()
}

/// Run ffprobe over init ++ segment and return the parsed
/// `stream=codec_name,sample_rate,channels,start_time` blocks per stream.
fn ffprobe_streams(init: &[u8], seg: &[u8]) -> String {
    let mut file = tempfile::Builder::new().suffix(".mp4").tempfile().unwrap();
    file.write_all(init).unwrap();
    file.write_all(seg).unwrap();
    file.flush().unwrap();
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,sample_rate,channels,start_time,duration",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(file.path())
        .output()
        .expect("run ffprobe");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "ffprobe failed (status {:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    stdout
}

fn field_for_stream<'a>(stdout: &'a str, codec_name: &str, key: &str) -> Option<&'a str> {
    // The default writer prints each stream's fields as a flat run of
    // `key=value` lines; scope the lookup to the run following the matching
    // codec_name.
    let mut in_stream = false;
    for line in stdout.lines() {
        if let Some(name) = line.strip_prefix("codec_name=") {
            in_stream = name.trim() == codec_name;
        }
        if in_stream {
            if let Some(v) = line.strip_prefix(&format!("{key}=")) {
                return Some(v.trim());
            }
        }
    }
    None
}

/// Parse an ADTS stream into (AudioSpecificConfig, sample_rate, access
/// units) — the de-framed form ingest delivers (raw AUs, no ADTS header).
fn parse_adts(data: &[u8]) -> (Vec<u8>, u32, Vec<Vec<u8>>) {
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let mut aus = Vec::new();
    let mut asc = Vec::new();
    let mut rate = 0;
    let mut i = 0;
    while i + 7 <= data.len() {
        assert_eq!(data[i], 0xff, "ADTS syncword");
        assert_eq!(data[i + 1] & 0xf0, 0xf0, "ADTS syncword");
        let protection_absent = data[i + 1] & 1;
        let profile = (data[i + 2] >> 6) & 0x3;
        let freq_idx = ((data[i + 2] >> 2) & 0xf) as usize;
        let chan = ((data[i + 2] & 1) << 2) | ((data[i + 3] >> 6) & 0x3);
        let frame_len = ((usize::from(data[i + 3]) & 0x3) << 11)
            | (usize::from(data[i + 4]) << 3)
            | (usize::from(data[i + 5]) >> 5);
        let header = if protection_absent == 1 { 7 } else { 9 };
        if asc.is_empty() {
            let object_type = profile + 1;
            asc = vec![
                (object_type << 3) | (freq_idx as u8 >> 1),
                ((freq_idx as u8 & 1) << 7) | (chan << 3),
            ];
            rate = RATES[freq_idx];
        }
        aus.push(data[i + header..i + frame_len].to_vec());
        i += frame_len;
    }
    (asc, rate, aus)
}

/// The full AAC pipeline against real tools: encode a sine with ffmpeg's
/// AAC encoder, de-frame the ADTS into the raw access units ingest would
/// deliver, remux alongside the H.264 fixture video, and have ffprobe prove
/// the segment carries a playable AAC track in sync with the video.
#[tokio::test]
async fn aac_audio_track_validates_with_ffprobe_in_sync() {
    if !ffprobe_available() || !ffmpeg_available() {
        eprintln!("ffprobe/ffmpeg not available; skipping AAC audio validation");
        return;
    }
    let adts = tempfile::Builder::new().suffix(".aac").tempfile().unwrap();
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1:sample_rate=48000",
            "-c:a",
            "aac",
            "-b:a",
            "48k",
            "-f",
            "adts",
            "-y",
        ])
        .arg(adts.path())
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg AAC encode failed");
    let (asc, sample_rate, aus) = parse_adts(&std::fs::read(adts.path()).unwrap());
    assert_eq!(sample_rate, 48_000);
    assert!(aus.len() > 40, "expected ~47 AAC frames, got {}", aus.len());

    let mut p = params();
    p.audio = Some(AudioParameters {
        codec: AudioCodec::Aac,
        sample_rate,
        channels: 1,
        audio_specific_config: Bytes::from(asc),
        frame_length: Some(1024),
        law: None,
    });
    let muxer = Mp4SegmentMuxer::new();
    let init = muxer.init_segment(&p).await.unwrap();

    let mut frames = one_second_of_video();
    for (i, au) in aus.iter().enumerate() {
        let pts = Duration::from_nanos(i as u64 * 1024 * 1_000_000_000 / u64::from(sample_rate));
        frames.push(audio_frame(au, AudioCodec::Aac, pts));
    }
    let seg = muxer
        .build_segment(&p, &frames, Duration::from_secs(1))
        .await
        .unwrap();

    let stdout = ffprobe_streams(&init, &seg);
    assert!(
        stdout.contains("codec_name=h264"),
        "video stream missing:\n{stdout}"
    );
    assert!(
        stdout.contains("codec_name=aac"),
        "audio stream missing:\n{stdout}"
    );
    assert_eq!(
        field_for_stream(&stdout, "aac", "sample_rate"),
        Some("48000")
    );
    assert_eq!(field_for_stream(&stdout, "aac", "channels"), Some("1"));
    // Sync: both tracks start at the shared origin (within one audio frame).
    let start = |codec: &str| -> f64 {
        field_for_stream(&stdout, codec, "start_time")
            .and_then(|v| v.parse().ok())
            .unwrap_or(f64::NAN)
    };
    let skew = (start("aac") - start("h264")).abs();
    assert!(
        skew < 0.025,
        "A/V start skew {skew}s exceeds one audio frame"
    );
    // The audio duration must cover the encoded second (within 15 %).
    let dur: f64 = field_for_stream(&stdout, "aac", "duration")
        .and_then(|v| v.parse().ok())
        .expect("audio duration");
    assert!(
        (dur - 1.0).abs() < 0.15,
        "audio duration {dur}s, expected ~1s"
    );
}

/// G.711 µ-law: any byte sequence is a valid payload, so the fixture is
/// synthesized inline and only ffprobe is required.
#[tokio::test]
async fn g711_ulaw_audio_track_validates_with_ffprobe() {
    if !ffprobe_available() {
        eprintln!("ffprobe not installed; skipping G.711 audio validation");
        return;
    }
    let mut p = params();
    p.audio = Some(AudioParameters {
        codec: AudioCodec::Pcm,
        sample_rate: 8_000,
        channels: 1,
        audio_specific_config: Bytes::new(),
        frame_length: None,
        law: Some(PcmLaw::Ulaw),
    });
    let muxer = Mp4SegmentMuxer::new();
    let init = muxer.init_segment(&p).await.unwrap();
    let mut frames = one_second_of_video();
    // 50 packets of 160 samples = 1 s at 8 kHz, 20 ms cadence.
    let packet: Vec<u8> = (0..160u32).map(|i| (i % 251) as u8).collect();
    for i in 0..50u64 {
        frames.push(audio_frame(
            &packet,
            AudioCodec::Pcm,
            Duration::from_millis(i * 20),
        ));
    }
    let seg = muxer
        .build_segment(&p, &frames, Duration::from_secs(1))
        .await
        .unwrap();
    let stdout = ffprobe_streams(&init, &seg);
    assert!(
        stdout.contains("codec_name=pcm_mulaw"),
        "µ-law stream missing:\n{stdout}"
    );
    assert_eq!(
        field_for_stream(&stdout, "pcm_mulaw", "sample_rate"),
        Some("8000")
    );
}

/// Split an Ogg stream into its logical packets (RFC 3533): pages are
/// "OggS"-magic framed with a lacing table; a 255 lacing value continues
/// the packet into the next segment.
fn ogg_packets(data: &[u8]) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut i = 0;
    while i + 27 <= data.len() {
        assert_eq!(&data[i..i + 4], b"OggS", "Ogg capture pattern");
        let num_segments = usize::from(data[i + 26]);
        let lacing = &data[i + 27..i + 27 + num_segments];
        let mut body = i + 27 + num_segments;
        for &lace in lacing {
            current.extend_from_slice(&data[body..body + usize::from(lace)]);
            body += usize::from(lace);
            if lace < 255 {
                packets.push(std::mem::take(&mut current));
            }
        }
        i = body;
    }
    packets
}

/// Opus passthrough: encode with libopus, lift the packets out of the Ogg
/// container, and prove the fMP4 `Opus` sample entry + `dOps` box plays.
#[tokio::test]
async fn opus_audio_track_validates_with_ffprobe() {
    if !ffprobe_available() || !ffmpeg_has_libopus() {
        eprintln!("ffprobe/ffmpeg(libopus) not available; skipping Opus audio validation");
        return;
    }
    let ogg = tempfile::Builder::new().suffix(".ogg").tempfile().unwrap();
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1:sample_rate=48000",
            "-c:a",
            "libopus",
            "-b:a",
            "32k",
            "-frame_duration",
            "20",
            "-f",
            "ogg",
            "-y",
        ])
        .arg(ogg.path())
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg Opus encode failed");
    let packets = ogg_packets(&std::fs::read(ogg.path()).unwrap());
    // First two Ogg packets are OpusHead + OpusTags; the rest are audio.
    assert!(
        packets.len() > 10 && packets[0].starts_with(b"OpusHead"),
        "unexpected Ogg structure ({} packets)",
        packets.len()
    );
    let audio_packets = &packets[2..];

    let mut p = params();
    p.audio = Some(AudioParameters {
        codec: AudioCodec::Opus,
        sample_rate: 48_000,
        channels: 1,
        audio_specific_config: Bytes::new(),
        frame_length: None,
        law: None,
    });
    let muxer = Mp4SegmentMuxer::new();
    let init = muxer.init_segment(&p).await.unwrap();
    let mut frames = one_second_of_video();
    for (i, pkt) in audio_packets.iter().enumerate() {
        frames.push(audio_frame(
            pkt,
            AudioCodec::Opus,
            Duration::from_millis(i as u64 * 20),
        ));
    }
    let seg = muxer
        .build_segment(&p, &frames, Duration::from_secs(1))
        .await
        .unwrap();
    let stdout = ffprobe_streams(&init, &seg);
    assert!(
        stdout.contains("codec_name=opus"),
        "opus stream missing:\n{stdout}"
    );
    assert_eq!(field_for_stream(&stdout, "opus", "channels"), Some("1"));
}

/// The recorder no longer writes one `moof`+`mdat` per segment — it writes a
/// run of parts and stores their concatenation, so the on-disk format of
/// every segment changed. Nothing here validated that: the suite exercised
/// `build_segment`, which is the path the recorder stopped taking.
///
/// This closes that gap by muxing a segment the way the recorder does and
/// handing the result to a real demuxer, which is the only check that a
/// multi-fragment file is actually playable rather than merely well-shaped
/// to our own box reader.
#[tokio::test]
async fn a_multi_fragment_segment_validates_with_ffprobe() {
    if !ffprobe_available() {
        eprintln!("ffprobe not installed; skipping multi-fragment container validation");
        return;
    }

    let muxer = Mp4SegmentMuxer::new();
    let params = params();
    let init = muxer.init_segment(&params).await.unwrap();

    let mut idr = Vec::new();
    idr.extend_from_slice(SPS);
    idr.extend_from_slice(PPS);
    idr.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x10]);
    let inter = [0, 0, 0, 1, 0x41, 0x9a, 0x00, 0x20];

    // Four parts of two frames each, exactly as the recorder cuts them.
    let mut body = Vec::new();
    for part in 0..4u64 {
        let base = part * 66;
        let frames = [
            frame(&idr, part == 0, base),
            frame(&inter, false, base + 33),
        ];
        let bytes = muxer
            .build_part(&params, &frames, Duration::from_millis(66), part == 0)
            .await
            .unwrap();
        body.extend_from_slice(&bytes);
    }

    let mut file = tempfile::Builder::new().suffix(".mp4").tempfile().unwrap();
    file.write_all(&init).unwrap();
    file.write_all(&body).unwrap();
    file.flush().unwrap();

    // Count *packets*, which ffprobe reports without decoding, and assert on
    // a parsed integer. An earlier version of this test asserted
    // `csv.contains('8')` against a CSV that also carried the height 480, so
    // it passed with one part, and passed with the fragment body omitted
    // altogether — it only ever proved the `moov` in the init segment was
    // readable.
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height,nb_read_packets",
            "-count_packets",
            "-of",
            "csv=p=0",
            file.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ffprobe rejected the multi-fragment segment: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let csv = String::from_utf8_lossy(&out.stdout);
    let fields: Vec<&str> = csv.trim().split(',').collect();
    assert_eq!(fields[0], "h264", "expected an h264 track, got {csv}");
    assert_eq!(fields[1], "640", "{csv}");
    assert_eq!(fields[2], "480", "{csv}");
    let packets: usize = fields[3]
        .parse()
        .unwrap_or_else(|_| panic!("ffprobe reported no packet count: {csv}"));
    assert_eq!(
        packets, 8,
        "all 8 frames across the 4 fragments must be readable, got {packets} ({csv})"
    );

    // ...and the file really does carry four `moof` boxes, so a regression
    // that emitted one fragment could not satisfy the packet count by
    // accident.
    let body_bytes = std::fs::read(file.path()).unwrap();
    let moofs = body_bytes.windows(4).filter(|w| *w == b"moof").count();
    assert_eq!(moofs, 4, "expected 4 fragments, found {moofs}");
}
