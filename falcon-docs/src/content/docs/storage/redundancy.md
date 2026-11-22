---
title: "Redundant storage"
status: draft
---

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
  success: `result="ok"` counter, latency histogram, replica fan-out, return
  `Ok` (`redundant.rs:112-121`). An `Exhausted` attempt is terminal:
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
  list, replica fan-out, return `Ok` (`redundant.rs:157-170`). `Exhausted`:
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

### Replica fan-out (after success only)

`spawn_replicas` is called only on a successful primary or fallback put
(`redundant.rs:117`, `redundant.rs:168`) — replicas copy known-durable
writes, they never race an undecided one. It is a no-op with zero replicas
(`redundant.rs:302-304`); otherwise the body/key/content-type move into a
spawned tokio task and each replica's `put` runs **concurrently**, each
outcome recorded independently as `result="replica_ok"` +
per-replica latency, or `result="replica_err"` + a `warn!`
(`redundant.rs:307-331`). Replica errors never reach the caller. Each replica
runs in its own spawned task (`tokio::task::JoinSet`), so one slow replica
does not delay the others and wall-clock is the max, not the sum, of replica
latencies.

### Read/delete/list semantics

| Method | Behavior |
|---|---|
| `get` | Primary first. `NotFound` → silently try fallbacks; other errors → `warn!` and try fallbacks anyway. Fallbacks tried in order with the same rule. If nothing yields bytes: `StorageError::NotFound` (`redundant.rs:192-213`). **Replicas are never consulted on read** — they are asynchronous and may lag or be missing writes. |
| `head` | Primary then fallbacks, first `Some` wins, `Ok(None)` if all miss; unlike `get`, backend errors propagate immediately via `?` (`redundant.rs:239-249`). |
| `delete` | Delete from primary **and** every fallback **and** every replica, to avoid a deleted object being "resurrected" by a later fallback/replica read (`redundant.rs:215-237`). Secondary failures are `debug!`-logged and swallowed; **only a primary delete failure propagates** (`redundant.rs:219-221`, `redundant.rs:233-236`). |
| `list` | Primary only (`redundant.rs:251-258`) — the primary is the canonical namespace; merging listings across divergent backends would produce phantom or missing entries. |

### Metrics

| Metric | Type | Labels |
|---|---|---|
| `falcon_storage_put_total` | counter | `backend` = the individual backend's `name()`; `result` ∈ `ok` \| `err` \| `fallback_ok` \| `replica_ok` \| `replica_err` |
| `falcon_storage_put_seconds` | histogram | `backend` — records that backend's own attempt latency (fresh `Instant` per attempt) |

Emission sites: `redundant.rs:113-116` (ok), `redundant.rs:123-134` /
`redundant.rs:171-182` (err — both `Exhausted` and `Failed` attempts count),
`redundant.rs:158-161` (fallback_ok), `redundant.rs:320-323` /
`redundant.rs:326-329` (replica_ok/err).

## Decisions

- **D1 — One wall-clock budget for the whole synchronous chain.** The
  recorder's frame loop is blocked while `put` runs; bounding the *total*
  primary→fallback time (default 10 s) caps how much live video one bad
  write can stall, matching the README's tolerance promise
  (`falcon-core/src/config.rs:222-226`). Rejected: per-backend timeouts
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

None.
