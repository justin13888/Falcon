---
title: "Retention sweeper"
status: draft
---

**Owns:** `falcon-stream/src/retention.rs`, `falcon-stream/src/orphan.rs`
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
2. `cutoff = Timestamp::now() − retention_days(camera)` — computed fresh per
   camera, per pass.
3. `ChunkRepo::list_expired_for_camera(camera_id, cutoff, budget)` —
   that camera's **sealed** chunks whose `ended_at` predates its cutoff,
   oldest first, capped at the remaining shared budget
   (`falcon-db/src/repositories/chunk.rs`). Every row fetched decrements
   `budget`, so total load per pass stays bounded across the fleet. An
   open chunk is never retention's: its recorder is still appending.
4. Per chunk, `delete_one`: **object delete first, then the chunk row**,
   whose fragment rows go with it (`ON DELETE CASCADE`, migration 0010).
   Retention deletes whole chunks only (adr/0008). Any failure logs a
   `warn!` and moves on — the chunk still matches next sweep.
5. Each success increments **`falcon_retention_deleted_total`**.

Backlogs drain at ≤ 200 chunks/hour total per sweeper at the pinned
wiring interval (a chunk is about a minute of one camera).

### Orphan reconciliation — `OrphanSweeper` (`orphan.rs`)

An object no row references — a chunk whose row retention deleted but
whose object delete was lost, an init segment whose recording row is
gone — is garbage, never corruption, but otherwise immortal. A supervised `orphan-sweeper` task (gated on
`storage.orphan_sweep_enabled`, default on) runs one pass ~60 s after
boot, then every `storage.orphan_sweep_interval` (default 6 h):

1. Page through `storage.list("cameras/", …)` — the primary backend is
   the source of truth ([../storage/redundancy.md](../storage/redundancy.md):
   `list` reads primary; `delete` fans out to every backend, so a
   collected orphan cannot resurrect from a replica). Pages of 1000.
2. **Age gate:** objects younger than `storage.orphan_grace` (default
   1 h) are never touched — the grace strictly dominates the
   put→row-insert window (milliseconds), so an in-flight write is never
   collected. Listings that carry no `last_modified` fall back to a
   `head` stat; still-unknown age ⇒ skip, never delete.
3. **Reference check:** `…/init.m4s` keys resolve through their
   `recording-{rid}` path component to the recording row (migration
   0004); every other key through its chunk row,
   `ChunkRepo::get`. Unparseable keys are treated as
   referenced — the sweep deletes only what it positively identifies.
4. Orphans are deleted (counted via **`falcon_orphans_deleted_total`**,
   `info!` with key + age) up to
   `storage.orphan_max_delete_per_sweep` (default 100) per pass;
   remainder waits for the next pass.

Pass-level failures count **`falcon_orphan_sweep_failures_total`** and
retry next interval — no health component: the grace window makes orphan
collection non-urgent, and the readiness `storage` check already covers
backend unavailability. The readiness sentinel (`_falcon/…`) lives
outside `cameras/` and is never visited.

### Emergency disk-pressure eviction (`evict_if_pressured`)

When `storage.disk_evict_enabled` (default on) and a filesystem backend
exists, the sweeper's run loop gains a 60 s pressure ticker
(`EVICTION_CHECK_INTERVAL`, matching the disk monitor's cadence) reading
the `DiskPressure` view of the `DiskMonitor`
([../storage/interface.md](../storage/interface.md)):

- **Trigger:** minimum free bytes across roots below
  `storage.disk_min_free_bytes` — the *same* line that degrades
  readiness, so one number governs both signals. Unknown pressure (no
  successful sample) never evicts.
- **Action:** the `storage:disk` health component degrades
  (edge-triggered, detail naming both config keys), the
  `falcon_storage_eviction_active` gauge goes to 1, and the loop deletes
  the **oldest sealed** chunks — `ChunkRepo::list_oldest_sealed`, by
  `ended_at`, whatever their recording's status: a recording that runs
  for weeks is evictable too, while an open chunk never is — in batches
  of 2 chunks (`EVICTION_BATCH`, about two minutes of footage) through
  the same object-first `delete_one` as retention, counting
  `falcon_storage_evicted_chunks_total{camera}` and re-sampling pressure
  between batches.
- **Stop:** at `watermark + storage.disk_evict_hysteresis_bytes`
  (recover + gauge 0), when candidates run out (`error!` — the disk is
  full of non-evictable data), when pressure becomes unmeasurable, or at
  a hard per-pass cap of 16 chunks (`EVICTION_PASS_CAP`, about 16 minutes
  of footage; still-degraded state continues next tick).

Disabled (`storage.disk_evict_enabled = false`): below-watermark pressure
shows only in the disk gauges (`/readyz` never checks disk, adr/0017); the
composition root logs the choice
at boot naming the flag.

## Decisions

- **D1 — Storage-first deletion; the DB row is the retry marker.**
  Deleting bytes before the row means a crash or storage failure leaves
  an *orphaned row*, which `list_expired_for_camera` returns again next
  sweep — so
  deletion is retried until it sticks and **the sweeper never orphans
  bytes** (a row deleted first would make its bytes invisible and
  immortal). The inverse tolerance — recorder crash orphaning bytes with
  no row — is bounded by the orphan sweep above rather than accepted
  forever.
  Rejected: DB-first (leaks storage), transactional coupling (no
  transaction spans SQLite and object storage — see
  [../db/repositories.md](../db/repositories.md)).
- **D4 — Orphan age from object mtime, existence from the DB.** The
  orphan sweep is the one place object timestamps are load-bearing
  (contrast [../storage/backends.md](../storage/backends.md) D6): an
  mtime only *delays* collection past the grace window, and the delete
  decision itself rests on row existence, so a wrong mtime can defer but
  never misdelete. Unknown age ⇒ skip.
- **D2 — Fixed-cap batches with skipped ticks.** `max_per_sweep = 200`
  bounds each pass's storage/DB load, and `MissedTickBehavior::Skip`
  guarantees sweeps never pile up behind a slow storage backend. Rejected:
  unbounded passes (latency spikes) and `Burst` catch-up (amplifies the
  overload that caused the miss).
- **D3 — Expiry keyed on `started_at` wall-clock cutoff.** Retention is a
  user-facing "keep N days" promise, so it uses wall time (architecture
  A4), computed fresh each pass.
- **D5 — Eviction deliberately overrides `retention_days` (user-approved
  default-on).** An NVR that stops recording because the disk filled is
  worse than one that trims its oldest footage: the recording path stays
  alive at the cost of the oldest data, and the override is loud
  (`storage:disk` degradation → `systemHealth`, eviction gauge,
  per-camera counter, `warn!`/`error!` naming the keys) so a
  retention-promise breach is never silent. Active recordings are
  excluded structurally (SQL join), not by policy. Rejected: readiness-
  degradation-only (recording dies at ENOSPC anyway, just later and
  uncontrolled) and evicting within retention windows only (defeats the
  purpose exactly when it matters).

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
