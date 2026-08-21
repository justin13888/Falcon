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
use chrono::Utc;
use falcon_stream::{
    FrameKind, MediaFrame, Mp4SegmentMuxer, SegmentMuxer, StreamParameters, VideoCodec,
    codec_info_from_init,
};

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
    }
}

fn frame(payload: &[u8], is_key: bool, ms: u64) -> MediaFrame {
    MediaFrame {
        payload: Bytes::copy_from_slice(payload),
        kind: FrameKind::Video(VideoCodec::H264),
        pts: Duration::from_millis(ms),
        dts: Duration::from_millis(ms),
        is_keyframe: is_key,
        received_at: Utc::now(),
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
            received_at: Utc::now(),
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
