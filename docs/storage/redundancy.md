# Redundant storage

**Owns:** `falcon-storage/src/redundant.rs`
**Related:** [interface.md](interface.md) (trait + error taxonomy), [backends.md](backends.md) (what gets composed), [../configuration.md](../configuration.md) (`StorageConfig.primary/fallbacks/replicas/fallback_budget`), [../core/observability.md](../core/observability.md) (metrics catalog), [../stream/recording.md](../stream/recording.md) (the caller whose write path this bounds).

## Purpose

`RedundantStorage` fans a segment write out across multiple backends so a
flaky primary doesn't lose video: synchronous fallbacks give the write a
second chance inside a hard wall-clock budget, and asynchronous replicas
copy successful writes on a best-effort basis. It is a `Storage` decorator;
the recorder neither knows nor cares that it exists.

## Design

### Composition

`RedundantStorage::new(primary, fallbacks, replicas, budget)`
(`redundant.rs:60-79`) wraps an `Arc<Inner>` holding one primary
`Arc<dyn Storage>`, ordered `Vec`s of fallbacks and replicas, and the
budget `Duration`. Roles mirror `falcon_core::StorageConfig`
(`redundant.rs:4-10`):

| Role | Semantics |
|---|---|
| `primary` | Canonical destination. A write succeeds iff the primary — or a fallback within the budget — succeeds. |
| `fallbacks` | Synchronous, tried in declared order, each consuming budget. |
| `replicas` | Asynchronous best-effort copies of already-successful writes; failures are logged + counted, never propagated. |

`name()` is the literal `"redundant"` (`redundant.rs:83-85`). The default
budget from config is **10 s** (`StorageConfig::default().fallback_budget`,
`falcon-core/src/config.rs:171`).

### `put`: the budget algorithm

One `Instant` (`started`) is taken at entry (`redundant.rs:98`) and every
budget decision measures against it. The attempt helper `try_put`
(`redundant.rs:246-270`):

1. `remaining = budget - started.elapsed()` (saturating). If zero →
   `StorageError::BudgetExhausted { key, budget, elapsed }` without calling
   the backend (`redundant.rs:254-261`).
2. Otherwise run the backend's `put` under
   `tokio::time::timeout(remaining, …)`; a timeout is also mapped to
   `BudgetExhausted` (`redundant.rs:262-268`).

The put sequence (`redundant.rs:92-175`):

- **Primary attempt** with the full remaining budget via `try_put`. On
  success: `result="ok"` counter, latency histogram, replica fan-out, return
  `Ok` (`redundant.rs:112-119`). On failure: `result="err"` counter, record
  the name in `tried`, keep the error as `last_err` (`redundant.rs:120-126`).
- **Fallback iteration**, in order. **Before each** fallback, check
  `started.elapsed() >= budget`; if exhausted, return `BudgetExhausted` —
  a fallback is never started once the budget has elapsed
  (`redundant.rs:128-135`). Each attempt again goes through `try_put`
  (double protection: pre-check plus timeout). Success: `result="fallback_ok"`
  counter, histogram, a `warn!` naming the winner and the failed `tried`
  list, replica fan-out, return `Ok` (`redundant.rs:147-160`). Failure:
  `result="err"` counter, extend `tried`/`last_err` (`redundant.rs:161-166`).
- If the loop finishes with no winner:
  `StorageError::AllBackendsFailed { key, tried, last }` where `last` is the
  final error's string form (`redundant.rs:170-175`).

The two terminal errors are disjoint: `BudgetExhausted` means time ran out
(there may have been untried fallbacks); `AllBackendsFailed` means every
backend in the chain was tried within budget and failed.

### Replica fan-out (after success only)

`spawn_replicas` is called only on a successful primary or fallback put
(`redundant.rs:117`, `redundant.rs:158`) — replicas copy known-durable
writes, they never race an undecided one. It is a no-op with zero replicas
(`redundant.rs:274-276`); otherwise the body/key/content-type move into a
spawned tokio task and each replica's `put` runs **concurrently**, each
outcome recorded independently as `result="replica_ok"` +
per-replica latency, or `result="replica_err"` + a `warn!`
(`redundant.rs:280-295`). Replica errors never reach the caller. See V1 for
today's sequential implementation.

### Read/delete/list semantics

| Method | Behavior |
|---|---|
| `get` | Primary first. `NotFound` → silently try fallbacks; other errors → `warn!` and try fallbacks anyway. Fallbacks tried in order with the same rule. If nothing yields bytes: `StorageError::NotFound` (`redundant.rs:178-198`). **Replicas are never consulted on read** — they are asynchronous and may lag or be missing writes. |
| `head` | Primary then fallbacks, first `Some` wins, `Ok(None)` if all miss; unlike `get`, backend errors propagate immediately via `?` (`redundant.rs:224-234`). |
| `delete` | Delete from primary **and** every fallback **and** every replica, to avoid a deleted object being "resurrected" by a later fallback/replica read (`redundant.rs:201-222`). Secondary failures are `debug!`-logged and swallowed; **only a primary delete failure propagates** (`redundant.rs:204-206`, `redundant.rs:218-221`). |
| `list` | Primary only (`redundant.rs:236-243`) — the primary is the canonical namespace; merging listings across divergent backends would produce phantom or missing entries. |

### Metrics

| Metric | Type | Labels |
|---|---|---|
| `falcon_storage_put_total` | counter | `backend` = the individual backend's `name()`; `result` ∈ `ok` \| `err` \| `fallback_ok` \| `replica_ok` \| `replica_err` |
| `falcon_storage_put_seconds` | histogram | `backend` — records that backend's own attempt latency (see V2) |

Emission sites: `redundant.rs:113-116` (ok), `redundant.rs:121-122` /
`redundant.rs:162-163` (err), `redundant.rs:148-151` (fallback_ok),
`redundant.rs:284-287` / `redundant.rs:290-291` (replica_ok/err).

## Decisions

- **D1 — One wall-clock budget for the whole synchronous chain.** The
  recorder's frame loop is blocked while `put` runs; bounding the *total*
  primary→fallback time (default 10 s) caps how much live video one bad
  write can stall, matching the README's tolerance promise
  (`falcon-core/src/config.rs:153-157`). Rejected: per-backend timeouts
  (n backends × t each can stall the recorder unboundedly as n grows).
- **D2 — Replicas fan out only after a successful synchronous write.**
  Replicas are copies, not voters; replicating a write that then fails its
  budget would leave orphaned bytes with no DB row.
- **D3 — Reads never consult replicas.** Replicas are eventually consistent
  by construction; serving a read from one could return stale absence.
  Fallbacks are synchronous alternates and therefore fair game.
- **D4 — Delete everywhere, propagate only primary failure.** Secondary
  copies must die so `get`'s fallback path can't resurrect deleted video;
  but retention only needs the canonical copy gone to make progress, and it
  retries next sweep anyway ([../stream/retention.md](../stream/retention.md)).
- **D5 — `list` is primary-only.** The primary namespace is canonical
  (D4 keeps secondaries a subset modulo replication lag).
- **D6 — Distinct `BudgetExhausted` vs `AllBackendsFailed` errors.** An
  operator reacts differently to "storage is slow" (raise budget, fix
  network) than to "every backend rejects writes" (fix credentials/disk).

## Assumptions

- **A1** — A tokio runtime is available for `tokio::spawn` /
  `tokio::time::timeout`; replica tasks are fire-and-forget and may be
  abandoned mid-write at shutdown (crash-safety per
  [architecture.md](../architecture.md) A3 absorbs this).
- **A2** — Backend `put`s are idempotent per key, so the same body written
  to primary, fallback, and replicas (or re-written after a retry) is safe.
- **A3** — `body: Bytes` is cheaply cloneable (refcount, not copy), so
  fan-out does not multiply memory.
- **A4** — Backends do not share underlying storage; writing the same key to
  primary and fallback is redundancy, not conflict.

## Current deviations

- **V1** — Replicas are written **sequentially** inside a single spawned
  task (`falcon-storage/src/redundant.rs:273-297`: one `tokio::spawn`, then
  a `for` loop awaiting each replica in turn). Target (Design): concurrent
  fan-out — one task per replica or `join_all` — so one slow replica does
  not delay the others.
- **V2** — `falcon_storage_put_seconds` for `fallback_ok` records
  `started.elapsed()` measured from the **overall put start**
  (`falcon-storage/src/redundant.rs:150-151`), so a fallback's histogram
  sample includes the primary's failed-attempt time. Target (Design):
  per-backend attempt latency for every sample. The primary sample
  (`redundant.rs:115-116`) and the replica samples (per-replica `Instant`
  at `redundant.rs:281`, recorded at `redundant.rs:286-287`) already
  measure a single backend's attempt.
