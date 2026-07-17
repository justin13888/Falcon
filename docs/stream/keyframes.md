# Keyframe broadcast and tee

**Owns:** `falcon-stream/src/keyframe.rs`, `falcon-stream/src/pipeline.rs`
**Related:** [ingest.md](ingest.md) (frame contract), [recording.md](recording.md) (downstream of the tee), [../cv/pipeline.md](../cv/pipeline.md) (subscriber), [../core/event-bus.md](../core/event-bus.md) (contrast: lag semantics), [../server/wiring.md](../server/wiring.md) (installation)

## Purpose

The recorder consumes every frame; the CV pipeline only wants keyframes.
`KeyframeBroadcaster` fans keyframes out to any number of subscribers (CV
scheduler, future webhooks) without touching the recording path, and
`tee_keyframes` is the adapter that feeds it from a live frame stream.
This is the hand-off point between dataflow 1 and dataflow 2 in
[../architecture.md](../architecture.md).

## Design

### `KeyframeNotice`

The broadcast payload (`falcon-stream/src/keyframe.rs:25-36`):

| Field | Type | Notes |
|---|---|---|
| `camera_id` | `CameraId` | |
| `codec` | `VideoCodec` | from the frame's `FrameKind::Video` |
| `payload` | `Bytes` | the keyframe's Annex-B access unit |
| `received_at` | `DateTime<Utc>` | copied from the frame |
| `params` | `Arc<StreamParameters>` | SPS/PPS the CV decoder needs; cheap to clone (`Bytes` inside are refcounted) |

### `KeyframeBroadcaster`

A thin wrapper over `tokio::sync::broadcast` (`keyframe.rs`).
`new(capacity)` sets the ring size; `Default` uses **capacity 64**;
`for_camera(camera_id, capacity)` labels the broadcaster with its camera,
and `with_health(HealthSignal)` attaches the `cv:keyframes:{id}` health
component ([../core/event-bus.md](../core/event-bus.md) component table).
The server wiring constructs **one broadcaster per teed camera** with
capacity 128 (`KEYFRAME_RING_CAPACITY`,
`falcon-server/src/wiring.rs`). Semantics:

- `publish` with zero subscribers is a **no-op** — the send result is
  discarded; expected during startup.
- `subscribe()` returns a `KeyframeStream`
  (`Pin<Box<dyn Stream<Item = KeyframeNotice> + Send>>`) built from a
  `BroadcastStream` with a stateful lag adapter: when a subscriber lags
  past the ring capacity, the oldest notices are dropped and the
  subscriber resumes from the oldest retained one — but the drop is
  **counted, logged, and health-signalled**, never silent:
  - `falcon_keyframes_lagged_total{camera}` is incremented by the lost
    count (unlabelled broadcasters count without the label);
  - a `warn!` names the lost count and ring capacity;
  - with a health component attached, the first lag in an episode
    degrades `cv:keyframes:{id}`, and delivery that stays clean for
    `RECOVER_AFTER_CLEAN_DELIVERIES` (**100**) consecutive keyframes
    recovers it.
  The *stream* still carries no gap marker (contrast the domain event
  bus's explicit `Lagged { lost }` event,
  [../core/event-bus.md](../core/event-bus.md)) — subscribers tolerate
  gaps by design (A3); observability rides the metric/health side-channel
  instead.

### Backpressure policy (tee → CV)

The tee-to-CV hop is a **bounded per-camera ring, drop-oldest**: the
recording path is never blocked or slowed by a lagging CV consumer, excess
keyframes beyond the ring capacity are lost latest-wins, and the loss is
observable per camera (metric + `cv:keyframes:{id}` degradation). One
broadcaster per camera means a slow consumer of one camera cannot cause —
or mask — loss on another. This row appears in the workspace backpressure
map ([../architecture.md](../architecture.md)).

### `tee_keyframes`

```rust
pub fn tee_keyframes(camera_id, params: Arc<StreamParameters>,
    broadcaster: Arc<KeyframeBroadcaster>, frames: FrameStream)
    -> impl Stream<Item = Result<MediaFrame, StreamError>> + Send
```

(`falcon-stream/src/pipeline.rs:20-45`.) Wraps a `FrameStream`: for every
`Ok` frame with `is_keyframe && FrameKind::Video(_)`, it publishes a
`KeyframeNotice` (cloning only the refcounted payload), then yields the
item unchanged — **all** frames, including errors, pass through to the
caller. The tee never filters, reorders, or blocks the recording path.

**Composition:** for every teed camera the supervisor installs the tee
between ingest and recorder — `ingest.start()` → `tee_keyframes(...)` →
`Recorder::run` — with that camera's own broadcaster; the CV scheduler
consumes a `select_all` merge of every teed camera's subscription (kept
alive by a chained `pending()` stream when no camera is teed). The
broadcaster is handed to each `CameraSupervisor` via
`with_keyframe_broadcaster` (`falcon-stream/src/supervisor.rs`), and the
wrap happens inside the supervised run loop on every reconnect. See
[../server/wiring.md](../server/wiring.md) and
[supervision.md](supervision.md).

## Decisions

- **D1 — Lossy by design: analysis must never block or slow recording.**
  A bounded broadcast ring where lagging subscribers drop the oldest
  keyframes is the whole point — the recorder's throughput is independent
  of how slow CV inference is, and a stale keyframe is worthless to
  analysis anyway. Dropped keyframes are acceptable *and observable*: the
  stream itself carries no gap marker (subscribers tolerate gaps, A3),
  but every drop is counted per camera and sustained loss degrades
  `cv:keyframes:{id}` — loss policy and loss visibility are separate
  concerns. Rejected: an unbounded channel (memory risk from raw video
  bytes) and backpressure onto the tee (would stall recording).
- **D1b — One broadcaster per camera.** Lag attribution needs the camera
  label at the point the `Lagged` error surfaces, which a shared ring
  cannot provide (the error carries only a count). Per-camera rings also
  isolate loss: one camera's slow consumer can't evict another camera's
  keyframes. Cost: one `select_all` merge in the CV task instead of one
  `subscribe()`.
- **D2 — Tee wraps the stream; the broadcaster stays passive.** The
  broadcaster knows nothing about frames or streams; `tee_keyframes` is
  the only coupling point. Keeps the broadcaster reusable for future
  producers and keeps ingest/recorder unaware that fan-out exists.
- **D3 — Parameters travel with every notice.** Each `KeyframeNotice`
  carries `Arc<StreamParameters>` captured at tee-install time, so a
  subscriber can decode any notice in isolation without a side-channel
  lookup; `falcon-cv` deliberately does not depend on `falcon-stream`
  and mirrors only what the notice carries
  ([../cv/pipeline.md](../cv/pipeline.md)).

## Assumptions

- **A1** — `is_keyframe` is set truthfully by the ingest
  ([ingest.md](ingest.md) D3); the tee does not re-inspect NAL types.
- **A2** — Keyframe rate is low (order 0.5–1 Hz per camera at 2 s GOPs),
  so a capacity-128 ring per camera (architecture A1) absorbs realistic
  CV stalls; sustained overflow indicates a real throughput deficit and
  is surfaced as `cv:keyframes:{id}` degradation rather than absorbed.
- **A3** — Subscribers tolerate gaps: every notice is self-contained
  (D3), so processing may resume at any notice after a drop.

## Current deviations

None.
