# Baseline — 2026-08-15, 8-core x86-64 desktop CPU, Linux

`crash-recovery` scenario run; micro-bench and remaining e2e numbers
are unchanged from `2026-07-16-desktop-8-core.md`. Baselines are per-machine
and hand-recorded ([benchmarks](../../docs/contributing/benchmarks.md)).

## `crash-recovery`

`cargo run -p falcon-bench --release -- --scenario crash-recovery` against
`target/release/falcon` (built with `--features dev-noauth`), defaults:
4 cameras @ 30 fps, 5 iterations × 20 s steady recording, filesystem
storage + SQLite on NVMe tmp. Report schema `falcon-bench/v1`, key
`crash_recovery`.

| Measure | Value |
|---|---|
| crash-to-ready (post-SIGKILL, 5 samples) | max 0.052 s, mean 0.052 s, p50/p95/p99 0.052 s |
| `PRAGMA quick_check(1)` after each kill | `ok` 5/5 |
| rows-without-bytes (max over iterations) | 0 (bound: ≤ 1 per camera) |
| bytes-without-rows (max over iterations) | 0 (bound: ≤ 1 per camera) |
| segments reconciled at final kill | 180 rows = 180 objects (4 cams × 5 × 20 s @ 2 s segments) |
| average CPU during steady windows | 0.26 % |
| peak RSS | 20.9 MiB |

Reading: every post-kill restart was ready in ~52 ms — three orders of
magnitude inside the 30 s budget ([recovery](../../docs/operations/backup.md)),
and dominated by the boot path already measured in `boot-to-ready`. The
storage/DB divergence was zero in both directions on every iteration: the
in-flight segment buffer dies whole (bytes and row together), so a SIGKILL
loses exactly the unsealed tail, ≤ one in-flight segment per camera.

**SIGKILL is not power loss**: the kernel still flushes every completed write. This baseline is
evidence about process-crash recovery only and says nothing about the
`synchronous=NORMAL` WAL tail-loss window.
