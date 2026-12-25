---
title: "Retention sweeper"
status: draft
---

**Owns:** `falcon-record/src/retention.rs`, `falcon-record/src/retention/`, `falcon-record/src/schedule.rs`, `falcon-record/src/orphan.rs`
**Related:** [ADR 0066](/developer/decisions/0066-recording-and-retention-with-room-kept-for-an/), [../configuration.md](../configuration.md) (`cameras.*.recording`), [../storage/interface.md](../storage/interface.md) (`delete`), [../server/wiring.md](../server/wiring.md), [../core/shutdown.md](../core/shutdown.md)

## Purpose

Keep each camera's footage by its recording settings (adr/0066) and
delete the rest — whole chunks, object then row. The recorder writes every
frame; this sweeper is where recording modes, schedules, tiers, quotas and
holds take effect. Besides it only deleting a camera removes recorded
footage: the rows go by cascade and the orphan sweep collects the objects.

## Design

### Configuration

`RetentionConfig::new(storage.chunk_duration)`: a sweep every **5 min**,
a shared budget of chunks tiered or deleted per sweep, and a decision
delay of **10 min** or two chunk lengths, whichever is longer. The
budget is the larger of **200** and four sweep intervals' worth of
chunks per camera (adr/0053): 200 for up to ten cameras at the default
one-minute chunk, 4,800 for eight cameras at the shortest (2 s).
Each sweep reads the cameras and their effective settings afresh through
`CameraRecordingPolicies`: every camera row with its stored
`recording_json` settings, or keep-forever for a camera with none
(adr/0046). Settings that no longer parse skip their camera: nothing of
it is deleted until they are fixed. Of several servers on one database
only the leader sweeps (`while_on_duty`, adr/0075).

### One pass, per camera

1. **Tier.** Sealed `pending` chunks that ended before `now − delay`,
   oldest first. The mode is the most retentive in force at the chunk's
   start or end (`schedule::mode_over`: the covering window's mode, else
   the camera's). A chunk is `event` when a review item not marked false
   positive overlaps it widened by the post-roll before and the pre-roll
   after; otherwise continuous mode tiers it `continuous`, motion mode
   `continuous` when it or a chunk within the rolls has motion, else
   `discard`, and events mode `discard`. A `discard` chunk is deleted at
   once.
2. **Expire.** Per tier, chunks older than its window:
   `discard` at once, `continuous` after `continuous_days`, `event` after
   the longer of `continuous_days` and `event_days` (`0` = forever, never
   listed). A non-event chunk is checked against review items again
   first; one that now overlaps an item is promoted to `event` instead.
3. **Quota.** While the camera's tiered bytes exceed `quota_bytes`, delete
   its oldest non-event chunks, then its oldest event chunks. A chunk
   awaiting its tier is neither counted nor deleted, and a non-event chunk
   is checked against review items first, as at expiry.

Every chunk tiered or deleted spends the shared budget; the rest waits for
the next sweep, which starts at the first camera this one did not reach,
so one camera's backlog cannot starve the rest. Each deletion is **object first, then row** (fragment rows
cascade). Counters: `falcon_retention_tiered_total{tier}`,
`falcon_retention_deleted_total`,
`falcon_retention_quota_deleted_total{camera}`.

### Still frames

After the footage, each sweep deletes the stills (adr/0065,
[../cv/pipeline.md](../cv/pipeline.md)) nothing keeps any more, object
first, then row:

- **Snapshots and thumbnails** older than the camera's `event` window, at
  most 200 per camera per sweep. Quota and eviction leave them, and a
  [hold](#holds) keeps those of its review item or in its span.
- **Previews** older than the decision delay whose camera has no chunk left
  from their time, so a preview goes with the last of its footage however
  that went: discarded, expired, over quota or evicted.
- **Any still** of a camera that has been deleted.

They do not count toward `quota_bytes`. Counter:
`falcon_retention_stills_deleted_total{kind}`.

### Motion activity

The [motion-activity](../cv/pipeline.md#motion-activity) rows (adr/0070)
follow the footage they describe:

- **Deleting a chunk**, for whatever reason, deletes in the same transaction
  the rows its camera has no other chunk for. A row a held chunk covers stays;
  one only an open chunk may cover goes back to the sweep.
- **Each sweep** judges, once, the rows older than the decision delay: a row
  no chunk covers was never recorded and is deleted
  (`falcon_retention_activity_deleted_total`).

### Licence plates

Each sweep, and each eviction pass that deleted footage, deletes the
[plates](../cv/pipeline.md#licence-plates) (adr/0080) older than the decision
delay whose segment is not stored: its footage is gone, or never was
(`falcon_retention_plates_deleted_total`). Every other detection stays.

The loop ticks with `MissedTickBehavior::Skip` in a `biased` select that
honours cancellation first; a failed pass is logged and the loop goes on.

No sweep, eviction or orphan pass runs unless the primary store is verified
to match the database at that moment
([../storage/identity.md](../storage/identity.md), adr/0061).

### Holds

A retention hold (adr/0064) keeps footage until it is released. It is on a
review item, whose span is read from the item at each check, or on a camera
and time range, and it pins every sealed chunk of that camera its span
touches, whole.

- **Nothing deletes a held chunk**: not expiry, the `discard` tier, the
  quota or eviction. The feeds each of them deletes from
  leave held chunks out (`ChunkRepo::list_sealed_in_tier`,
  `list_quota_candidates`, `list_eviction_candidates`), and `delete_one` asks
  `ChunkRepo::is_held` again right before the object goes, because a hold
  may be placed between the listing and the deletion.
- **A held chunk is tiered and counted.** Its bytes count towards
  `quota_bytes`, so a hold displaces the camera's other footage. Once held
  footage alone exceeds the quota, every sweep deletes all the rest;
  `GET /api/system/storage-health` then warns `held_exceeds_quota`.
- **Releasing** a hold leaves its chunks to their tier at the next pass.
- **A camera with a hold cannot be deleted** (409), since its footage would
  go with it.
- **An export job** holds its range from submission until it finishes,
  fails or is removed ([hls.md](hls.md)): a 10-minute lease the queue renews
  every 3, so a crash leaves nothing pinned.

| Route | Needs | |
|---|---|---|
| `POST /api/cameras/{camera_id}/holds` | `operate` | hold `from`..`to` |
| `POST /api/review/{review_item_id}/holds` | `operate` | hold a review item |
| `GET /api/holds`, `GET /api/holds/{hold_id}` | `view` | holds on the caller's cameras, newest first; never an export's |
| `DELETE /api/holds/{hold_id}` | `operate` | release |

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

### Eviction (`retention/eviction.rs`)

Recording must go on when the store fills up sooner than the recording
settings expect (adr/0066). The run loop checks each configured limit every
60 s:

| Limit | Free space is | On when |
|---|---|---|
| disk | what is free on the primary backend's disk ([../storage/interface.md](../storage/interface.md)); a full fallback or replica disk evicts nothing | `storage.disk_evict_enabled` (default) and a filesystem primary |
| store quota | `storage.store_quota_bytes` less all sealed footage | the quota is set; for object storage, which reports no free space |

- **Starts** below `storage.evict_horizon` (1 h) of recording at the current
  write rate. The rate is what each camera sealed in the last 10 minutes
  (the decision delay), over the footage that is. The horizon claims at most
  half of what is free or could be freed, so a small store still keeps
  footage. A disk also starts below `storage.disk_min_free_bytes`. Unknown
  free space (no successful sample) never evicts.
- **Takes** sealed chunks of every camera, whatever its settings
  (`ChunkRepo::list_eviction_candidates`): non-event footage oldest first,
  then event footage oldest first. A non-event chunk, one awaiting its tier
  included, is checked against review items first and ranked with the events
  if one overlaps it. An open or held chunk is never taken.
- **Stops** `storage.disk_evict_hysteresis_bytes` past where it starts (at
  most a tenth of a store quota), when nothing evictable is left (`error!`),
  when free space cannot be measured, after 16 chunks that fail to delete, or
  at the pass's cap: 16 chunks, or four minutes' worth of what the cameras
  seal if that is more. The next check goes on.
- **Tells**: the `storage:disk` or `storage:quota` health component degrades
  until enough is free; each pass publishes one `footage_evicted` event per
  camera ([../core/event-bus.md](../core/event-bus.md)); and
  `falcon_storage_evicted_chunks_total{camera,tier}`,
  `falcon_storage_evicted_bytes_total{camera}`,
  `falcon_storage_eviction_active{limit}` and
  `falcon_storage_evict_below_bytes{limit}` are kept.

With `storage.disk_evict_enabled = false` a filling disk shows only in the
disk gauges (`/readyz` never checks disk, adr/0076), and boot logs the choice.

## Decisions

- **D1 — Storage-first deletion; the DB row is the retry marker.**
  Deleting bytes before the row means a crash or storage failure leaves
  an *orphaned row*, which the tier feeds return again next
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
- **D2 — Fleet-sized batches with skipped ticks.** `RetentionConfig::budget`
  bounds each pass's storage/DB load in proportion to what the cameras
  write (a fixed 200 left 2 s chunks from eight cameras, 14,400 an hour,
  forever behind, #31), and `MissedTickBehavior::Skip`
  guarantees sweeps never pile up behind a slow storage backend. Rejected:
  unbounded passes (latency spikes) and `Burst` catch-up (amplifies the
  overload that caused the miss).
- **D3 — Expiry keyed on a chunk's `ended_at` against wall-clock time.**
  Retention is a user-facing "keep N days" promise, so it uses wall time
  (architecture A4), computed fresh each pass.
- **D5 — Eviction deliberately overrides every recording setting (user-approved
  default-on).** An NVR that stops recording because the disk filled is
  worse than one that trims its oldest footage: the recording path stays
  alive at the cost of the oldest data, and the override is loud
  (a health component, an event, metrics, `warn!`/`error!`) so a
  retention-promise breach is never silent. A hold is the exception
  (adr/0064): somebody asked for exactly that footage, so a disk full of it
  stays full. Open chunks are excluded structurally, not by policy. Rejected: readiness-
  degradation-only (recording dies at ENOSPC anyway, just later and
  uncontrolled) and evicting within retention windows only (defeats the
  purpose exactly when it matters).

## Assumptions

- **A1** — No transaction spans the two deletes (`delete_one`);
  crash-consistency relies entirely on D1's ordering plus retry. Storage
  `delete` of an already-missing key must be idempotent (succeed or
  return not-found without error) for retries to converge — see
  [../storage/interface.md](../storage/interface.md).
- **A2** — Steady-state work fits the budget: each camera tiers and at
  most deletes one sweep interval's chunks per sweep, half of what the
  budget grants it, so a backlog drains as fast again.
- **A3** — Clock sanity: a wall clock jumped far forward mass-expires
  segments (bounded per pass by the cap); jumped backward, it merely
  pauses deletion.

## Current deviations

None.
