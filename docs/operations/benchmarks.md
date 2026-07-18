# Benchmarks

**Owns:** `falcon-bench/*` (crate manifest, benches, e2e harness, baselines), `.github/workflows/bench.yml`
**Related:** [testing.md](testing.md) (test conventions the harness reuses), [deployment.md](deployment.md) (release profile), [../stream/recording.md](../stream/recording.md), [../storage/encryption.md](../storage/encryption.md), [../configuration.md](../configuration.md) (`synthetic://` cameras)

## Purpose

Validate, with in-repo and re-runnable measurements, that Falcon meets its
production requirements on the hardware it will actually run on: recording
throughput, search latency, restart/recovery time, peak memory, and CPU.
Two layers: criterion micro-benchmarks over the per-segment hot paths, and
an end-to-end harness that drives the compiled release binary the way a
deployment would.

## Design

### Layer 1 — criterion micro-benchmarks (`falcon-bench/benches/`)

Compiled under the release-based `bench` profile; run with
`cargo bench -p falcon-bench` (append `-- --quick` for a fast indicative
pass). The crate's lib target sets `bench = false` so criterion CLI flags
reach the bench targets.

| Bench | Measures | Why it bounds production behavior |
|---|---|---|
| `muxer/init_segment`, `muxer/build_segment/2s_30fps_1080p_shape` | fMP4 box assembly + Annex-B→AVCC repackaging over a realistic 60-frame segment (~40 KB key / ~8 KB delta frames) | runs once per segment per camera |
| `encryption/{seal,open}/{1,4,8}MiB` | XChaCha20-Poly1305 + HKDF subkey derivation at segment sizes | every recorded byte passes through `seal` once |
| `hls/ingest_event_steady_window`, `hls/media_playlist_render` | window advance per `SegmentWritten`; playlist render per client poll | the per-event and per-request HLS costs |
| `event_bus/publish_and_drain/{1,8,32}` | 64-event fan-out to N subscribers | every segment/detection/state change crosses the bus |

### Layer 2 — e2e harness (`falcon-bench/src/main.rs`)

A clap binary that spawns the **compiled release `falcon` binary as a
child process** — out-of-process is deliberate: true boot path, true RSS,
true drain behavior. It generates a temp config (testkit `ConfigBuilder`)
with N `synthetic://cam?fps=F` cameras, filesystem storage in a temp root
(or `--data-dir` for on-device runs), `dev-noauth`, and a split metrics
bind it scrapes for counters.

Scenarios (`falcon-bench run --scenario <name>`):

| Scenario | Measures | Source |
|---|---|---|
| `record-throughput` | segments/s, frames recorded/skipped, upload latency over N cameras × T seconds | `/metrics` (`falcon_recorder_*`, `falcon_storage_put_seconds`) |
| `graphql-search` | p50/p95/p99 of `recordings` / `detectionEvents` queries over seeded rows | timed reqwest calls |
| `boot-to-ready` | spawn → `/health/ready` 200 (cold + warm DB); SIGTERM → exit (drain) | wall clock |
| `cv` | keyframes processed/s, detection events, mean + p50/p95/p99 of whole-keyframe pipeline latency and per-detector inference latency, over N cameras × T seconds with detection enabled | `/metrics` (`falcon_cv_keyframes_processed_total`, `falcon_cv_detection_events_total`, `falcon_cv_keyframe_errors_total`, histograms `falcon_cv_keyframe_total_seconds` + `falcon_cv_detect_seconds`) |
| `resources` | peak RSS (`/proc/<pid>/status` VmHWM), average CPU % (utime+stime deltas) | sampled during every scenario |

The `cv` scenario is **model-gated** (A2): it drives the binary with
`detection.enabled = true` and `detection.model_path` pointed at
`$FALCON_BENCH_YOLO_MODEL` (via the `FALCON_*` env overlay — the harness also
strips that var from the child's environment so figment's `deny_unknown_fields`
never sees the harness-private name), and reports the `falcon_cv_*` counters the
running process publishes. If `FALCON_BENCH_YOLO_MODEL` is unset or does not
point at a file, the scenario is skipped (no server spawned) and reported as
`{"skipped": true, "reason": …}`; the latency histograms report `null` when the
window produced no observations. `all` always includes `cv`, which may resolve
to that skip stub — the harness still exits 0.

Output: a JSON report on stdout (schema pinned in the harness's `--help`
and kept stable) plus a human-readable table on stderr. **No thresholds
and no gating in v1** — numbers are recorded, not judged.

### Report schema (`falcon-bench/v1`)

The top-level document is `{ schema, recorded_at, config, results }`. Each
requested scenario contributes one key under `results`: `boot_to_ready`,
`record_throughput`, `graphql_search`, and `cv`. Every `cv` body carries a
`skipped` boolean:

- **Skipped** (`FALCON_BENCH_YOLO_MODEL` unset / not a file):
  `{"skipped": true, "reason": "<why>"}` — no measurement fields.
- **Ran** (`skipped: false`): `model_path`, `elapsed_seconds`,
  `keyframes_processed`, `keyframes_per_second`, `keyframe_errors`,
  `detection_events`, `mean_keyframe_seconds`, `mean_detect_seconds`,
  `avg_cpu_percent`, `peak_rss_bytes`, plus `keyframe_seconds` and
  `detect_seconds` — each either `{p50_seconds, p95_seconds, p99_seconds}`
  (PromQL `histogram_quantile` interpolation over the exposed `_bucket` series,
  aggregated across label sets) or `null` when the histogram is empty.

### Baselines

`falcon-bench/baselines/*.md` holds hand-recorded per-machine results
(date + hardware in the filename). Baselines are committed so regressions
are visible in review; they are never asserted in CI.

### CI (`.github/workflows/bench.yml`)

`workflow_dispatch` + nightly schedule: builds release, runs the
micro-benches in `--quick` mode and a reduced e2e pass (2 cameras, 30 s),
uploads the JSON report as an artifact. **Informational only** — shared
runners are far too noisy to gate on; authoritative numbers come from
on-device runs of the same commands.

## Decisions

- **D1 — Separate `falcon-bench` crate, not a testkit extension.** testkit
  is a fixtures *library* consumed by unit tests everywhere; benches need
  bench targets, a binary, and criterion — none of which should ride on
  every test build. Nothing depends on falcon-bench. Rejected: criterion
  benches scattered per-crate (no one place to run/compare).
- **D2 — E2E drives the real binary out-of-process.** `run_server` is
  `pub(crate)`, and in-process measurement would miss boot, RSS, and drain
  reality anyway. The harness reuses the exact mechanism of the existing
  smoke test (`CARGO_BIN_EXE`-style spawn + HTTP polling,
  [testing.md](testing.md)).
- **D3 — Metrics-scrape over instrumenting the harness.** Throughput
  numbers come from Falcon's own Prometheus counters, so the benchmark
  measures what operators will actually see, and the harness stays a thin
  driver.
- **D4 — CI benches are informational, never gating.** Threshold-gating on
  shared runners produces flaky reds that train people to ignore CI.
  Regression detection = comparing committed baselines from stable
  hardware.

## Assumptions

- **A1** — The synthetic ingest's cadence is a faithful stand-in for
  camera load on the recording path (same frame contract, PTS-based cuts);
  it does not exercise RTSP demuxing, which is bounded by network, not
  CPU.
- **A2** — CV benchmarking is model-gated like the CV tests
  ([testing.md](testing.md)): the `cv` scenario runs only when
  `FALCON_BENCH_YOLO_MODEL` points at a real ONNX file, else it is
  skipped and reported as such.

## Current deviations

None.
