# Baseline — 2026-12-27, `cpu-budget`, 12-core x86-64 desktop CPU, Linux

The first run of the CPU budget with the real detector, and on the target of
[ADR 0101](/developer/decisions/0101-size-for-a-modern-desktop-cpu/). It
passes.

## Setup

`falcon-bench --scenario cpu-budget --duration 60 --cpus 16-19`, three times,
against a release build with `--features dev-noauth`. The detector is the pinned
YOLO11n INT8 at 320, on the ONNX Runtime the image ships. The cameras are those
of the 2026-12-06 baseline, with ffmpeg 9.1 and mediamtx 1.22.1.

Falcon had four hardware threads to itself. The test cameras ran on four others.
The rest of the machine was busy with other work throughout, so clock speed,
memory and perhaps the threads' sibling threads were shared: on an idle machine
the figures should be no higher.

## Results

| Measure | Run 1 | Run 2 | Run 3 | Budget |
|---|---|---|---|---|
| CPU, share of the 4 threads | 55.2 % | 52.1 % | 54.7 % | ≤ 70 % |
| analysis lag p95 | 0.18 s | 0.20 s | 0.18 s | < 2 s |
| recording gaps | 0 | 0 | 0 | 0 |
| cameras recording | 8 / 8 | 8 / 8 | 8 / 8 | 8 |
| keyframes missing | 0 | 0 | 0 | 0 |
| frames analysed | 40.0 /s | 40.0 /s | 40.0 /s | — |
| analysis shed steps | 0 | 0 | 0 | 0 |
| regions inferred | 2938 | 2788 | 2926 | — |
| inference p95 | 0.060 s | 0.064 s | 0.059 s | — |
| peak RSS | 277 MB | 283 MB | 281 MB | — |

The clips show a moving box, which the detector finds nothing in. So this has
the cost of finding objects, and not that of tracking, storing and alerting on
them, nor of a busy scene.

The same benchmark took 72.4 % on a hosted CI runner, whose four CPUs also ran
the test cameras.
