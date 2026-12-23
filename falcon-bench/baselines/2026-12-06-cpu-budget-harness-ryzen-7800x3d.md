# Baseline — 2026-12-06, `cpu-budget` harness, AMD Ryzen 7 7800X3D (Linux 7.3.4, Fedora 45)

The first run of the `cpu-budget` release gate
([ADR 0011](/developer/decisions/0011-cpu-only-analysis/)). **This is a
harness baseline, not the budget's.** The detector was a YOLO-shaped
stand-in: a zero-weight 8x8 stride-8 convolution with output
`[N,84,1600]`. It exercises every stage — the substream sessions, the
persistent decoders, motion regions, the shared scheduler and its batching,
the tracker, and recording — but its inference costs far less than
YOLO11n INT8. The run proves that the gate measures what it claims and that
everything except real inference fits. The budget baseline needs the real
model (issue #37) on the target i5-6500.

## Setup

`target/release/falcon-bench --scenario cpu-budget --duration 60` against
`target/release/falcon` (built with `--features dev-noauth`). ONNX Runtime
1.23.2 came from the NuGet package the image ships, and mediamtx was
1.22.1. 8 cameras each publish two looped ffmpeg streams from 60 s clips
with no B-frames: 1080p and 640x360, 15 fps, GOP 30, a static background
crossed by one moving box. Falcon was pinned with `taskset -c 0-3`. Analysis
ran at the default 5 fps, a 320 input, batches of up to 4, and 3 intra-op
threads (the 4 pinned cores minus one). Measured over 60 s after a
15 s warm-up.

## Results

| Measure | Value | Budget |
|---|---|---|
| CPU, share of the 4 pinned cores | 14.4 % | ≤ 70 % |
| analysis lag p95 (receipt → inference done) | 0.037 s | < 2 s |
| recording gaps | 0 | 0 |
| cameras recording in the window | 8 / 8 | 8 |
| keyframes dropped (`falcon_keyframes_lagged_total`) | 0 | 0 |
| frames analysed | 40.0 /s (8 × 5 fps) | — |
| frames shed while a request was in flight | 335 | — |
| access units dropped by the feeds | 0 | — |
| regions inferred | 2428 | — |
| stand-in inference p95 | 0.016 s | — |
| peak RSS | 155 MiB | — |

Reading: decoding 8 substreams continuously, finding motion regions and
recording 8 main streams together cost about 0.6 of a core on this CPU.
That leaves the rest of the 70 % for real inference. The shed frames are a
camera's next sample arriving while its previous request is still queued
behind the other cameras' requests. That is the intended one-in-flight
backpressure: nothing queued up, and lag stayed flat.
