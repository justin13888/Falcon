---
title: "Event bus"
status: draft
---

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
(`falcon-core/src/event_bus.rs:45-50`):

| Field | Type | Meaning |
|---|---|---|
| `id` | `EventId` | UUIDv7 — k-sortable, lets UIs dedupe/order without inspecting the payload |
| `at` | `Timestamp` | creation time, or the persisted row's time (see the constructors) |
| `payload` | `EventPayload` | the domain event |

Two constructors (`falcon-core/src/event_bus.rs:52-75`):

- `Event::new(payload)` mints a fresh envelope (new `EventId` +
  `Timestamp::now()`) — for events with no persisted row to borrow identity
  from: the bus's synthetic `Lagged` marker, camera-state changes, system
  health.
- `Event::with_identity(id, at, payload)` wraps a payload in an envelope
  carrying an **already-persisted row's identity** — the primary
  constructor for durable-row producers (detection events, face matches),
  which insert the row first and publish with `with_identity(row.id,
  row.occurred_at, payload)`. A subscriber's `Event.id` is then the same
  id the row has in the database, letting clients correlate a live event
  with its row (e.g. `acknowledgeDetection`,
  [api/graphql](../api/graphql.md)).

### Payload taxonomy

`EventPayload` is externally observable (GraphQL subscriptions serialize
it), so its serde form is contract: internally tagged with `type`,
`snake_case` variant names (`falcon-core/src/event_bus.rs:33-46`).

| `type` tag | Variant | Fields |
|---|---|---|
| `detection_event` | `DetectionEvent` | `camera_id: CameraId`, `recording_id: Option<RecordingId>`, `segment_id: Option<SegmentId>`, `label: String`, `confidence: f32`, `bbox: [f32; 4]` (x_min, y_min, x_max, y_max, original frame coords) (`falcon-core/src/event_bus.rs:69-78`) |
| `face_match_event` | `FaceMatchEvent` | `camera_id: CameraId`, `identity_id: FaceIdentityId`, `enrollment_id: FaceEnrollmentId`, `identity_name: String`, `similarity: f32`, `bbox: [f32; 4]` (`falcon-core/src/event_bus.rs:80-88`) |
| `face_seen` | `FaceSeen(FaceSeenEvent)` | `sighting: FaceSightingRow` (`id`, `camera_id`, `recording_id`, `segment_id`, `review_item_id`, `occurred_at`, `label`: `known` \| `unknown` \| `cant_tell`, `identity_id`, `confidence`, `bbox`), `identity_name: Option<String>` — published when a tracked person's face is first seen and once more if its label settles, both with the same `sighting.id` ([cv/face](../cv/face.md)). The envelope's `id` is the event's own, and the event goes out even when the row could not be written |
| `audio_event` | `AudioEvent` | `camera_id: CameraId`, `recording_id: Option<RecordingId>`, `segment_id: Option<SegmentId>`, `class: AudioClass`, `confidence: f32` — a classified sound event ([cv/audio](../cv/audio.md)); published **after** the `audio_events` row insert, the same durable-effects-first ordering `detection_event` follows |
| `segment_written` | `SegmentWritten(SegmentWrittenEvent)` | `camera_id: CameraId`, `recording_id: RecordingId`, `segment_id: SegmentId`, `sequence: u64`, `duration_seconds: f64`, `size_bytes: u64`, `storage_key: String` (`falcon-core/src/event_bus.rs:90-99`) |
| `camera_state_changed` | `CameraStateChanged(CameraStateChangedEvent)` | `camera_id: CameraId`, `state: CameraState`, `detail: Option<String>` (`falcon-core/src/event_bus.rs:101-106`) |
| `system_health` | `SystemHealth(SystemHealthEvent)` | `component: String`, `status: HealthStatus`, `detail: Option<String>` (`falcon-core/src/event_bus.rs:118-123`) |
| `review_item` | `ReviewItem(ReviewItemRow)` | the whole review item as written ([adr/0038](https://github.com/justin13888/Falcon/blob/master/adr/0038-review-items-zone-object-filters-and-analysis.pkl)); published by `PublishingReviewSink` **after** each upsert commits, for the alert engine and the event stream |
| `alert_notification` | `AlertNotification` | a notification for one user, recorded with its outbox deliveries before it is published ([server/alerts](../server/alerts.md)); the event stream sends it only to that user |
| `footage_evicted` | `FootageEvicted(FootageEvictedEvent)` | `camera_id: CameraId`, `limit: EvictionLimit` (`disk` \| `store_quota`), `chunks`, `event_chunks`, `bytes: u64`, `started_at`, `ended_at` — what one eviction pass took from one camera ([stream/retention](../stream/retention.md)), published after the footage is gone and before the limit's health recovers |
| `lagged` | `Lagged { lost: u64 }` | synthetic, emitted by the bus itself: `lost` = events dropped for *that subscriber* (`falcon-core/src/event_bus.rs:41-45`) |

### `CameraState` — the one canonical enum

`CameraState` lives here (`falcon-core/src/event_bus.rs:116-124`) and is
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
explicit string codec (`camera_state_as_db_str` / `parse_camera_db_state`,
`falcon-db/src/types.rs`) over the core enum — it does not maintain a
parallel enum. `HealthStatus`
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
per-subscriber backlog. `BroadcastEventBus::shared(capacity)` returns
`Arc<dyn EventBus>` (`falcon-core/src/event_bus.rs:164-168`).

**This section is the canonical statement of both capacity figures.** Two
numbers exist and both are intentional:

| Figure | Value | Where |
|---|---|---|
| `Default` capacity | **1024** | `falcon-core/src/event_bus.rs:171-175` — the library default, sized for tests and embedders that construct the bus directly |
| Server wiring capacity | **2048** | `falcon-server/src/wiring.rs:56` — the deployed value, doubled because the server runs the full producer set (recorder, supervisor, CV scheduler) against subscribers that may stall on network I/O |

Other documents **cross-reference this table rather than restating the
numbers**; a capacity change edits here and nowhere else. If a number
appears literally in another doc, that is drift to be repaired, not a
second source of truth.

There is no error type on this surface: publish cannot fail and subscribe
cannot fail, so the bus API is entirely infallible.

### `HealthSignal` — edge-triggered, cause-aggregating degradation reporting

`HealthSignal` (`falcon-core/src/event_bus.rs`) is the workspace-wide
convention for reporting a component's degrade/recover lifecycle. **One
instance represents ONE component's aggregate state.** It holds
`{component, bus, causes: Mutex<BTreeSet<String>>}` — a set of active
degradation causes:

- `degrade_cause(cause, detail)` adds a cause and publishes
  `SystemHealth { Degraded }` only on the aggregate healthy→degraded edge
  (the set was empty); a second cause on an already-degraded component
  publishes nothing.
- `recover_cause(cause, detail)` removes a cause and publishes
  `SystemHealth { Up }` only when the **last** cause clears; clearing an
  unset cause, or one of several, publishes nothing.
- `degrade(detail)` / `recover(detail)` are the single-writer convenience
  pair over one default cause — a failure loop calling `degrade` every
  iteration still produces exactly one event pair per episode, never a
  repeat storm.

**Sharing rule.** Because the edge trigger is per instance, two instances
naming the same component desynchronize: one's recovery publishes `Up`
while the other still holds a degradation, permanently masking it (the
S48/S63 `cv:camera:{id}` defect). Every writer of a shared component must
therefore obtain the signal from one construction point and degrade under
its own cause key. `HealthRegistry` (`falcon-core/src/event_bus.rs`) is
that construction point: `component(name)` returns the one shared
`Arc<HealthSignal>` per name (state survives between lookups), and
`forget(name)` drops a dynamic per-entity component's entry after its
owner recovered its causes (camera removal). The server wiring builds one
registry for the CV components and hands it to both the
`DetectionScheduler` and the `AudioAnalyzer`; components with a single
writer (`camera:{id}`, `cv:keyframes:{id}`, `storage:disk`, `storage:quota`)
may construct their `HealthSignal` directly — the instance is the
construction point.

Pinned component names (one signal **instance** per component; causes
listed where multiple writers overlap):

| Component | Emitted by | Degrades when |
|---|---|---|
| `camera:{id}` | `CameraSupervisor` ([stream/supervision](../stream/supervision.md)) | `unhealthy_after_failures` consecutive ingest failures, recovering on reconnect; cause `write-queue`: the write queue is dropping frames behind a stalled recorder, recovering when a keyframe finds room or the session ends (#31) |
| `cv:keyframes:{id}` | keyframe broadcaster subscriber ([stream/keyframes](../stream/keyframes.md)) | tee lag dropped keyframes; recovers after 100 consecutive clean deliveries |
| `cv:camera:{id}` | `DetectionScheduler` + `AudioAnalyzer`, one shared signal via the wiring's `HealthRegistry` ([cv/pipeline](../cv/pipeline.md), [cv/audio](../cv/audio.md)) | cause `video-decode`: `detection.decode_failure_threshold` consecutive keyframe-decode failures (recovers on first success); cause `codec`: the camera's codec is unsupported by the active decode backend (H.265, [cv/pipeline](../cv/pipeline.md) D7 codec gate; recovers only if the camera starts delivering a supported codec); cause `audio-decode`: the same threshold of consecutive audio access-unit decode failures ([cv/audio](../cv/audio.md) "Health"); cause `analyzer-restart`: the camera's analyzer ended unexpectedly and was made again, recovering once the new one has run 60 s ([server/wiring](../server/wiring.md), adr/0054); cause `analysis-rate`: the camera's detections stayed later than `detection.analysis_lag_threshold`, so it is analysed below the configured rate, recovering once that rate is restored or the analyzer stops ([cv/pipeline](../cv/pipeline.md#rate-shedding), adr/0062). The component publishes `Up` only when the last cause clears |
| `cv:persistence` | both `DeferredWriteQueue`s, one shared signal (causes `detection-writes` / `audio-writes`; [cv/pipeline](../cv/pipeline.md)) | deferred detection/face/audio rows dropped (overflow/expiry); each queue recovers its cause when it drains to empty — `Up` publishes once both have |
| `storage:disk` | retention sweeper eviction ([stream/retention](../stream/retention.md)) | footage is being evicted because a disk is short of room; recovers once enough is free |
| `storage:quota` | retention sweeper eviction | footage is being evicted to stay within `storage.store_quota_bytes`; recovers likewise |
| `storage:identity` | `store-identity` task ([storage/identity](../storage/identity.md)) | a store does not match the database, one cause per store; recovers once each is verified |
| `storage:replication` | one `Replicator` per replica, one shared signal ([storage/redundancy](../storage/redundancy.md)) | three passes in a row failed for a replica, one cause per replica; recovers once it takes something |
| `storage:writes` | every `Recorder`, one shared signal ([stream/recording](../stream/recording.md)) | a recording ended because storage refused its footage, one cause per camera; recovers once a whole chunk is stored, or the camera stops |
| `storage:snapshots` | `db-snapshot` task ([operations/backup-restore](../operations/backup-restore.md)) | the last database snapshot failed; recovers on the next that succeeds |
| `cluster:leases` | the server's lease keeper (`falcon-server/src/cluster.rs`) | this server could not renew its camera leases (adr/0075); recovers once it does |

New degradable components register their name in this table in the same
commit that introduces them (the SLICES.md Phase 6 slices each add one).
The per-stage backpressure map these components guard is pinned in
[../architecture.md](../architecture.md).

Every `SystemHealth` event is triply visible: the emitting site records a
`falcon_*` metric and a structured log naming the tuning config key, and
the server's `health-recorder` task ([server/wiring](../server/wiring.md))
persists the event as a `system_events` row (severity mapping `Up`→`Info`,
`Degraded`→`Warn`, `Down`→`Error`), which the GraphQL `systemHealth`
query/subscription surfaces.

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
- **A3** — Event timestamps (`Event::new` → `Timestamp::now()`) are advisory;
  they intentionally bypass the `Clock` trait because no logic branches on
  them — tests assert on payloads, not envelope times.

## Current deviations

- *(V3 was discharged by S68: the `audio_event` variant, the canonical
  `AudioClass` enum it carries (defined here, re-exported by `falcon-cv` —
  the `CameraState` pattern), and the audio analyzer that publishes it
  after the `audio_events` row insert all shipped with the sound event
  classification subsystem ([cv/audio](../cv/audio.md)). The addition was
  additive to the serde contract (a new `type` tag), so D4 did not make it
  breaking. Number retired, never reused.)*
- *(V4 was discharged by S62; the component it added was later removed
  with NVDEC (adr/0013). Number retired, never reused.)*
