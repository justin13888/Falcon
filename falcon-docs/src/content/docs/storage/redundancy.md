---
title: "Redundant storage"
status: draft
---

**Owns:** `falcon-storage/src/redundant.rs`, `falcon-record/src/replication.rs`
**Related:** [interface.md](interface.md) (trait + error taxonomy), [backends.md](backends.md) (what gets composed), [../configuration.md](../configuration.md) (`StorageConfig.primary/fallbacks/replicas/fallback_budget`), [../core/observability.md](../core/observability.md) (metrics catalog), [../stream/recording.md](../stream/recording.md) (the caller whose write path this bounds).

## Purpose

`RedundantStorage` fans a segment write out across multiple backends so a
flaky primary doesn't lose video: synchronous fallbacks give the write a
second chance inside a hard wall-clock budget, and an outbox in the
database owes every off-site replica its copy until the replica has it
(adr/0063). It is a `Storage` decorator; the recorder neither knows nor
cares that it exists.

## Design

### Composition

`RedundantStorage::new(primary, fallbacks, budget)` holds one primary
`Arc<dyn Storage>`, an ordered `Vec` of fallbacks and the budget;
`.with_outbox(outbox)` adds the `ReplicaOutbox` when replicas are
configured. Roles mirror `falcon_core::StorageConfig`:

| Role | Semantics |
|---|---|
| `primary` | Canonical destination. A write succeeds iff the primary — or a fallback within the budget — succeeds. |
| `fallbacks` | Synchronous, tried in declared order, each consuming budget. |
| `replicas` | Off-site stores, not written by the decorator: each write and delete is recorded in the outbox, and a `Replicator` task per replica works it off. |

`name()` is the literal `"redundant"` (`redundant.rs:83-85`). The default
budget from config is **10 s** (`StorageConfig::default().fallback_budget`,
`falcon-core/src/config.rs:274`).

### `put`: the budget algorithm

One `Instant` (`started`) is taken at entry (`redundant.rs:98`) and every
budget decision measures against it. The attempt helper `try_put`
(`redundant.rs:274-297`) classifies each attempt via `AttemptError`
(`redundant.rs:267-272`):

1. `remaining = budget - started.elapsed()` (saturating). If zero →
   `Exhausted(BudgetExhausted { key, budget, elapsed })` without calling
   the backend (`redundant.rs:282-289`).
2. Otherwise run the backend's `put` under
   `tokio::time::timeout(remaining, …)`; a timeout is also `Exhausted`,
   while an in-budget backend failure is `Failed` (`redundant.rs:290-296`).

The put sequence (`redundant.rs:92-190`):

- **Primary attempt** with the full remaining budget via `try_put`. On
  success: `result="ok"` counter, latency histogram, the replicas' copies
  recorded, return `Ok`. An `Exhausted` attempt is terminal:
  `result="err"` counter, return `BudgetExhausted` — with zero fallbacks,
  or with fallbacks left untried (`redundant.rs:123-128`). A `Failed`
  attempt: `result="err"` counter, record the name in `tried`, keep the
  error as `last_err` (`redundant.rs:129-134`).
- **Fallback iteration**, in order. **Before each** fallback, check
  `started.elapsed() >= budget`; if exhausted, return `BudgetExhausted` —
  a fallback is never started once the budget has elapsed
  (`redundant.rs:137-143`). Each attempt again goes through `try_put`
  (double protection: pre-check plus timeout). Success: `result="fallback_ok"`
  counter, histogram, a `warn!` naming the winner and the failed `tried`
  list, the replicas' copies recorded, return `Ok`. `Exhausted`:
  `result="err"` counter, return `BudgetExhausted` — even when it is the
  final backend in the chain that timed out (`redundant.rs:171-175`).
  `Failed`: `result="err"` counter, extend `tried`/`last_err`
  (`redundant.rs:176-182`).
- If the loop finishes with no winner — every backend was tried and failed
  within budget: `StorageError::AllBackendsFailed { key, tried, last }`
  where `last` is the final error's string form (`redundant.rs:185-190`).

The two terminal errors are disjoint: `BudgetExhausted` means time ran out
(there may have been untried fallbacks); `AllBackendsFailed` means every
backend in the chain was tried within budget and failed.

### Off-site replicas

After a successful primary or fallback put, and before any delete, the
decorator records the operation in the outbox: one row per replica and
object in `replication_tasks` ([../db/schema.md](../db/schema.md)). A newer
operation on the same object replaces the pending one. When it cannot be
recorded the write or delete fails, and its caller tries it again. A crash
between a chunk's upload and its row leaves the chunk open in the database,
and recovery records the copy (`Storage::owe_replicas`) before it seals it.

One supervised `Replicator` task per replica
(`falcon-record/src/replication.rs`) works its rows off:

- **Near real time.** It looks for work every 5 s. Live work goes before
  backfill.
- **Retry.** A failed operation is due again after 10 s, doubling to
  10 minutes, with jitter. A pass that fails on the replica itself ends
  there; three in a row degrade the `storage:replication` health
  component, with one cause per replica, until it takes something. A copy
  whose source cannot be read counts neither way.
- **Restart and several servers.** An attempt claims its row for 15 minutes.
  A row whose worker died is attempted again after that; one interrupted by
  shutdown, at once.
- **Backfill.** A replica remembers which store
  ([identity.md](identity.md)) was backfilled into it. One that is new, or
  whose disk was replaced, is sent every sealed chunk, init segment,
  still frame and database snapshot stored before; objects already there at the same size
  are skipped.
- **Source.** Copies are read from the primary, then the fallbacks, as they
  are stored: sealed when encryption is on. An object is given up as
  `source_missing` only once every one of those stores is verified and
  lacks it.

Removing a replica from the configuration drops what it was owed. Adding it
back backfills it again.

`falcon backup verify` compares each replica with the database, and
`falcon backup restore` rebuilds a server from one
([../operations/backup-restore.md](../operations/backup-restore.md)).

#### Bucket-native replication

With the primary in a bucket, the provider's own replication (S3 Replication,
MinIO bucket replication) is a supported alternative, and costs the server no
upload bandwidth. Configure no replica in Falcon then, and note:

- Falcon takes no database snapshots without a replica. Back the database up
  yourself ([../operations/backup-restore.md](../operations/backup-restore.md)).
- Falcon neither measures its lag nor checks its copies.
- To restore, name the second bucket in `storage.replicas`, restore the
  database, then run `falcon backup restore --footage-only`.
- Replicate deletes too, or give the second bucket a lifecycle rule.

### Read/delete/list semantics

| Method | Behavior |
|---|---|
| `get` | Primary first. `NotFound` → silently try fallbacks; other errors → `warn!` and try fallbacks anyway. Fallbacks tried in order with the same rule. If nothing yields bytes: `StorageError::NotFound` (`redundant.rs:192-213`). **Replicas are never consulted on read** — they trail the primary. |
| `head` | Primary then fallbacks, first `Some` wins, `Ok(None)` if all miss; unlike `get`, backend errors propagate immediately via `?` (`redundant.rs:239-249`). |
| `delete` | Record the delete for every replica, then delete from the primary **and** every fallback, to avoid a deleted object being "resurrected" by a later fallback read. A fallback's failure is `debug!`-logged and swallowed; **a failure to record it or to delete from the primary propagates**. |
| `list` | Primary only (`redundant.rs:251-258`) — the primary is the canonical namespace; merging listings across divergent backends would produce phantom or missing entries. |

### Metrics

| Metric | Type | Labels |
|---|---|---|
| `falcon_storage_put_total` | counter | `backend` = the individual backend's `name()`; `result` ∈ `ok` \| `err` \| `fallback_ok`; both `Exhausted` and `Failed` attempts count as `err` |
| `falcon_storage_put_seconds` | histogram | `backend` — records that backend's own attempt latency (fresh `Instant` per attempt) |
| `falcon_replication_lag_seconds` | gauge | `target` = the replica's store location: the age of the oldest operation it is still owed, 0 when caught up |
| `falcon_replication_pending` | gauge | `target`; `op` ∈ `copy` \| `delete` |
| `falcon_replication_total` | counter | `target`; `op`; `result` ∈ `ok` \| `held` (already there) \| `err` (the replica failed) \| `source_err` \| `source_missing` |

Alert on `falcon_replication_lag_seconds` staying above what you can afford
to lose. A backfill raises it until it is done.

## Decisions

- **D1 — One wall-clock budget for the whole synchronous chain.** The
  recorder's frame loop is blocked while `put` runs; bounding the *total*
  primary→fallback time (default 10 s) caps how much live video one bad
  write can stall, matching the README's tolerance promise
  (`falcon-core/src/config.rs:222-226`). Rejected: per-backend timeouts
  (n backends × t each can stall the recorder unboundedly as n grows).
- **D2 — Replicas are owed a copy only after a successful synchronous
  write**, through a durable outbox (adr/0010, adr/0063). Replicas are
  copies, not voters.
- **D3 — Reads never consult replicas.** Replicas trail the primary;
  serving a read from one could return stale absence. Fallbacks are
  synchronous alternates and therefore fair game.
- **D4 — Delete everywhere.** Fallback copies must die so `get`'s fallback
  path can't resurrect deleted video, but retention only needs the canonical
  copy gone to make progress. A replica's delete is recorded first, so its
  copy never outlives the object with nothing left to say it should go
  ([../stream/retention.md](../stream/retention.md)).
- **D5 — `list` is primary-only.** The primary namespace is canonical.
- **D6 — Distinct `BudgetExhausted` vs `AllBackendsFailed` errors.** An
  operator reacts differently to "storage is slow" (raise budget, fix
  network) than to "every backend rejects writes" (fix credentials/disk).

## Assumptions

- **A1** — A tokio runtime is available for `tokio::time::timeout`.
- **A2** — Backend `put`s are idempotent per key, so the same body written
  to primary, fallback, and replicas (or re-written after a retry) is safe.
- **A3** — `body: Bytes` is cheaply cloneable (refcount, not copy), so
  trying a fallback does not multiply memory.
- **A4** — Backends do not share underlying storage; writing the same key to
  primary and fallback is redundancy, not conflict.

## Current deviations

None.
