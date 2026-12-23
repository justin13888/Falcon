//! The live path's hot path ([operations/benchmarks]): muxing a camera's
//! frames into parts, and rendering the playlist every viewer reloads per
//! part.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::time::Duration;

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use falcon_core::CameraId;
use falcon_live::{LiveConfig, StreamKind, live_stream};
use falcon_media::fixtures::h265;
use falcon_media::{FrameKind, LiveFrameSink as _, MediaFrame, StreamParameters, VideoCodec};
use tokio_util::sync::CancellationToken;

const LOW_LATENCY: LiveConfig = LiveConfig {
    part: Some(Duration::from_millis(250)),
    on_demand: false,
};

fn annexb(nal: &[u8]) -> Bytes {
    [&[0, 0, 0, 1], nal].concat().into()
}

/// Four seconds of 25 fps video at about 1.6 Mbit/s.
fn frames() -> Vec<MediaFrame> {
    (0..100u64)
        .map(|i| {
            let at = Duration::from_millis(i * 40);
            let is_keyframe = i % 50 == 0;
            let mut nal = vec![0xaf; 8_000];
            nal[0] = if is_keyframe { 0x28 } else { 0x02 };
            nal[1] = 1;
            MediaFrame {
                payload: annexb(&nal),
                kind: FrameKind::Video(VideoCodec::H265),
                pts: at,
                dts: at,
                is_keyframe,
                received_at: jiff::Timestamp::UNIX_EPOCH + at,
            }
        })
        .collect()
}

fn hls_benches(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let params = StreamParameters {
        video_codec: Some(VideoCodec::H265),
        vps: vec![annexb(&h265::VPS)],
        sps: vec![annexb(&h265::SPS)],
        pps: vec![annexb(&h265::PPS)],
        ..StreamParameters::default()
    };
    let frames = frames();
    let mux = || {
        let (stream, feed, mut muxer) = live_stream(CameraId::new(), StreamKind::Sub, LOW_LATENCY);
        feed.session_started(&params);
        for frame in &frames {
            feed.frame(frame);
        }
        drop(feed);
        rt.block_on(muxer.run(CancellationToken::new()));
        stream
    };

    c.bench_function("hls/live_mux_4s", |b| b.iter(|| black_box(mux())));

    let stream = mux();
    c.bench_function("hls/live_playlist_render", |b| {
        b.iter(|| black_box(rt.block_on(stream.media_playlist(None, None))));
    });
}

criterion_group!(benches, hls_benches);
criterion_main!(benches);
