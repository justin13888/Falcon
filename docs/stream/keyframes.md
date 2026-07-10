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

A thin wrapper over `tokio::sync::broadcast`
(`keyframe.rs:38-77`). `new(capacity)` sets the ring size; `Default` uses
**capacity 64** (`keyframe.rs:73-77`); the server wiring constructs one
shared broadcaster with **capacity 128**
(`falcon-server/src/wiring.rs:88`). Semantics:

- `publish` with zero subscribers is a **no-op** — the send result is
  discarded (`keyframe.rs:60-63`); expected during startup.
- `subscribe()` returns a `KeyframeStream`
  (`Pin<Box<dyn Stream<Item = KeyframeNotice> + Send>>`,
  `keyframe.rs:51`) built from a `BroadcastStream` with
  `filter_map(Result::ok)` (`keyframe.rs:66-70`): when a subscriber lags
  past the ring capacity, the `Lagged` error is **silently filtered out**
  and the subscriber resumes from the oldest retained notice. Dropped
  keyframes leave no trace in the stream (D1). Contrast the domain event
  bus, which injects an explicit `Lagged { lost }` marker event
  ([../core/event-bus.md](../core/event-bus.md)).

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

**Target composition:** for every camera the supervisor installs the tee
between ingest and recorder — `ingest.start()` → `tee_keyframes(...)` →
`Recorder::run` — with the per-process broadcaster shared across cameras
and subscribed once by the CV scheduler. See
[../server/wiring.md](../server/wiring.md) and
[supervision.md](supervision.md).

## Decisions

- **D1 — Lossy by design: analysis must never block or slow recording.**
  A bounded broadcast ring where lagging subscribers silently drop
  keyframes is the whole point — the recorder's throughput is independent
  of how slow CV inference is, and a stale keyframe is worthless to
  analysis anyway. Dropped keyframes are acceptable; that is why lag is
  filtered rather than surfaced (unlike the event bus's `Lagged` marker,
  where consumers need to know they missed domain events). Rejected: an
  unbounded channel (memory risk from raw video bytes) and backpressure
  onto the tee (would stall recording).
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
  so a capacity-128 ring shared across a small camera fleet
  (architecture A1) absorbs realistic CV stalls.
- **A3** — Subscribers tolerate gaps: every notice is self-contained
  (D3), so processing may resume at any notice after a drop.

## Current deviations

- **V1** — The tee is never invoked: wiring constructs the broadcaster
  and subscribes the CV scheduler to it, but deliberately leaves the bus
  unfed — the supervisor is handed the raw ingest, and the placeholder
  `let _ = keyframe_bus;` marks the gap
  (`falcon-server/src/wiring.rs:278-281`; the companion lint-suppression
  helper at `wiring.rs:334-339`). Consequently the `DetectionScheduler`
  receives zero keyframes — architecture V1's stream-side half. See
  [../server/wiring.md](../server/wiring.md).
- **V2** — Dead-code hack in the tee: `let _ = Utc::now();` sits at the
  end of the stream body to suppress an unused-import warning
  (`falcon-stream/src/pipeline.rs:43`). Target code imports only what it
  uses; the hack (and its cousins elsewhere, e.g.
  `falcon-stream/src/supervisor.rs:198-199`,
  [supervision.md](supervision.md) V1) goes away.
