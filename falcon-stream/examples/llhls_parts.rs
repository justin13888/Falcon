//! Cut one segment into LL-HLS parts and prove the segment is exactly them.
//!
//! ```text
//! cargo run -p falcon-stream --example llhls_parts -- /tmp/parts
//! cat /tmp/parts/init.mp4 /tmp/parts/segment-as-stored.m4s > /tmp/parts/play.mp4
//! ```
//!
//! Low-latency HLS works by publishing a segment's *parts* before the
//! segment itself exists ([stream/hls.md] `EXT-X-PART`). What makes that
//! safe is that the recorder stores a segment as **the concatenation of the
//! parts it published** — not as a second, separate encoding. A player that
//! follows the live edge through parts and one that fetches the finished
//! segment therefore decode identical media, with no drift between the two
//! paths.
//!
//! For contrast this example also builds the same frames as a *single*
//! fragment, the shape a segment had before parts existed. That form is a
//! few hundred bytes smaller — one `moof` header instead of one per part —
//! and is what a segment short enough to fit in a single part still looks
//! like. It is a different encoding of the same media, which is exactly why
//! the recorder stores the concatenation rather than re-muxing.
//!
//! The second thing it makes concrete is where parts *live*. Falcon
//! publishes them from memory and writes only the finished segment, so
//! turning low latency on costs a host no additional disk writes at all
//! ([operations/host-setup.md] "Write budget"). This example writes the
//! parts out purely so you can look at them.
//!
//! As in `fmp4_segment`, the payloads are synthetic: `ffprobe` will read the
//! container structure and then complain about the placeholder SPS. The box
//! arithmetic is what is on show.

use std::path::PathBuf;
use std::time::Duration;

use bytes::{BufMut as _, Bytes, BytesMut};
use falcon_stream::{
    FrameKind, MediaFrame, Mp4SegmentMuxer, SegmentMuxer, StreamParameters, VideoCodec,
};
use jiff::Timestamp;

/// Four parts of ~250 ms each make up one ~1 s segment.
const PART_COUNT: usize = 4;
const FRAMES_PER_PART: usize = 8;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out: PathBuf = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "llhls-parts-example".to_owned())
        .into();
    std::fs::create_dir_all(&out)?;

    let params = params();
    let frames: Vec<MediaFrame> = (0..PART_COUNT * FRAMES_PER_PART)
        .map(|i| frame(i, i == 0))
        .collect();
    let part_duration = Duration::from_millis(250);

    // The part path: one muxer, cut into parts. Only the first part opens
    // the segment with a `styp`; the rest are bare moof+mdat continuations,
    // which is what makes them concatenable.
    let part_muxer = Mp4SegmentMuxer::new();
    part_muxer.init_segment(&params).await?;
    let mut concatenated = Vec::new();
    for (index, chunk) in frames.chunks(FRAMES_PER_PART).enumerate() {
        let part = part_muxer
            .build_part(&params, chunk, part_duration, index == 0)
            .await?;
        std::fs::write(out.join(format!("part-{index}.m4s")), &part)?;
        println!(
            "part-{index}.m4s  {:>6} bytes  independent={}",
            part.len(),
            index == 0
        );
        concatenated.extend_from_slice(&part);
    }

    // For contrast: the same frames as one fragment, on a fresh muxer so
    // both sides start from the same fragment counter and tfdt origin. This
    // is *not* what gets stored when parts are in play.
    let whole_muxer = Mp4SegmentMuxer::new();
    let init = whole_muxer.init_segment(&params).await?;
    std::fs::write(out.join("init.mp4"), &init)?;
    let segment = whole_muxer
        .build_segment(&params, &frames, part_duration * PART_COUNT as u32)
        .await?;
    std::fs::write(out.join("segment-single-fragment.m4s"), &segment)?;
    std::fs::write(out.join("segment-as-stored.m4s"), &concatenated)?;

    println!();
    println!(
        "stored segment (parts concatenated) {:>6} bytes",
        concatenated.len()
    );
    println!(
        "single-fragment form, for contrast   {:>6} bytes",
        segment.len()
    );
    println!();
    println!(
        "The stored segment is {} bytes larger than the single-fragment \
         form: that is the {} extra `moof` headers, one per continuation \
         part. The *media* is identical — every access unit appears once, \
         in order, in both. The recorder writes the concatenation, so the \
         bytes a catch-up fetch receives are literally the bytes the live \
         edge already served.",
        concatenated.len().saturating_sub(segment.len()),
        PART_COUNT - 1
    );
    println!();
    println!("Playlist rows this would produce:");
    for index in 0..PART_COUNT {
        let independent = if index == 0 { ",INDEPENDENT=YES" } else { "" };
        println!(
            "  #EXT-X-PART:DURATION={:.3},URI=\"parts/0.{index}.m4s?rec=<id>\"{independent}",
            part_duration.as_secs_f64()
        );
    }
    println!("  #EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"parts/0.{PART_COUNT}.m4s?rec=<id>\"");
    Ok(())
}

/// Placeholder H.264 parameter sets — enough for the muxer to build an
/// `avcC`, not enough for a decoder to render pictures.
fn params() -> StreamParameters {
    StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![Bytes::from_static(&[0x67, 0x42, 0xc0, 0x1f, 0x00, 0x00])],
        pps: vec![Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80])],
        vps: Vec::new(),
        width: Some(1280),
        height: Some(720),
        framerate: Some(32.0),
        audio: None,
    }
}

/// One synthetic access unit at ~32 fps, Annex-B framed.
fn frame(index: usize, is_keyframe: bool) -> MediaFrame {
    let mut payload = BytesMut::new();
    payload.put_slice(&[0, 0, 0, 1]);
    payload.put_u8(if is_keyframe { 0x65 } else { 0x41 });
    payload.put_slice(&[0xde, 0xad, 0xbe, 0xef]);
    payload.put_u8(index as u8);
    let at = Duration::from_millis(index as u64 * 31);
    MediaFrame {
        payload: payload.freeze(),
        kind: FrameKind::Video(VideoCodec::H264),
        pts: at,
        dts: at,
        is_keyframe,
        received_at: Timestamp::now(),
    }
}
