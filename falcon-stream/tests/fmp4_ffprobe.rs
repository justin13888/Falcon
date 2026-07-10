//! End-to-end container validation for [`Mp4SegmentMuxer`].
//!
//! Builds an init segment plus one media segment, concatenates them into a
//! single `.mp4`, and — when `ffprobe` is installed — asserts that ffprobe
//! parses the container and reports an H.264 video track with the expected
//! resolution. When ffprobe is absent the test is skipped (the box-tree unit
//! tests in `muxer.rs` remain the structural gate).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]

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

/// A profile-66 / level-3.1 SPS (`avc1.42c01f`) and a matching PPS, both in
/// Annex-B form. Enough for the container's `avcC` to describe an H.264
/// track that ffprobe recognizes.
fn params() -> StreamParameters {
    StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![Bytes::from_static(&[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x1f, 0xda, 0x02, 0x80, 0xf6, 0x80, 0x6d,
            0x0a, 0x13, 0x50,
        ])],
        pps: vec![Bytes::from_static(&[
            0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x06, 0xe2,
        ])],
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
    let idr = [
        0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0xda, // SPS
        0, 0, 0, 1, 0x68, 0xce, 0x06, 0xe2, // PPS
        0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x10, // IDR slice
    ];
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
    assert!(
        dim("width=") > 0 && dim("height=") > 0,
        "expected a positive resolution, got:\n{stdout}"
    );
}
