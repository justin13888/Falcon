# Retention sweeper

**Owns:** `falcon-stream/src/retention.rs`
**Related:** [../db/repositories.md](../db/repositories.md) (`SegmentRepo::list_expired`, non-atomicity), [../storage/interface.md](../storage/interface.md) (`delete`), [../configuration.md](../configuration.md) (`cameras.*.retention_days`), [../server/wiring.md](../server/wiring.md), [../core/shutdown.md](../core/shutdown.md)

## Purpose

Bound disk usage by deleting segments older than each camera's retention
window — bytes from object storage, then the row from SQLite. The sweeper
is the only component that removes recorded data.

## Design

### Configuration

`RetentionConfig` (`falcon-stream/src/retention.rs`):

| Field | Value |
|---|---|
| `cameras` | `Vec<CameraRetention>` — each camera's `id` + `retention_days`; `retention_days = 0` **keeps that camera forever** |
| `sweep_interval` | wiring passes **3600 s** (`falcon-server/src/wiring.rs`) |
| `max_per_sweep` | **200** via `RetentionConfig::new` — a shared budget across all cameras per pass |

Wiring builds `cameras` from `config.cameras` (`id` +
`cameras.*.retention_days`, `falcon-core/src/config.rs:445,464`,
`0 = forever`). Retention is disabled — the whole sweeper parks — only
when *every* camera opts out (all `retention_days = 0`, or no cameras
configured).

### Sweep loop

`run(cancel)`: if disabled, park on the cancellation token and return.
Otherwise tick on a `tokio::time::interval` with
`MissedTickBehavior::Skip` — a slow sweep never causes a burst of
catch-up sweeps — in a `biased` select that honors cancellation first. A
failed sweep pass is logged (`error!`) and the loop continues. One
sweeper task serves the whole process
([../core/shutdown.md](../core/shutdown.md) — a single supervised task).

### One pass — `sweep_once`

(Public for tests and a manual sweep.) Each pass iterates the configured
cameras, honoring each camera's own window against a shared per-pass
`budget` (initialized to `max_per_sweep = 200`):

1. Skip any camera with `retention_days = 0` (kept forever); stop once the
   shared `budget` reaches 0.
2. `cutoff = Utc::now() − retention_days(camera)` — computed fresh per
   camera, per pass.
3. `SegmentRepo::list_expired_for_camera(camera_id, cutoff, budget)` —
   that camera's segments whose `started_at` predates its cutoff, capped
   at the remaining shared budget
   (`falcon-db/src/repositories/segment.rs`). Every row fetched decrements
   `budget`, so total load per pass stays bounded across the fleet.
4. Per segment, `delete_one`: **storage delete first, then DB row delete**.
   Any failure logs a `warn!` and moves on — the segment still matches
   `list_expired_for_camera` next sweep and is retried.
5. Each success increments **`falcon_retention_deleted_total`**.

Backlogs drain at ≤ 200 segments/hour total per sweeper at the pinned
wiring interval; that is accepted for the target camera scale (A2).

## Decisions

- **D1 — Storage-first deletion; the DB row is the retry marker.**
  Deleting bytes before the row means a crash or storage failure leaves
  an *orphaned row*, which `list_expired_for_camera` returns again next
  sweep — so
  deletion is retried until it sticks and **the sweeper never orphans
  bytes** (a row deleted first would make its bytes invisible and
  immortal). The inverse tolerance — recorder crash orphaning bytes with
  no row — is accepted system-wide (architecture, two-plane persistence).
  Rejected: DB-first (leaks storage), transactional coupling (no
  transaction spans SQLite and object storage — see
  [../db/repositories.md](../db/repositories.md)).
- **D2 — Fixed-cap batches with skipped ticks.** `max_per_sweep = 200`
  bounds each pass's storage/DB load, and `MissedTickBehavior::Skip`
  guarantees sweeps never pile up behind a slow storage backend. Rejected:
  unbounded passes (latency spikes) and `Burst` catch-up (amplifies the
  overload that caused the miss).
- **D3 — Expiry keyed on `started_at` wall-clock cutoff.** Retention is a
  user-facing "keep N days" promise, so it uses wall time (architecture
  A4), computed fresh each pass.

## Assumptions

- **A1** — No transaction spans the two deletes (`delete_one`);
  crash-consistency relies entirely on D1's ordering plus retry. Storage
  `delete` of an already-missing key must be idempotent (succeed or
  return not-found without error) for retries to converge — see
  [../storage/interface.md](../storage/interface.md).
- **A2** — Steady-state expiry rate fits the cap: at ~0.5 segments/s per
  camera (architecture D3) a low-tens fleet expires fewer than 200
  segments per hourly sweep once caught up.
- **A3** — Clock sanity: a wall clock jumped far forward mass-expires
  segments (bounded per pass by the cap); jumped backward, it merely
  pauses deletion.

## Current deviations

None.
