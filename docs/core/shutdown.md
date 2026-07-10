# Graceful shutdown

**Owns:** `falcon-core/src/shutdown.rs`
**Related:** [architecture](../architecture.md), [core/errors](errors.md), [server/wiring](../server/wiring.md), [server/runtime](../server/runtime.md)

## Purpose

The cooperative-cancellation primitive behind [architecture](../architecture.md)
D5 ("fail fast, restart whole"): one root token, child tokens for every
long-running task, and supervision helpers that convert *any* task exit —
error, panic, or even a clean return — into process-wide shutdown. The
process is the unit of recovery; the orchestrator restarts it.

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

### `spawn_supervised` — exact semantics

```rust
pub fn spawn_supervised<F, T, E>(name: &'static str, shutdown: GracefulShutdown, fut: F)
    -> JoinHandle<()>
where F: Future<Output = Result<T, E>> + Send + 'static, E: Display + …
```

(`falcon-core/src/shutdown.rs:79-112`.) Spawns `fut` on tokio inside a
`tracing` span `supervised{task = name}` and watches its outcome:

- **`Err(e)`** → logs `error!` and calls `shutdown.trigger()`,
  unconditionally (`falcon-core/src/shutdown.rs:104-107`).
- **`Ok(_)`** → if shutdown is *not* already in progress, logs `warn!`
  ("exited Ok unexpectedly") and trips shutdown
  (`falcon-core/src/shutdown.rs:96-103`). A clean exit during shutdown is
  the expected wind-down and trips nothing.
- **Panic** → the task aborts; the spawned watcher never reaches its match
  arm, so the panic itself does not trigger the root — the process-level
  backstop is `panic = "abort"` in release profiles (root
  `Cargo.toml:142`), which kills the whole process. In dev builds a panic
  in a supervised task is observed only through its `JoinHandle`.

`spawn_supervised_unit` (`falcon-core/src/shutdown.rs:118-141`) is the same
contract for futures returning `()`: any return before shutdown is
"unexpected exit", `warn!` + `trigger()`.

The invariant both enforce: **a supervised task never ends silently.**
There is no restart policy here on purpose — the only in-process retry loop
is the camera supervisor's reconnect backoff, which lives *inside* its
supervised future ([stream/supervision](../stream/supervision.md)).

Both functions parent their span identically: an `info_span!` explicitly
parented to `Span::current()` at spawn time, so supervised tasks appear
under the caller's span (today they differ — see V1). `fut` must honor
`shutdown.child_token()` itself; the helpers do not inject the token.

### Draining: `await_with_timeout`

```rust
pub async fn await_with_timeout(joins: impl IntoIterator<Item = JoinHandle<()>>,
                                timeout: Duration) -> usize
```

(`falcon-core/src/shutdown.rs:146-171`.) After `trigger()`, the caller
gathers its `JoinHandle`s and waits up to `timeout` for all of them.
Returns the number of tasks still pending: `0` when everything joined
(join errors, i.e. panicked tasks, are logged but still count as finished);
on timeout it returns the pending count and logs
`shutdown timed out waiting for tasks` with `pending` and `timeout_ms`
fields, letting the caller escalate (exit nonzero, let the orchestrator
SIGKILL). Today's implementation over-reports on timeout — see V2.

There is no error type on this surface: shutdown coordination reports via
logs and the pending count, never via `Result` (the unconstructed
`ShutdownError` is being removed — [core/errors](errors.md) V1).

## Decisions

- **D1 — Any exit trips shutdown, even `Ok`.** Every supervised task in
  Falcon is conceptually infinite (serve, sweep, supervise, record); a
  return means either shutdown (fine) or a bug/unrecoverable condition, and
  a half-alive process that silently lost its retention sweeper is worse
  than a restart ([architecture](../architecture.md) D5). Rejected:
  per-task restart policies — they hide bugs and reintroduce the
  half-alive state this design exists to kill.
- **D2 — `CancellationToken` tree over broadcast channels or aborts.**
  Tokens are level-triggered (late subscribers still see cancellation),
  hierarchical, and cooperative — tasks get to flush segments and close
  the DB cleanly. `JoinHandle::abort` would drop I/O mid-write.
- **D3 — Supervision is a free function, not a task registry.** The
  composition root owns the list of handles and decides the drain order;
  the helper only standardizes exit → trigger + span naming. Keeps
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
- **A2** — Release builds run with `panic = "abort"` (root
  `Cargo.toml:142`), making D1's panic story process-fatal by
  construction.
- **A3** — `trigger()` may be called from any thread/task at any time,
  including concurrently; idempotence is required and provided.

## Current deviations

- **V1** — Span parenting is inconsistent between the two spawn helpers:
  `spawn_supervised` uses `info_span!("supervised", task = name)`
  (contextual default parent, `falcon-core/src/shutdown.rs:90`) while
  `spawn_supervised_unit` uses
  `info_span!(parent: Span::current(), …)` (explicit parent,
  `falcon-core/src/shutdown.rs:126`). Target: both explicit
  `parent: Span::current()`.
- **V2** — `await_with_timeout` returns the *total* handle count on
  timeout, not the number actually still pending
  (`falcon-core/src/shutdown.rs:162-169` returns `count` =
  `joins.len()`), contradicting its own doc-comment. Target: count the
  unfinished handles.
- **V3** — The shipped composition root never calls these helpers: all
  five long-running tasks are bare `tokio::spawn`s that log-and-swallow
  errors (`falcon-server/src/wiring.rs:43`, `:106`, `:160`, `:182`,
  `:209`), so a dead sweeper or CV scheduler does *not* stop the process,
  and `await_with_timeout` is unused. The authoritative deviation entry is
  [server/wiring](../server/wiring.md); recorded here because it voids D1
  in practice.
