---
title: "Benchmarks"
status: draft
---

**Owns:** `falcon-bench/*` (crate manifest, benches, e2e harness, baselines), `.github/workflows/nightly.yml`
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
| `encryption/{seal,open}/{1,4,8}MiB` | envelope seal/open (XChaCha20-Poly1305 under a cached data key) at segment sizes | every recorded byte passes through `seal` once |
| `hls/ingest_event_steady_window`, `hls/media_playlist_render` | window advance per `SegmentWritten`; playlist render per client poll | the per-event and per-request HLS costs |
| `event_bus/publish_and_drain/{1,8,32}` | 64-event fan-out to N subscribers | every segment/detection/state change crosses the bus |

### Layer 2 — e2e harness (`falcon-bench/src/main.rs`)

A clap binary that spawns the **compiled release `falcon` binary as a
child process** — out-of-process is deliberate: true boot path, true RSS,
true drain behavior. It generates a temp config (testkit `ConfigBuilder`)
with N `synthetic://cam?fps=F` cameras, filesystem storage in a temp root
(or `--data-dir` for on-device runs), `dev-noauth`, and a split metrics
bind it scrapes for counters.

Scenarios (`falcon-bench --scenario <name>`):

| Scenario | Measures | Source |
|---|---|---|
| `record-throughput` | segments/s, frames recorded/skipped, append latency, chunks sealed (one backend write each) and seal latency over N cameras × T seconds | `/metrics` (`falcon_recorder_*` incl. `falcon_recorder_segment_append_seconds`, `falcon_recorder_chunk_seal_seconds`) |
| `api-search` | p50/p95/p99 of the cameras, recordings and detections lists over seeded rows | timed reqwest calls |
| `boot-to-ready` | spawn → `/readyz` 200 (cold + warm DB); SIGTERM → exit (drain) | wall clock |
| `cv` | keyframes processed/s, detection events, mean + p50/p95/p99 of whole-keyframe pipeline latency and per-detector inference latency, over N cameras × T seconds with detection enabled | `/metrics` (`falcon_cv_keyframes_processed_total`, `falcon_cv_detection_events_total`, `falcon_cv_keyframe_errors_total`, histograms `falcon_cv_keyframe_total_seconds` + `falcon_cv_detect_seconds`) |
| `crash-recovery` | crash-to-ready time distribution, DB integrity, storage/DB divergence over N repeated SIGKILLs under recording load | wall clock + `PRAGMA quick_check` + row/object reconciliation |
| `cpu-budget` | the release gate ([ADR 0011](/developer/decisions/0011-cpu-only-analysis/)): 8 mediamtx-looped 1080p cameras with 640x360 substreams on 4 `taskset`-pinned cores; fails unless CPU ≤ 70%, analysis lag p95 < 2 s, no recording gaps, no keyframe missing from the recorder (a segment longer than one GOP), no frame dropped on the record path and no camera's analysis rate lowered ([ADR 0062](/developer/decisions/0062-shed-analysis-rate-while-results-stay-late/)). `--cpu-quota PERCENT` adds a cgroup quota through `systemd-run --user --scope` to emulate slower cores. Not part of `all`; exits 1 on failure. Needs `ffmpeg`, `mediamtx`, `taskset` and ONNX Runtime; `mise run bench:cpu-budget` installs the pinned detector with `falcon models fetch` unless `FALCON_BENCH_YOLO_MODEL` names another | `/proc` CPU ticks, `falcon_vision_analysis_lag_seconds`, `falcon_vision_analysis_shed_steps`, segment rows, `falcon_ingest_invalid_frames_total` |

Resource metrics are not a selectable scenario: peak RSS
(`/proc/<pid>/status` VmHWM) and average CPU % (utime+stime deltas) are
sampled while the load-bearing scenarios run and land inside their result
blocks (`peak_rss_bytes` / `avg_cpu_percent` in `record_throughput` and
`cv`).

#### `crash-recovery`

Validates the reliability targets in
[backup-restore.md](backup-restore.md): crash-to-ready ≤ 30 s and footage
loss bounded by one in-flight segment per camera (≤ `max_segment_duration`
= 8 s).

Per iteration, `iterations` times (default `5`):

1. Spawn the release binary against a **persistent** `--data-dir` reused
   across iterations (the whole point is that state survives), N
   `synthetic://cam?fps=F` cameras, filesystem storage, `dev-noauth`.
2. Poll `/readyz` until 200; record `ready_seconds` from spawn.
3. Record for `steady_seconds` (default `20`) so several segments per
   camera are written and one is in flight per camera at kill time.
4. Snapshot the expected state: `segments` row count and the object count
   under the storage root.
5. **`SIGKILL`** the child (not SIGTERM — a graceful drain is what
   `boot-to-ready` already measures; this scenario exists to skip it).
6. Reconcile with the process down: run `PRAGMA quick_check(1)` against
   the database file and assert the single `ok` row; count
   rows-without-bytes and bytes-without-rows against the storage root.
7. Loop back to step 1; the restart in the next iteration's step 2
   supplies that iteration's `ready_seconds`.

Assertions, all recorded rather than gating (D4) — a violated bound
appears as a `false` in the report and a red line in the stderr table, and
the harness still exits 0:

| Assertion | Bound |
|---|---|
| `ready_seconds` after every kill | ≤ 30 s ([backup-restore.md](backup-restore.md)) |
| `quick_check` | the single row `ok`, every iteration |
| `rows_without_bytes` | ≤ N (sealed `chunks` rows vs `*.chunk` objects; one in-flight seal per camera) |
| `bytes_without_rows` | ≤ N (same bound, other direction) |

Both divergence directions are tolerated by design
([backup-restore.md](backup-restore.md)) — the scenario bounds their
*magnitude*, which is what the loss target actually claims.

Config follows the existing per-scenario conventions
(`falcon-bench --scenario crash-recovery` — this page previously wrote
`falcon-bench run --scenario …`, but the harness has no `run` subcommand;
the flag form is the real CLI): `--cameras` and `--fps` are shared flags;
`--iterations` and `--steady-seconds` are crash-recovery-specific and
carry the defaults above. `all` includes the scenario. Iteration 0's cold
boot is not a crash-recovery sample; each iteration's `ready_seconds` is
the restart after *its* kill, so N iterations yield N post-kill samples.

**SIGKILL is not power loss.** The scenario kills a process; the kernel
still owns and flushes the page cache, so every write the application
completed reaches disk. It therefore exercises **none** of: lost disk
writes, a torn or truncated WAL, or reordered writes across an fsync
boundary. A passing `crash-recovery` run is evidence about process-crash
recovery and nothing more, and **must not be cited as power-loss
safety**. The power-loss question is bounded by design, not by this
scenario: the pool runs `synchronous=NORMAL` and the spool is never
fsynced, so a power loss can roll back recent commits and spool bytes,
and boot chunk recovery reconciles every open chunk with the bytes that
survived (adr/0036, D6). VM-level forced reset
(`virsh destroy` / hypervisor power-off between iterations) or
block-layer fault injection (`dm-flakey`, `dm-log-writes` replay) would
still be the right tools to confirm the layers *below* SQLite end to
end — desirable, unimplemented (V2), and no longer load-bearing for the
documented loss bound.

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
`record_throughput`, `api_search`, `cv`, and `crash_recovery`. Every
`cv` body carries a `skipped` boolean:

- **Skipped** (`FALCON_BENCH_YOLO_MODEL` unset / not a file):
  `{"skipped": true, "reason": "<why>"}` — no measurement fields.
- **Ran** (`skipped: false`): `model_path`, `elapsed_seconds`,
  `keyframes_processed`, `keyframes_per_second`, `keyframe_errors`,
  `detection_events`, `mean_keyframe_seconds`, `mean_detect_seconds`,
  `avg_cpu_percent`, `peak_rss_bytes`, plus `keyframe_seconds` and
  `detect_seconds` — each either `{p50_seconds, p95_seconds, p99_seconds}`
  (PromQL `histogram_quantile` interpolation over the exposed `_bucket` series,
  aggregated across label sets) or `null` when the histogram is empty.

`crash_recovery` carries `iterations`, `cameras`, `steady_seconds`, the
aggregate `max_ready_seconds` / `mean_ready_seconds` /
`ready_seconds` `{p50_seconds, p95_seconds, p99_seconds}` (same quantile
shape as `cv`, `null` when `iterations < 2`), `quick_check_failures`
(count), `max_rows_without_bytes`, `max_bytes_without_rows`, plus
`avg_cpu_percent` and `peak_rss_bytes` like every other scenario. Each
assertion also contributes a boolean —
`ready_within_budget`, `integrity_ok`, `divergence_within_bound` — and the
per-iteration detail lands in an `iterations_detail` array of
`{index, ready_seconds, quick_check, rows_without_bytes, bytes_without_rows}`.
Booleans report; they do not gate (D4).

### Baselines

`falcon-bench/baselines/*.md` holds hand-recorded per-machine results
(date + hardware in the filename). Baselines are committed so regressions
are visible in review; they are never asserted in CI.

### CI (`.github/workflows/nightly.yml`)

`workflow_dispatch` + nightly schedule: builds release, runs the
micro-benches in `--quick` mode and a reduced e2e pass (2 cameras, 30 s,
crash-recovery at 3 iterations × 10 s steady), uploads the JSON report as
an artifact. **Informational only** — shared runners are far too noisy to
gate on; authoritative numbers come from on-device runs of the same
commands. Crash-recovery's bound booleans are recorded in the report and
never fail the job (D4).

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
  hardware. This holds for `crash-recovery` too: its bounds are recorded
  as booleans in the report, and a violated bound does not fail the
  process. Reviewing the numbers is a human step, deliberately.
- **D5 — `crash-recovery` measures process-crash recovery and says so.**
  The scenario is scoped to what SIGKILL can actually demonstrate and the
  report is not permitted to imply more. Claiming power-loss safety from a
  test that never loses a write would be worse than having no test —
  it would retire a durability question
  ([backup-restore.md](backup-restore.md) A3 — since closed by design,
  D6, not by this scenario) without answering it. Rejected: naming the
  scenario `durability` or `power-loss`, and asserting the loss bound as
  a crash-safety guarantee on the strength of SIGKILL alone.
- **D6 — Power-loss durability is bounded by recovery, not by
  measurement** (adr/0036, superseding the earlier `synchronous=FULL`
  choice). The pool runs `synchronous=NORMAL`: a power loss can roll back
  the commits since the last checkpoint, and the never-fsynced spool can
  lose its tail. Boot chunk recovery reconciles both, so the result is a
  shorter sealed chunk, never a row naming missing bytes. FULL protected
  rows naming already-durable per-segment objects; fragment rows now name
  unsynced spool bytes that recovery reconciles anyway. Fault-injection
  validation of the layers below SQLite remains desirable as end-to-end
  confirmation (V2).

## Assumptions

- **A1** — The synthetic ingest's cadence is a faithful stand-in for
  camera load on the recording path (same frame contract, PTS-based cuts);
  it does not exercise RTSP demuxing, which is bounded by network, not
  CPU.
- **A2** — CV benchmarking is model-gated like the CV tests
  ([testing.md](testing.md)): the `cv` scenario runs only when
  `FALCON_BENCH_YOLO_MODEL` points at a real ONNX file, else it is
  skipped and reported as such.
- **A3** — `crash-recovery` runs on a local filesystem data dir where the
  harness can read the SQLite file and enumerate the object root directly
  with the server down. It is not meaningful against the S3 backend or the
  memory backend.

## Current deviations

- **V2 — No fault-injection confirmation of the power-loss story.**
  The power-loss bound rests on chunk recovery (D6), which the
  recovery tests exercise against truncated spools and rolled-back rows;
  no power cut has been injected. What remains desirable and
  unimplemented is narrow: VM-level forced reset or block-layer replay
  (`dm-flakey`, `dm-log-writes`) exercising the layers below SQLite —
  filesystem journaling and the drive write cache — as end-to-end
  confirmation on target hardware. Informational when it lands (D4).
