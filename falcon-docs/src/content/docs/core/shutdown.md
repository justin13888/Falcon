---
title: "Graceful shutdown"
status: draft
---

**Owns:** `falcon-core/src/shutdown.rs`, `falcon-core/src/supervise.rs`
**Related:** [architecture](../architecture.md), [core/errors](errors.md), [server/wiring](../server/wiring.md), [server/runtime](../server/runtime.md)

## Purpose

The cooperative-cancellation primitive: one root token, child tokens for
every long-running task, and the supervision that restarts a task after
*any* exit before shutdown — error, panic, or even a clean return —
without taking the process down (adr/0030, adr/0054). A task is the unit
of recovery; only a signal or a fatal boot step stops the process.

## Design

### `GracefulShutdown`

`GracefulShutdown` (`falcon-core/src/shutdown.rs:20-71`) is a cheaply
cloneable handle around a single root
`tokio_util::sync::CancellationToken`:

| Method | Behavior |
|---|---|
| `new()` / `Default` | fresh root token |
| `child_token()` | child `CancellationToken`; fires when the root is cancelled — every task loop selects on `token.cancelled()` |
| `is_shutting_down()` | true iff the root has been cancelled |
| `trigger()` | cancel the root; idempotent, logs `graceful shutdown triggered` once (`falcon-core/src/shutdown.rs:54-59`) |
| `wait()` | await root cancellation (used by axum's `with_graceful_shutdown`) |

One instance is created in the composition root; the signal handler,
supervision helpers, and HTTP server all share clones of it. Cancellation
flows one way (root → children); children cannot cancel the root — only
`trigger()` does.

### `supervise` and `spawn_supervised` — exact semantics

```rust
pub async fn supervise<F, Fut>(name: &'static str, stop: CancellationToken,
                               backoff: Backoff, factory: F)
where F: FnMut() -> Option<Fut>, Fut: Future, Fut::Output: TaskExit
pub fn spawn_supervised<F, Fut>(name: &'static str, shutdown: GracefulShutdown, factory: F)
    -> JoinHandle<()>
where F: FnMut() -> Fut + Send + 'static, Fut: Future + Send + 'static, Fut::Output: TaskExit
```

`supervise` makes a task with `factory` and runs it under
`catch_unwind`, until `stop` fires. `TaskExit` is implemented for `()` and
`Result<T, E: Display>`. Any end before `stop` restarts the task:

- **Panic** (in the task, or in `factory` making it) → `error!` with the
  panic message, `cause="panic"`.
- **`Err(e)`** → `error!`, `cause="error"`.
- **Return** → `warn!` ("exited unexpectedly"), `cause="exit"`.

Each restart counts in `falcon_task_restarts_total{task, cause}` and waits
the `Backoff`'s next delay, raced against `stop`: 1 s doubling to 60 s,
each jittered uniformly over `[d/2, d]` (`jittered`), and back to 1 s
after a run of 60 s or more. `factory` returning `None` means the task
cannot be made again: supervision ends, logged at `error!`.

`spawn_supervised` spawns `supervise` for a process-wide worker with
`stop = shutdown.child_token()`, inside a `tracing` span
`supervised{task = name}` parented to `Span::current()`. It never calls
`shutdown.trigger()`. The task must honor `shutdown.child_token()` itself;
the helper does not inject the token. Camera chains use `supervise` with
the chain's own token ([server/wiring](../server/wiring.md)).

### Draining: `await_with_timeout`

```rust
pub async fn await_with_timeout(joins: impl IntoIterator<Item = JoinHandle<()>>,
                                timeout: Duration) -> usize
```

(`falcon-core/src/shutdown.rs:151-176`.) After `trigger()`, the caller
gathers its `JoinHandle`s and waits up to `timeout` for all of them.
Returns the number of tasks still pending: `0` when everything joined
(join errors, i.e. panicked tasks, are logged but still count as finished);
on timeout it returns the pending count and logs
`shutdown timed out waiting for tasks` with `pending` and `timeout_ms`
fields, letting the caller escalate (exit nonzero, let the orchestrator
SIGKILL).

There is no error type on this surface: shutdown coordination reports via
logs and the pending count, never via `Result`.

## Decisions

- **D1 — Any exit restarts the task, even `Ok`.** Every supervised task
  in Falcon is conceptually infinite (serve, sweep, supervise, record); a
  return before shutdown is a bug or an outage, and restarting the task
  keeps every camera recording through it (adr/0030, adr/0054). A task
  that keeps failing is visible in `falcon_task_restarts_total` and the
  logs, never silent. Rejected: tripping process shutdown, which stopped
  every camera for any one task's failure.
- **D2 — `CancellationToken` tree over broadcast channels or aborts.**
  Tokens are level-triggered (late subscribers still see cancellation),
  hierarchical, and cooperative — tasks get to flush segments and close
  the DB cleanly. `JoinHandle::abort` would drop I/O mid-write.
- **D3 — Supervision is a free function, not a task registry.** The
  composition root owns the list of handles and decides the drain order;
  the helper only standardizes restart + span naming. Keeps
  `falcon-core` free of runtime policy ([architecture](../architecture.md)
  D6).
- **D4 — Timeout reporting, not enforcement.** `await_with_timeout` never
  aborts stragglers; it reports so the binary can choose its exit code.
  The hard deadline belongs to the supervisor above the process (container
  runtime's SIGKILL).

## Assumptions

- **A1** — Every long-running future selects on its child token at its
  loop head; a task that ignores its token turns graceful shutdown into a
  timeout report, not a hang forever (the caller escalates).
- **A2** — Release builds run with `panic = "unwind"` (root
  `Cargo.toml`), so `catch_unwind` sees every panic; under `abort` D1's
  restart could never happen.
- **A3** — `trigger()` may be called from any thread/task at any time,
  including concurrently; idempotence is required and provided.

## Current deviations

None.
