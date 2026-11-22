//! Build a playable fMP4 init + media segment with the in-process muxer.
//!
//! ```text
//! cargo run -p falcon-stream --example fmp4_segment -- /tmp/out
//! ffprobe /tmp/out/init.mp4        # or: cat init.mp4 seg-1.m4s > play.mp4
//! ```
//!
//! Falcon writes fragmented MP4 with hand-written box arithmetic rather
//! than shelling out to ffmpeg ([stream/recording.md] D3, [philosophy.md]
//! T2): remuxing already-encoded access units is bounded, well-specified
//! work, and a subprocess per camera is a process-management problem the
//! design does not want. This example is the smallest thing that exercises
//! that path.
//!
//! Two things it makes concrete:
//!
//! 1. **Init and media segments are separate**, which is what lets HLS
//!    reference one init map across many segments and what makes a
//!    mid-stream parameter-set change a *new recording* rather than a
//!    corrupt file.
//! 2. **Nothing is transcoded.** The access units go in and come out
//!    inside `mdat` untouched; the muxer only writes the boxes around them.
//!
//! The payloads here are synthetic, so a decoder will not render pictures:
//! `ffprobe` reads the stream as `h264 / avc1 / 1280x720` and then warns
//! `sps_id out of range`, because the SPS is a placeholder rather than a
//! real parameter set. The container structure is what is being
//! demonstrated. Point it at real access units and the output plays.

use std::path::PathBuf;
use std::time::Duration;

use bytes::{BufMut as _, Bytes, BytesMut};
use falcon_stream::{
    FrameKind, MediaFrame, Mp4SegmentMuxer, SegmentMuxer, StreamParameters, VideoCodec,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out: PathBuf = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "fmp4-example".to_owned())
        .into();
    std::fs::create_dir_all(&out)?;

    let muxer = Mp4SegmentMuxer::new();
    let params = params();

    // The init segment: ftyp + moov, carrying the codec configuration the
    // player needs before any media arrives.
    let init = muxer.init_segment(&params).await?;
    std::fs::write(out.join("init.mp4"), &init)?;
    println!("init.mp4  {} bytes ({})", init.len(), muxer.content_type());

    // One media segment: a keyframe-aligned run of access units. The
    // recorder cuts these on keyframe boundaries at `segment_duration`.
    let frames = frames(30, 30);
    let segment = muxer
        .build_segment(&params, &frames, Duration::from_secs(1))
        .await?;
    std::fs::write(out.join("seg-1.m4s"), &segment)?;
    println!("seg-1.m4s {} bytes, {} frames", segment.len(), frames.len());

    let payload_bytes: usize = frames.iter().map(|f| f.payload.len()).sum();
    println!(
        "container overhead {} bytes over {payload_bytes} bytes of access units",
        segment.len().saturating_sub(payload_bytes)
    );
    println!("\nwrote {}", out.display());
    println!("play with:  cat init.mp4 seg-1.m4s > play.mp4 && ffplay play.mp4");
    Ok(())
}

fn params() -> StreamParameters {
    StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![annexb(0x67, &[0x42, 0x00, 0x1f])],
        pps: vec![annexb(0x68, &[0xce, 0x3c, 0x80])],
        vps: Vec::new(),
        width: Some(1280),
        height: Some(720),
        framerate: Some(30.0),
        audio: None,
    }
}

/// `count` frames at 30 fps with a keyframe every `keyframe_every`.
fn frames(count: u32, keyframe_every: u32) -> Vec<MediaFrame> {
    (0..count)
        .map(|i| {
            let keyframe = i % keyframe_every == 0;
            // 5 for a non-IDR slice, 1 for an IDR -- the NAL types the
            // muxer inspects to decide sample flags.
            let payload = annexb(if keyframe { 0x65 } else { 0x41 }, &i.to_be_bytes());
            let pts = Duration::from_millis(u64::from(i) * 1000 / 30);
            MediaFrame {
                payload,
                kind: FrameKind::Video(VideoCodec::H264),
                pts,
                dts: pts,
                is_keyframe: keyframe,
                received_at: jiff::Timestamp::now(),
            }
        })
        .collect()
}

/// One Annex-B NAL: a 4-byte start code, the header byte, then the body.
fn annexb(header: u8, body: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(5 + body.len());
    buf.put_u32(1);
    buf.put_u8(header);
    buf.put_slice(body);
    buf.freeze()
}
