//! fMP4 muxer throughput: Annex-B → AVCC repackaging + box assembly
//! ([operations/benchmarks](../../docs/operations/benchmarks.md)).
//!
//! Frame sizes approximate a real 1080p H.264 camera (~40 KB keyframes,
//! ~8 KB inter-frames) so the bytes/second throughput is meaningful; the
//! testkit's tiny synthetic NALs would measure box bookkeeping only.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::time::Duration;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use falcon_stream::{MediaFrame, Mp4SegmentMuxer, SegmentMuxer as _};

const KEYFRAME_BYTES: usize = 40 * 1024;
const DELTA_BYTES: usize = 8 * 1024;

/// One 2 s segment at 30 fps: a keyframe followed by 59 inter-frames.
fn realistic_segment() -> Vec<MediaFrame> {
    let key_body = vec![0x42u8; KEYFRAME_BYTES];
    let delta_body = vec![0x42u8; DELTA_BYTES];
    (0u32..60)
        .map(|seq| {
            let mut frame = testkit::media_frame(seq, seq == 0);
            frame.payload = if seq == 0 {
                testkit::idr_access_unit(&key_body)
            } else {
                testkit::non_idr_access_unit(&delta_body)
            };
            frame
        })
        .collect()
}

fn muxer_benches(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let muxer = Mp4SegmentMuxer::new();
    let params = testkit::stream_parameters();

    c.bench_function("muxer/init_segment", |b| {
        b.iter(|| rt.block_on(muxer.init_segment(black_box(&params))).unwrap());
    });

    let frames = realistic_segment();
    let payload_bytes: u64 = frames.iter().map(|f| f.payload.len() as u64).sum();
    let mut group = c.benchmark_group("muxer/build_segment");
    group.throughput(Throughput::Bytes(payload_bytes));
    group.bench_function("2s_30fps_1080p_shape", |b| {
        b.iter(|| {
            rt.block_on(muxer.build_segment(
                black_box(&params),
                black_box(&frames),
                Duration::from_secs(2),
            ))
            .unwrap()
        });
    });
    group.finish();
}

criterion_group!(benches, muxer_benches);
criterion_main!(benches);
