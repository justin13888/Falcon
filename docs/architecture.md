# System architecture

**Owns:** `falcon-core/src/lib.rs`, `falcon-storage/src/lib.rs`, `falcon-db/src/lib.rs`, `falcon-stream/src/lib.rs`, `falcon-cv/src/lib.rs`, `falcon-api/src/lib.rs` — the crate boundaries, layering rule, and each crate's public re-export surface.
**Related:** every other document; start here.

## Purpose

Falcon is an open surveillance server: it ingests camera video, records it
as encrypted, redundantly stored fMP4 segments, runs object/face detection
on keyframes, and exposes everything — live HLS, recordings, detection
events, face identities — through a GraphQL API in a single binary. This
document fixes the system-level shape: crate layering, the two dataflows,
the process model, and the failure philosophy. Component internals live in
the per-component documents.

## Design

### Workspace layout and layering rule

Eight crates, one binary:

| Crate | Role | May depend on (workspace) |
|---|---|---|
| `falcon-core` | IDs, clock, config, errors, event bus, observability, shutdown | — (nothing) |
| `falcon-storage` | `Storage` trait, fs/S3/memory backends, redundancy, encryption | core |
| `falcon-db` | SQLite pool, migrations, per-aggregate repositories | core |
| `falcon-stream` | Camera ingest, recorder, muxing, HLS, retention, supervision | core, storage, db |
| `falcon-cv` | Detection scheduler, YOLO/ArcFace ONNX, face matching | core, db |
| `falcon-api` | GraphQL schema, OIDC auth, axum routes | core, storage, db, stream, cv |
| `falcon-server` | Composition root: CLI, wiring, signals | all of the above |
| `testkit` | Shared test fixtures | all of the above (dev only) |

The layering rule (stated in `falcon-core/src/lib.rs`): **every crate may
depend on `falcon-core`; `falcon-core` depends on nothing in the
workspace** and must stay free of DB drivers, HTTP, and ONNX. `falcon-cv`
deliberately does not depend on `falcon-stream` (it mirrors the keyframe
type instead — see [cv/pipeline.md](cv/pipeline.md)) and does not depend on
`falcon-storage` (models load from the local filesystem).

Each library crate's `lib.rs` is a flat re-export hub: modules are private
implementation detail; the public surface is what `lib.rs` re-exports.
Every library crate exposes a `mocks` cargo feature that enables
`mockall`-generated `Mock*` types for its traits; downstream crates consume
these in dev-dependencies. This is the workspace-wide testing convention
(see [operations/testing.md](operations/testing.md)).

### Dataflow 1 — recording path

```
camera (RTSP)                     per camera, one supervised task chain
   │
   ▼
CameraIngest ──(MediaFrame stream)──▶ tee_keyframes ──▶ Recorder
                                          │                │ cuts segments on keyframe
                                          ▼                ▼
                                   KeyframeBroadcaster   SegmentMuxer (fMP4)
                                   (feeds dataflow 2)      │
                                                           ▼
                                              Storage (encrypt → redundant fan-out)
                                                           │
                                              SegmentRepo row + SegmentWritten event
                                                           │
                                                           ▼
                                                    HlsAssembler window
                                                           │
                                          /streams/{camera_id}/playlist.m3u8 …
```

One `CameraSupervisor` per configured camera owns this chain: it connects
the ingest, hands the frame stream (wrapped by the keyframe tee) to the
`Recorder`, restarts with exponential backoff on failure, and publishes
camera-state transitions. Segments land in storage under
`cameras/{camera_id}/segments/recording-{recording_id}/…`, are recorded in
SQLite, and are announced on the event bus; the HLS assembler and GraphQL
subscriptions are pure consumers of those events.

### Dataflow 2 — analysis path

```
KeyframeBroadcaster ──(KeyframeNotice)──▶ DetectionScheduler
                                              │ sample-throttle, decode keyframe
                                              ▼
                                    ObjectDetector (YOLOv8) ──▶ DetectionEvent rows + bus events
                                              │
                                    FaceDetector ▶ FaceEmbedder ▶ FaceMatcher
                                              │
                                    FaceMatch rows + bus events
```

The analysis path is **strictly decoupled** from recording: it subscribes
to the keyframe bus (a lossy broadcast — if analysis lags, keyframes are
dropped, recording is never blocked) and writes only to its own tables and
the event bus.

### The event bus

A process-internal broadcast bus (`falcon-core`, capacity 2048 in the
server wiring) carries the domain event taxonomy: `DetectionEvent`,
`FaceMatchEvent`, `SegmentWritten`, `CameraStateChanged`, `SystemHealth`,
plus a synthetic `Lagged { lost }` marker injected when a subscriber falls
behind. Producers are the recorder, supervisor, and CV scheduler; consumers
are the HLS assembler and GraphQL subscriptions. The bus is fire-and-forget:
publishing with zero subscribers is a no-op. Details in
[core/event-bus.md](core/event-bus.md).

### Backpressure and degradation map (pinned)

Every hop in the two dataflows has an explicit bound, overflow policy, and
loss signal — no stage's backpressure behavior is emergent. The
degradation-signaling convention (edge-triggered `HealthSignal`,
component-name table, triple visibility) is pinned in
[core/event-bus.md](core/event-bus.md).

| Stage | Bound | Overflow policy | Loss/degradation signal |
|---|---|---|---|
| RTSP socket → ingest | TCP window (retina internal); `ingest.read_timeout` bounds silence, `ingest.connect_timeout` bounds setup ([stream/ingest.md](stream/ingest.md)) | TCP backpressure to the camera (interleaved) / RTP drops upstream (UDP) | `falcon_ingest_timeouts_total`, `falcon_ingest_invalid_frames_total`; supervisor backoff + `camera:{id}` |
| ingest → recorder | none (pull-driven, no queue): a slow segment `put` stops frame polling, bounded by `storage.fallback_budget` ([storage/redundancy.md](storage/redundancy.md)) | blocking backpressure into the socket layer above | `falcon_recorder_segment_upload_seconds`, `falcon_storage_put_*` |
| recorder `SegmentBuffer` | one segment of frames; `max_segment_duration` (8 s) forces a cut ([stream/recording.md](stream/recording.md)) | hard cut without a keyframe (`warn!`) | non-keyframe-aligned segment flagged in its row |
| keyframe tee → CV | 128-notice ring **per camera**, drop-oldest ([stream/keyframes.md](stream/keyframes.md)) | lossy latest-wins; recording never blocked | `falcon_keyframes_lagged_total{camera}` + `cv:keyframes:{id}` |
| CV scheduler | pre-decode `detection.interval` sampling + one keyframe in flight ([cv/pipeline.md](cv/pipeline.md)) | excess keyframes shed upstream (tee ring) | `falcon_cv_decode_failures_total` + `cv:camera:{id}` on chronic decode failure |
| CV → DB rows | deferred-write queue: 512 entries / 5 m max age ([cv/pipeline.md](cv/pipeline.md)) | drop-oldest / drop-expired, loudly | `falcon_cv_deferred_dropped_total` + `cv:persistence` |
| event bus fan-out | 2048-event ring per subscriber ([core/event-bus.md](core/event-bus.md)) | drop-oldest + in-stream `Lagged{lost}` marker | `falcon_event_bus_lagged_events_total` |
| MQTT publisher | rumqttc request channel, capacity 64 ([server/mqtt.md](server/mqtt.md)) | publish awaits channel space inside the MQTT task only; broker flaps absorbed by in-task reconnect | connection errors logged; bus consumption continues |
| disk (fs storage) | `storage.disk_min_free_bytes` watermark ([stream/retention.md](stream/retention.md)) | emergency oldest-first eviction to watermark + hysteresis (default on) | readiness `disk` degradation + `storage:disk` + eviction gauge/counter |

The design intent across every row: **recording never waits for analysis
or delivery** (loss is pushed toward the lossy, observable side channels),
and **any non-recoverable deficit is admin-visible** through the same
three mechanisms — a `falcon_*` metric, a structured log naming the tuning
key, and a persisted `SystemHealth` transition surfaced by GraphQL
`systemHealth` and MQTT.

### Process model and failure philosophy

Falcon is a **single process** supervising a fixed set of long-running
tokio tasks: one supervisor per camera, the retention sweeper, the CV
scheduler, the HTTP server, and the signal handler. Supervision is
deliberately coarse: every long-running task is spawned through
`spawn_supervised`, which ties it to one root `CancellationToken`, and
**any supervised task exiting — even cleanly — trips process-wide
shutdown** (panics are backstopped by `panic = "abort"` in the release
profile). There is no in-process restart of arbitrary
tasks (camera reconnects are handled *inside* the camera supervisor, which
is the one component designed to loop). The process is the unit of
recovery; the container orchestrator restarts it. See
[core/shutdown.md](core/shutdown.md).

Persistence is two-plane and intentionally loosely coupled: SQLite holds
metadata (cameras, recordings, segments, events, faces, audit), object
storage holds segment bytes. The join key is the segment's `storage_key`
string — there is no transactional coupling between the planes, and
components are written to tolerate one plane leading the other (see
[db/schema.md](db/schema.md) A-numbers and
[stream/retention.md](stream/retention.md)).

### Public crate surfaces

The re-export lists in each `lib.rs` are the inter-crate contract. In
brief: `falcon-core` exports IDs, `Clock`, `FalconConfig` + sub-configs,
error types, `Event`/`EventPayload`/`EventBus`/`BroadcastEventBus`,
observability init, and `GracefulShutdown`; `falcon-storage` exports
`Storage`, `StorageKey`, `ContentType`, backends, `RedundantStorage`,
`EncryptedStorage`, key vaults; `falcon-db` exports `Pool`, `DbError`,
domain row types, repository traits and their `Sqlx*` impls, and the
`Repositories` bundle; `falcon-stream` exports the ingest/muxer/motion
traits and impls, `Recorder`, `CameraSupervisor`, `RetentionSweeper`,
`KeyframeBroadcaster`, HLS types; `falcon-cv` exports the five CV traits,
their ORT and stub impls, and `DetectionScheduler`; `falcon-api` exports
`build_schema`-adjacent types, `api_router`, `ApiState`, the verifiers.
Additions to a public surface belong to the doc that owns the module being
exported, but the *existence* of the export is governed here: nothing
becomes `pub` in `lib.rs` without a doc owning it.

## Decisions

- **D1 — Trait-per-integration ("pluggable everything").** Every external
  integration (camera, muxer, detector, embedder, matcher, decoder,
  storage backend, key vault, token verifier, motion gate) is a Rust trait
  with at least one production impl, one stub/synthetic impl, and an
  auto-generated mock. Swapping an implementation is a one-line change in
  the composition root (`falcon-server/src/wiring.rs`). Rejected: feature
  flags per integration (combinatorial build matrix) and dynamic plugins
  (no ABI story in Rust).
- **D2 — Single binary, single process.** All components run in one
  process; scaling out (multiple recorder nodes, external queues) is
  explicitly out of scope for this design generation. Rejected:
  microservices — operational cost unjustified at home/SMB scale.
- **D3 — SQLite + object storage, no external services required.** The
  default deployment needs zero infrastructure beyond a volume. Rejected:
  Postgres (heavier default; SQLite in WAL mode is sufficient for the
  write rates involved: segments arrive at ~0.5 Hz per camera).
- **D4 — Events over calls.** Components communicate through the broadcast
  event bus rather than direct references wherever a consumer is optional
  (HLS, subscriptions). Only where ordering/durability matters (segment
  row insert) does the producer call the repository directly, *before*
  publishing the event.
- **D5 — Fail fast, restart whole.** Coarse supervision (D2's corollary):
  an unexpected task exit is a bug or an unrecoverable condition; the
  correct response is a clean process exit and an orchestrator restart,
  not a half-alive process. Camera reconnection is the sole in-process
  retry loop, because camera flaps are expected operation, not bugs.
- **D6 — `falcon-core` has no I/O dependencies.** Keeps compile times sane
  and prevents dependency cycles; it is the vocabulary crate.
- **D7 — ONVIF Profile S is the camera-integration boundary.** Cameras are
  integrated through open protocols only: RTSP URLs today, plus ONVIF
  Profile S (WS-Discovery, GetStreamUri/profiles, PTZ, pull-point events)
  tracked as [#1](https://github.com/justin13888/Falcon/issues/1). Falcon
  never speaks vendor cloud APIs and never manages camera firmware —
  brand-specific integrations are an unbounded, untestable support matrix,
  and firmware management is a security liability that belongs to vendor
  tools. Rejected: per-brand "optimized" API clients, automatic firmware
  updates.
- **D8 — Client surface: minimal first-party ops UI; everything else is a
  GraphQL client.** The binary serves one small operations UI (status,
  live view, diagnostics — [server/ops-ui.md](server/ops-ui.md)) for
  setup and troubleshooting. Daily-driver experiences are
  external consumers of the public surfaces: Home Assistant (via MQTT
  discovery + HLS, slices S40/S41) and any custom UI against GraphQL
  ([api/graphql.md](api/graphql.md) D5). There are no first-party native
  apps and no full-featured first-party NVR frontend. Rejected: a bundled
  SPA frontend (a second product to maintain; the ecosystem integrates
  better than we can reimplement it).

## Assumptions

- **A1** — Deployment target is a single host (container or bare) with a
  persistent volume; camera count is small (units to low tens), so
  per-camera task chains and a single SQLite database are adequate.
- **A2** — Cameras speak RTSP carrying H.264 (H.265 is a stretch goal;
  the frame contract already carries VPS for it). Frames arrive as whole
  Annex-B access units.
- **A3** — The process may be killed at any time; every component must be
  crash-safe (idempotent writes, tolerate metadata/bytes divergence,
  migrations on boot).
- **A4** — Clock: wall-clock time is trusted for retention and event
  timestamps; monotonic time for debounce/backoff. All time flows through
  the `Clock` trait so tests can be deterministic.

## Current deviations

None.

(These are the system-level rollups; the authoritative, itemized deviation
registers live in the component docs and are indexed in
[`SLICES.md`](../SLICES.md).)
