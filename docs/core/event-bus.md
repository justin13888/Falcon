# Event bus

**Owns:** `falcon-core/src/event_bus.rs`
**Related:** [architecture](../architecture.md), [ids-and-time](ids-and-time.md), [db/schema](../db/schema.md), [stream/supervision](../stream/supervision.md), [stream/hls](../stream/hls.md), [api/graphql](../api/graphql.md)

## Purpose

The process-internal broadcast bus that decouples producers (recorder,
camera supervisor, CV scheduler) from optional consumers (HLS assembler,
GraphQL subscriptions). Every active subscriber sees every event; slow
subscribers lose events rather than applying backpressure to recording
([architecture](../architecture.md) D4).

## Design

### Envelope

Every published event is wrapped in `Event`
(`falcon-core/src/event_bus.rs:52-56`):

| Field | Type | Meaning |
|---|---|---|
| `id` | `EventId` | fresh UUIDv7 — k-sortable, lets UIs dedupe/order without inspecting the payload |
| `at` | `DateTime<Utc>` | creation time (`Utc::now()` in `Event::new`, `falcon-core/src/event_bus.rs:60-66`) |
| `payload` | `EventPayload` | the domain event |

### Payload taxonomy

`EventPayload` is externally observable (GraphQL subscriptions serialize
it), so its serde form is contract: internally tagged with `type`,
`snake_case` variant names (`falcon-core/src/event_bus.rs:33-46`).

| `type` tag | Variant | Fields |
|---|---|---|
| `detection_event` | `DetectionEvent` | `camera_id: CameraId`, `recording_id: Option<RecordingId>`, `segment_id: Option<SegmentId>`, `label: String`, `confidence: f32`, `bbox: [f32; 4]` (x_min, y_min, x_max, y_max, original frame coords) (`falcon-core/src/event_bus.rs:69-78`) |
| `face_match_event` | `FaceMatchEvent` | `camera_id: CameraId`, `identity_id: FaceIdentityId`, `enrollment_id: FaceEnrollmentId`, `identity_name: String`, `similarity: f32`, `bbox: [f32; 4]` (`falcon-core/src/event_bus.rs:80-88`) |
| `segment_written` | `SegmentWritten(SegmentWrittenEvent)` | `camera_id: CameraId`, `recording_id: RecordingId`, `segment_id: SegmentId`, `sequence: u64`, `duration_seconds: f64`, `size_bytes: u64`, `storage_key: String` (`falcon-core/src/event_bus.rs:90-99`) |
| `camera_state_changed` | `CameraStateChanged(CameraStateChangedEvent)` | `camera_id: CameraId`, `state: CameraState`, `detail: Option<String>` (`falcon-core/src/event_bus.rs:101-106`) |
| `system_health` | `SystemHealth(SystemHealthEvent)` | `component: String`, `status: HealthStatus`, `detail: Option<String>` (`falcon-core/src/event_bus.rs:118-123`) |
| `lagged` | `Lagged { lost: u64 }` | synthetic, emitted by the bus itself: `lost` = events dropped for *that subscriber* (`falcon-core/src/event_bus.rs:41-45`) |

### `CameraState` — the one canonical enum

`CameraState` lives here (`falcon-core/src/event_bus.rs:108-116`) and is
**the** camera lifecycle enum for the whole workspace. Its serde form and
its database string encoding are the same `snake_case` strings:

| Variant | String |
|---|---|
| `Connecting` | `connecting` |
| `Healthy` | `healthy` |
| `Degraded` | `degraded` |
| `Unhealthy` | `unhealthy` |
| `Disabled` | `disabled` |

`falcon-db` persists these strings in the `cameras.state` column via an
explicit string mapping (`as_str`/`parse`) on the core enum — it does not
maintain a parallel enum (see V1). `HealthStatus`
(`falcon-core/src/event_bus.rs:125-131`) is `up` / `degraded` / `down`,
also `snake_case`.

### Bus trait and implementation

`EventBus` (`falcon-core/src/event_bus.rs:136-147`) is the mockable
abstraction (auto-mocked under `cfg(test)` / the `mocks` feature):

- `publish(&self, event: Event)` — infallible, fire-and-forget. Publishing
  with zero subscribers is a no-op: `BroadcastEventBus` deliberately
  discards `broadcast::error::SendError`
  (`falcon-core/src/event_bus.rs:179-183`), because events are optional
  side-channels ([architecture](../architecture.md) D4); durable effects
  (DB rows) happen *before* the publish.
- `subscribe(&self) -> EventStream` — a
  `Pin<Box<dyn Stream<Item = Event> + Send>>`
  (`falcon-core/src/event_bus.rs:134`). Lag is mapped in-stream: a
  `BroadcastStreamRecvError::Lagged(n)` becomes a fresh
  `Event::new(EventPayload::Lagged { lost: n })` instead of an error or a
  dropped subscription (`falcon-core/src/event_bus.rs:185-194`). Consumers
  that need completeness (none today) must treat `lagged` as "resync from
  the database".

`BroadcastEventBus` wraps `tokio::sync::broadcast`; `capacity` is the
per-subscriber backlog. `Default` uses **1024**
(`falcon-core/src/event_bus.rs:171-175`); the server wiring constructs it
with **2048** (`falcon-server/src/wiring.rs:56`).
`BroadcastEventBus::shared(capacity)` returns `Arc<dyn EventBus>`
(`falcon-core/src/event_bus.rs:164-168`).

There is no error type on this surface: publish cannot fail and subscribe
cannot fail, so the bus API is entirely infallible (see V2 for the dead
`EventBusError` currently in the file).

## Decisions

- **D1 — Broadcast with bounded, lossy delivery.** Recording must never
  block on a slow UI websocket. `tokio::sync::broadcast` gives fan-out
  with per-subscriber ring buffers; overflow drops oldest and surfaces a
  `lagged` marker. Rejected: mpsc-per-consumer with routing (bookkeeping,
  and backpressure creeps back in), and an external broker (violates
  [architecture](../architecture.md) D2/D3 — no required infrastructure).
- **D2 — One flat bus, filter at the consumer.** All payload kinds share a
  single channel; consumers pattern-match (e.g. the HLS task keeps only
  `SegmentWritten`, `falcon-server/src/wiring.rs:108-113`). Event volume
  (~units/sec) makes topic routing pure overhead.
- **D3 — In-stream lag signaling.** `Lagged { lost }` as a payload variant
  means every consumer handles lag with the same match statement as domain
  events, and GraphQL can forward it to clients verbatim. Rejected:
  erroring the stream (forces resubscribe machinery on every consumer).
- **D4 — Serializable taxonomy as public contract.** The serde-tagged form
  is what GraphQL subscriptions and any future webhook sink emit; changing
  a tag or field name is a breaking API change and must update
  [api/graphql](../api/graphql.md) in the same PR.

## Assumptions

- **A1** — Single-process deployment: the bus never crosses a process
  boundary, so delivery is at-most-once, in-order per subscriber, with no
  persistence ([architecture](../architecture.md) D2).
- **A2** — Consumers requiring durability read the database; the bus is a
  notification layer, never the system of record.
- **A3** — Event timestamps (`Event::new` → `Utc::now()`) are advisory;
  they intentionally bypass the `Clock` trait because no logic branches on
  them — tests assert on payloads, not envelope times.

## Current deviations

- **V1** — `falcon-db` maintains a parallel `CameraDbState` enum with its
  own `as_str`/`parse` string mapping
  (`falcon-db/src/types.rs:25-53`), and the camera supervisor hand-maps
  `CameraState` → `CameraDbState` variant-by-variant
  (`falcon-stream/src/supervisor.rs:176-182`). The string values already
  match this document's table. Target: delete `CameraDbState`; `falcon-db`
  stores/parses the canonical `CameraState` via an explicit string mapping
  (cross-ref [db/schema](../db/schema.md)).
- **V2** — `EventBusError::Closed` is defined
  (`falcon-core/src/event_bus.rs:26-30`) and re-exported
  (`falcon-core/src/lib.rs:27`) but never constructed — `publish` swallows
  send errors by design. Target: remove the dead type and its re-export.
