# Retention sweeper

**Owns:** `falcon-stream/src/retention.rs`
**Related:** [../db/repositories.md](../db/repositories.md) (`SegmentRepo::list_expired`, non-atomicity), [../storage/interface.md](../storage/interface.md) (`delete`), [../configuration.md](../configuration.md) (`cameras.*.retention_days`), [../server/wiring.md](../server/wiring.md), [../core/shutdown.md](../core/shutdown.md)

## Purpose

Bound disk usage by deleting segments older than each camera's retention
window — bytes from object storage, then the row from SQLite. The sweeper
is the only component that removes recorded data.

## Design

### Configuration

`RetentionConfig` (`falcon-stream/src/retention.rs:16-35`):

| Field | Value |
|---|---|
| `keep_for` | `ChronoDuration`; `<= 0` **disables** retention (`retention.rs:69-73`) |
| `sweep_interval` | wiring passes **3600 s** (`falcon-server/src/wiring.rs:177`) |
| `max_per_sweep` | **200** via `from_days` (`retention.rs:32`) |

`from_days(days, interval)` maps `cameras.*.retention_days`
(`falcon-core/src/config.rs:411-413`, `0 = forever`) to `keep_for`.

### Sweep loop

`run(cancel)` (`retention.rs:66-95`): if disabled, park on the
cancellation token and return. Otherwise tick on a `tokio::time::interval`
with `MissedTickBehavior::Skip` (`retention.rs:79-80`) — a slow sweep
never causes a burst of catch-up sweeps — in a `biased` select that
honors cancellation first. A failed sweep pass is logged (`error!`) and
the loop continues.

### One pass — `sweep_once`

(`retention.rs:97-124`; also public for tests and a manual sweep.)

1. `cutoff = Utc::now() − keep_for` (`retention.rs:100`).
2. `SegmentRepo::list_expired(cutoff, max_per_sweep)` — segments whose
   `started_at` predates the cutoff, capped at 200 per pass
   (`falcon-db/src/repositories/segment.rs:37`).
3. Per segment, `delete_one`: **storage delete first, then DB row delete**
   (`retention.rs:126-131`). Any failure logs a `warn!` and moves on —
   the segment still matches `list_expired` next sweep and is retried
   (`retention.rs:107-114`).
4. Each success increments **`falcon_retention_deleted_total`**
   (`retention.rs:115`).

Backlogs drain at ≤ 200 segments/hour per sweeper at the pinned wiring
interval; that is accepted for the target camera scale (A2).

### Per-camera retention (target)

Each camera's `retention_days` is honored individually. The sweeper
iterates the configured cameras each tick, computing a per-camera cutoff
`now − retention_days(camera)` and listing expirees per camera — via a
repo method `list_expired_for_camera(camera_id, cutoff, limit)` (or an
equivalent `(camera_id, cutoff)` pair list on the existing call) — then
deletes with the same storage-first discipline and shared per-sweep cap.
Cameras with `retention_days = 0` are skipped (kept forever); retention
is disabled only when *every* camera opts out. One sweeper task still
serves the whole process ([../core/shutdown.md](../core/shutdown.md) —
it remains a single supervised task).

## Decisions

- **D1 — Storage-first deletion; the DB row is the retry marker.**
  Deleting bytes before the row means a crash or storage failure leaves
  an *orphaned row*, which `list_expired` returns again next sweep — so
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

- **A1** — No transaction spans the two deletes (`retention.rs:126-131`);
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

- **V1** — Retention is global, not per-camera: wiring builds **one**
  sweeper from the **first** configured camera's `retention_days`
  (default 30 when no cameras), applied to every camera's segments
  (`falcon-server/src/wiring.rs:168-180`). "First" is deterministic —
  `config.cameras` is a `BTreeMap`, so it is the lexicographically first
  camera label (`falcon-core/src/config.rs:46`) — but still wrong for any
  fleet with differing `retention_days`. Discharged by the per-camera
  design above.
