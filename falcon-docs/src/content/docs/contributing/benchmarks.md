---
title: "Benchmarks"
status: draft
---

```bash
cargo bench -p falcon-bench                      # hot paths: muxer, encryption, playlists, event bus
cargo build --release -p falcon-server --features dev-noauth
cargo run --release -p falcon-bench -- --scenario all
```

The second kind starts the real binary with test cameras, and prints a JSON
report.

| Scenario | Measures |
| --- | --- |
| `record-throughput` | segments a second, and the time to store them |
| `api-search` | latency of the list operations |
| `boot-to-ready` | start and stop |
| `crash-recovery` | restart and lost footage after repeated `SIGKILL` |
| `cpu-budget` | the release gate, below |

Only `cpu-budget` measures analysis: the other scenarios' test cameras send no
decodable video.

Results are recorded by hand in `falcon-bench/baselines/`, one file per
machine. **Only `cpu-budget` can fail a build**: shared CI machines are too
noisy for the rest.

`crash-recovery` says nothing about power cuts. The kernel still writes what a
killed process left behind.

## The CPU budget

`mise run bench:cpu-budget` runs 8 cameras at 1080p with 640x360 substreams,
pinned to 4 cores. It fails unless:

- CPU use is at most 70% (90% in CI, whose machines are slower);
- frames are analysed, and 95% of the results come within 2 s;
- no footage is missing, and no camera is analysed less often.

The 70% is for [the target](../operations/sizing.md#cpu-and-memory). Measure it
there before a stable release, on cores nothing else uses, and add a baseline:

```bash
FALCON_BENCH_ARGS="--cpus 16-19" mise run bench:cpu-budget
```
