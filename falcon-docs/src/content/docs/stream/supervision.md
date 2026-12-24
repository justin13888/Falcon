---
title: "Camera supervision"
status: draft
---

**Owns:** `falcon-stream/src/supervisor.rs`
**Related:** [ingest.md](ingest.md) (`CameraIngest::start`), [recording.md](recording.md) (`Recorder::run`), [keyframes.md](keyframes.md) (tee installation), [../core/event-bus.md](../core/event-bus.md) (`CameraStateChanged`, `SystemHealth`), [../core/shutdown.md](../core/shutdown.md), [../core/ids-and-time.md](../core/ids-and-time.md) (`Clock`), [../db/repositories.md](../db/repositories.md) (`CameraRepo::set_state`), [../server/wiring.md](../server/wiring.md)

## Purpose

One `CameraSupervisor` per running camera keeps its ingest → recorder
chain alive across camera flaps and panics: reconnect with jittered
exponential backoff, persist the camera's health state to the DB, and
publish state transitions so the GraphQL API and health surface stay
truthful. The supervisor itself runs under the chain's supervised restart
([../core/shutdown.md](../core/shutdown.md), adr/0054).

## Design

### Configuration

`SupervisorConfig` / `BackoffConfig` defaults
(`falcon-stream/src/supervisor.rs:25-59`), used as-is by wiring
(`falcon-server/src/wiring.rs:146-156`):

| Field | Default |
|---|---|
| `backoff.initial` | 1 s |
| `backoff.max` | 60 s |
| `backoff.multiplier` | 2.0 |
| `unhealthy_after_failures` | 3 (consecutive) |
| `write_queue_frames` | 2310 |

The delays come from `falcon_core::Backoff`: the base starts at `initial`,
is multiplied by `multiplier` after each delay up to `max`, and each delay
is drawn uniformly from `[base / 2, base]`, so cameras that drop together,
on a switch reboot, do not reconnect in step (adr/0054).

### The loop

`run(cancel)` (`supervisor.rs:101-173`) iterates until cancelled:

1. If already cancelled → mark `Disabled` (detail `"shutdown"`), return
   `Ok` (`supervisor.rs:106-110`).
2. Mark `Connecting`; call `ingest.start()` (`supervisor.rs:112-113`).
3. On success: mark `Healthy`, call `HealthSignal::recover` (publishes
   `SystemHealth{Up}` only if a `Degraded` was previously emitted — the
   edge-triggered contract, [../core/event-bus.md](../core/event-bus.md)),
   reset `consecutive_failures = 0` and the backoff to `initial`. When a `KeyframeBroadcaster` was installed via
   `with_keyframe_broadcaster`, wrap the stream with `tee_keyframes` here
   ([keyframes.md](keyframes.md)) so keyframes fan out to the CV pipeline;
   then pull the stream through the **write queue**
   (`falcon-record/src/pull_queue.rs`, #31): a task of its own reads the
   session, tees included, into a queue of `write_queue_frames` (2310: 30 s
   at 30 fps with 48 kHz AAC audio, whose frames take slots too) that `Recorder::run` reads with the same cancellation token.
   A recorder waiting on storage or the database never stops the session
   being read. A full queue drops frames, counted in
   `falcon_recorder_queue_dropped_frames_total`, until the next video
   keyframe finds room, so the recorder sees a discontinuity and never a
   group of pictures with a hole in it. While it drops, `camera:{id}` is
   degraded under the cause `write-queue`, recovered when a keyframe finds
   room or the session ends; the camera's state stays the session's, since
   the pull never awaits the database.
   - `Ok(recording_id)` → clean stream end; log and reconnect (failures
     stay 0).
   - `Err(StreamError::Shutdown)` → mark `Disabled`, return `Ok`.
   - `Err(other)` → `consecutive_failures += 1`.
   - A panic in the recorder or in the pull task (a demuxer or muxer bug)
     is caught there and counts as `Err`: logged with its message,
     `consecutive_failures += 1`, reconnect. The camera beside it never
     notices.
4. On `start` failure, or a panic inside `start`:
   `consecutive_failures += 1`.
5. Health verdict (`supervisor.rs`): if
   `consecutive_failures >= unhealthy_after_failures` → mark `Unhealthy`
   (detail `"{n} consecutive failures"`) **and** call
   `HealthSignal::degrade` on the `camera:{camera_id}` component (one
   `SystemHealth{Degraded}` per episode, not per retry — the
   edge-triggered contract); else if `> 0` → mark `Degraded`.
6. Increment **`falcon_camera_restarts_total`** (label `camera`) — on
   every iteration, including clean stream ends (`supervisor.rs:158-160`).
7. Backoff: `select!` between `cancel.cancelled()` (→ `Disabled`, return)
   and `clock.sleep(delay)` (`supervisor.rs:162-170`) — the sleep goes
   through the injected `Clock` so tests are deterministic; `delay` is
   the backoff's next jittered delay.

### State machine

States are `falcon_core`'s `CameraState`, persisted as pinned strings via
`CameraRepo::set_state` on **every**
transition, alongside a `CameraStateChanged` event
(`mark_state`, `supervisor.rs:175-200`). A `set_state` DB failure is
logged and swallowed — supervision never dies because bookkeeping did.
Once another server holds the camera's lease (adr/0075) neither is
written: the camera's state is that server's to tell.

| State | Entered when | Exits to |
|---|---|---|
| `Connecting` | top of every iteration | `Healthy` (start ok) or verdict state (start failed) |
| `Healthy` | `ingest.start()` succeeded; failures/delay reset | verdict state after recorder returns |
| `Degraded` | `0 < consecutive_failures < 3` | `Connecting` after backoff |
| `Unhealthy` | `consecutive_failures >= 3`; also emits `SystemHealth{Degraded}` | `Connecting` after backoff |
| `Disabled` | cancellation observed, or recorder returned `StreamError::Shutdown` | terminal; `run` returns `Ok` |

A clean stream end (recorder `Ok`) re-enters `Connecting` directly after
the backoff sleep without a `Degraded`/`Unhealthy` verdict, since
failures are 0.

### Test fixture

`FlakyIngest` — a `CameraIngest` that fails its first N `start` calls
then delegates to a `SyntheticCameraIngest` — lives in this module's
tests (`supervisor.rs:229-249`) and exercises the restart/backoff path.

## Decisions

- **D1 — Camera flaps and codec panics are operation, not process
  failures.** Cameras reboot, PoE switches flap, Wi-Fi drops, and a
  malformed stream can panic a parser: each is a failed session that
  reconnects with backoff and counts toward the unhealthy threshold. An
  error or panic escaping `run` itself is restarted by the chain's
  supervision (adr/0054), never the process.
- **D2 — Threshold-then-alarm.** Transient failures (< 3) only show as
  `Degraded`; the `SystemHealth{Degraded}` event and `Unhealthy` state
  fire at 3 consecutive failures, so one missed heartbeat never pages
  anyone. The counter resets only on a successful `start`, not on time
  elapsed.
- **D3 — State writes are best-effort, dual-published.** Every transition
  goes to both the DB (queryable truth for GraphQL) and the event bus
  (push for subscriptions), and neither failing stops supervision. Row
  and event carry the same payload, so consumers can use either.
- **D4 — Cancellation-aware backoff via injected `Clock`.** The backoff
  sleep is `clock.sleep` raced against the cancellation token, so
  shutdown is never delayed by up to 60 s and tests drive the loop with a
  test clock instead of real time.

## Assumptions

- **A1** — `ingest.start()` attempts exactly one connection and does not
  retry internally ([ingest.md](ingest.md) D4); otherwise backoff would
  compound.
- **A2** — `Recorder::run` returning `Err(StreamError::Shutdown)` is the
  only in-band shutdown signal from below; all other errors mean
  "reconnect".
- **A3** — The camera row exists before the supervisor starts
  (`set_state` updates, never inserts); the camera registry
  ([../server/wiring.md](../server/wiring.md)) creates supervisors only
  after boot reconciliation or a committed camera mutation has written the
  row. The one tolerated exception is mid-removal: `removeCamera` deletes
  the row before cancelling the chain, so the final `Disabled` `set_state`
  may hit zero rows — logged, swallowed, harmless.
- **A4** — One supervisor instance per camera per process; nothing
  serializes concurrent `set_state` writers for the same camera.

## Current deviations

None.
