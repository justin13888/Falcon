//! Event-bus fan-out: publish cost and end-to-end delivery to N subscribers
//! ([operations/benchmarks](../../docs/operations/benchmarks.md)). Every
//! segment, detection, and state change crosses this bus; subscribers are
//! HLS assemblers and GraphQL subscriptions.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use falcon_core::{
    BroadcastEventBus, CameraId, Event, EventBus as _, EventPayload, RecordingId, SegmentId,
    SegmentWrittenEvent,
};
use futures::StreamExt as _;

fn segment_event() -> Event {
    Event::new(EventPayload::SegmentWritten(SegmentWrittenEvent {
        camera_id: CameraId::new(),
        recording_id: RecordingId::new(),
        segment_id: SegmentId::new(),
        sequence: 1,
        duration_seconds: 2.0,
        size_bytes: 1_500_000,
        storage_key: "cameras/bench/segments/recording-bench/seg-00000001.m4s".into(),
    }))
}

fn event_bus_benches(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let mut group = c.benchmark_group("event_bus/publish_and_drain");
    for subscribers in [1usize, 8, 32] {
        group.bench_with_input(
            BenchmarkId::from_parameter(subscribers),
            &subscribers,
            |b, &n| {
                b.iter(|| {
                    rt.block_on(async {
                        let bus = BroadcastEventBus::new(2_048);
                        let mut streams: Vec<_> = (0..n).map(|_| bus.subscribe()).collect();
                        for _ in 0..64 {
                            bus.publish(black_box(segment_event()));
                        }
                        drop(bus);
                        for stream in &mut streams {
                            let mut received = 0u32;
                            while stream.next().await.is_some() {
                                received += 1;
                            }
                            assert_eq!(received, 64);
                        }
                    });
                });
            },
        );
    }
    group.finish();
}

criterion_group!(benches, event_bus_benches);
criterion_main!(benches);
