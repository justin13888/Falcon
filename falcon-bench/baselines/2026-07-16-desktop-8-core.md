# Baseline — 2026-07-16, 8-core x86-64 desktop CPU, Linux

`cargo bench -p falcon-bench -- --quick` (criterion quick mode; treat as
indicative, re-run without `--quick` for publishable numbers). Baselines are
per-machine and hand-recorded ([benchmarks](../../docs/contributing/benchmarks.md)).

| Bench | Time (median) | Throughput |
|---|---|---|
| `muxer/init_segment` | 199 ns | — |
| `muxer/build_segment/2s_30fps_1080p_shape` | 179 µs | 2.72 GiB/s |
| `encryption/seal/1MiB` | 514 µs | 1.90 GiB/s |
| `encryption/open/1MiB` | 500 µs | 1.95 GiB/s |
| `encryption/seal/8MiB` | 9.32 ms | 858 MiB/s |
| `encryption/open/8MiB` | 4.03 ms | 1.94 GiB/s |
| `hls/ingest_event_steady_window` | 390 ns | — |
| `hls/media_playlist_render` | 1.77 µs | — |
| `event_bus/publish_and_drain/1` | 40.7 µs | (64 events) |
| `event_bus/publish_and_drain/8` | 69.1 µs | (64 events × 8 subs) |
| `event_bus/publish_and_drain/32` | 169 µs | (64 events × 32 subs) |

Reading: with encryption enabled the cipher sustains ~0.9–1.9 GiB/s per
core — three orders of magnitude above a 1080p camera's ~0.5 MiB/s — and
muxing/HLS/bus costs are sub-millisecond per segment, so per-camera CPU on
edge hardware is dominated by CV inference, not the recording path.

## E2E harness

`cargo run -p falcon-bench --release -- --cameras 2 --fps 30 --duration 12
--queries 30` against `target/release/falcon` (built with
`--features dev-noauth`, filesystem storage on NVMe tmp):

| Measure | Value |
|---|---|
| boot-to-ready (cold / warm) | 52 ms / 52 ms |
| SIGTERM → clean exit (drain) | 50 ms |
| record throughput | 701 frames, 10 segments in 12 s (2 cams × 30 fps synthetic) |
| mean segment upload | 0.15 ms |
| GraphQL p50 / p95 / p99 (recordings, cameras, detectionEvents) | ~0.18 / 0.21 / 0.23 ms |
| average CPU during recording | 0.1 % |
| peak RSS | 19 MiB |
