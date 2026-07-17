//! HLS assembler hot path: window ingest and media-playlist rendering
//! ([operations/benchmarks](../../docs/operations/benchmarks.md)). Both run
//! on every `SegmentWritten` event / playlist poll respectively, per camera.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::sync::Arc;

use criterion::{Criterion, criterion_group, criterion_main};
use falcon_core::{CameraId, RecordingId, SegmentId, SegmentWrittenEvent};
use falcon_stream::HlsAssembler;

fn hls_benches(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let infra = rt.block_on(testkit::TestInfra::new()).unwrap();
    let camera_id = CameraId::new();
    let recording_id = RecordingId::new();
    let assembler = Arc::new(HlsAssembler::new(
        camera_id,
        infra.storage.clone(),
        infra.repos.segments.clone(),
        infra.repos.recordings.clone(),
        2,
        12,
    ));

    let event = |sequence: u64| SegmentWrittenEvent {
        camera_id,
        recording_id,
        segment_id: SegmentId::new(),
        sequence,
        duration_seconds: 2.0,
        size_bytes: 1_500_000,
        storage_key: format!(
            "cameras/{camera_id}/segments/recording-{recording_id}/seg-{sequence:08}.m4s"
        ),
    };
    // Pre-fill the window to steady state.
    for seq in 0..12 {
        assembler.ingest_event(&event(seq));
    }

    let mut seq = 12u64;
    c.bench_function("hls/ingest_event_steady_window", |b| {
        b.iter(|| {
            assembler.ingest_event(black_box(&event(seq)));
            seq += 1;
        });
    });

    c.bench_function("hls/media_playlist_render", |b| {
        b.iter(|| black_box(assembler.media_playlist()));
    });
}

criterion_group!(benches, hls_benches);
criterion_main!(benches);
