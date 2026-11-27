---
title: "System architecture"
status: draft
---

**Owns:** every crate's `src/lib.rs` and `Cargo.toml` workspace edges, and `falcon-server/tests/topology.rs` — the crate boundaries, the dependency allowlist, the port rule, and each crate's public re-export surface.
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

Subsystem crates, one binary ([ADR 0029](https://github.com/justin13888/Falcon/blob/master/adr/0029-crate-topology.pkl)):

| Crate | Role |
|---|---|
| `falcon-core` | IDs, clock, config schema, errors, event bus, observability, shutdown, port traits (`DetectionSink`, `FaceGallery`) and the analysis records they carry |
| `falcon-media` | Frame contract, H.264/H.265 parsing, fMP4 muxer, the recorder's media-typed ports (`MotionGate`, `LivePartSink`); no IO |
| `falcon-ingest` | RTSP and synthetic ingest, keyframe and audio tees, stream probe, ONVIF client and WS-Discovery |
| `falcon-storage` | `Storage` trait, fs/S3/memory backends, redundancy, encryption |
| `falcon-db` | SQLite pool, migrations, repositories; the adapter for the vision ports |
| `falcon-record` | Recorder, per-camera chain supervision, retention and orphan sweeps |
| `falcon-vision` | Motion gates, keyframe decode, detection scheduler, faces, audio classification |
| `falcon-alerts` | Event delivery to external consumers (MQTT today) |
| `falcon-live` | HLS / LL-HLS assembly for live edges and playback |
| `falcon-api` | HTTP surface, auth |
| `falcon-cli` | Operator subcommands: discovery, camera-compatibility probe |
| `falcon-server` | Composition root: the `falcon` binary, `wire_*` modules, signals |
| `testkit` | Shared test fixtures (dev only) |

```mermaid title="Workspace crates and their production dependency edges"
flowchart LR
  core[falcon-core]
  media[falcon-media]
  ingest[falcon-ingest]
  storage[falcon-storage]
  db[falcon-db]
  record[falcon-record]
  vision[falcon-vision]
  alerts[falcon-alerts]
  live[falcon-live]
  api[falcon-api]
  cli[falcon-cli]
  server[falcon-server]
  core --> media & storage & db & alerts
  media --> ingest & record & live & vision
  ingest --> record & vision & cli
  storage --> record & live & api
  db --> record & live & api
  vision -. DetectionSink / FaceGallery ports .-> db
  record & vision & alerts & live & cli --> server
  media & ingest & live & vision --> api --> server
```

Rules:

- **`falcon-core` depends on nothing in the workspace**, and every crate may
  depend on it. It stays free of DB drivers, HTTP and ONNX.
- **Subsystems talk through ports where the diagram has no edge.** A
  crate depends only on the crates its edges above allow: `falcon-record`
  on `falcon-db`, `falcon-ingest`, `falcon-media` and `falcon-storage`;
  `falcon-vision` on `falcon-ingest` and `falcon-media`; `falcon-live` on
  `falcon-db`, `falcon-media` and `falcon-storage`; `falcon-api` on
  `falcon-db`, `falcon-ingest`, `falcon-live`, `falcon-media`,
  `falcon-storage` and `falcon-vision`. Any other work it needs from a
  subsystem goes through a trait instead of that subsystem's crate:
  `falcon-vision` writes detections, face matches and sound events through
  `DetectionSink` and reads enrollments through `FaceGallery`, both in
  `falcon-core`; `falcon-db` implements them on `Repositories`, which the
  composition root hands over. The recorder consults a `MotionGate` and
  publishes LL-HLS parts to a `LivePartSink`; both live in `falcon-media`
  because their signatures name media types, and are implemented in
  `falcon-vision` and `falcon-live`.
- **`falcon-media` is pure.** It has no network, storage or database
  dependency. `StreamError` is the stream's own vocabulary; `RecordError`
  and `LiveError` wrap it with the storage and database failures their
  crates add.
- **The edges are an allowlist.** `falcon-server/tests/topology.rs` reads
  `cargo metadata` and fails on any workspace dependency edge not listed
  there, so a new edge is a reviewed change to that list.

Each library crate's `lib.rs` is a flat re-export hub: modules are private
implementation detail; the public surface is what `lib.rs` re-exports.
Traits are `mockall`-mocked under `cfg(test)`; a crate exposes a `mocks`
feature only where another crate's tests consume its mocks (`falcon-core`,
`falcon-media`, `falcon-storage`, `falcon-db`, `falcon-vision`). See
[operations/testing.md](operations/testing.md).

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
                                              │ decode (NVDEC ▸ CPU fallback)
                                              ├──▶ MotionGate (luma/SSIM, zones) ──▶ recorder
                                              │ then sample-throttle inference
                                              ▼
                                    ObjectDetector (YOLOv8) ──▶ DetectionEvent rows + bus events
                                              │
                                    FaceDetector ▶ FaceEmbedder ▶ FaceMatcher
                                              │
                                    FaceMatch rows + bus events

camera audio ──▶ PCM ──▶ AudioClassifier ──▶ AudioEvent rows + bus events
                                              │ (optional, off by default)
                                              └──▶ forces the motion gate open
```

The analysis path is **strictly decoupled** from recording: it subscribes
to the keyframe bus (a lossy broadcast — if analysis lags, keyframes are
dropped, recording is never blocked) and writes only to its own tables and
the event bus. Two edges cross back toward recording and are deliberately
one-way and non-blocking, so no analysis failure can stall or stop a
recording: the motion gate's record/skip verdict
([stream/recording.md](stream/recording.md)) and the audio classifier's
force-open override ([cv/audio.md](cv/audio.md)). One edge runs the other
way, and is likewise one-way and non-blocking: the recorder publishes its
current recording and segment per camera, which the analyzers read to stamp
`recording_id`/`segment_id` on their events so an event can be resolved to
the video that produced it ([core/recording-cursor.md](core/recording-cursor.md)).
The analysis path can only *read* it, so D4's "recording never waits for
analysis" is unaffected. Each keyframe is decoded
**once** and the image handed to both consumers; the `detection.interval`
sampling throttle sits after the decode and gates inference only, because
the motion gate must see every keyframe while inference need not.

### The event bus

A process-internal broadcast bus (`falcon-core`) carries the domain event
taxonomy: `DetectionEvent`, `FaceMatchEvent`, `AudioEvent`,
`SegmentWritten`, `CameraStateChanged`, `SystemHealth`, plus a synthetic
`Lagged { lost }` marker injected when a subscriber falls behind. Producers
are the recorder, supervisor, and CV scheduler; consumers are the HLS
assembler and GraphQL subscriptions. The bus is fire-and-forget: publishing
with zero subscribers is a no-op. [core/event-bus.md](core/event-bus.md) is
the canonical statement of both the `Default` capacity and the capacity used
in server wiring; this document cross-references rather than restating them.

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
| keyframe tee → CV and motion gate | per-camera drop-oldest ring, capacity pinned in [stream/keyframes.md](stream/keyframes.md) | lossy latest-wins; recording never blocked | `falcon_keyframes_lagged_total{camera}` + `cv:keyframes:{id}` |
| CV scheduler | one decode per keyframe, then `detection.interval` sampling gates *inference* only, one keyframe in flight ([cv/pipeline.md](cv/pipeline.md)) | excess keyframes shed upstream (tee ring) | `falcon_cv_decode_failures_total` + `cv:camera:{id}` on chronic decode failure |
| CV → DB rows | deferred-write queue: 512 entries / 5 m max age ([cv/pipeline.md](cv/pipeline.md)) | drop-oldest / drop-expired, loudly | `falcon_cv_deferred_dropped_total` + `cv:persistence` |
| event bus fan-out | per-subscriber ring, capacity pinned in [core/event-bus.md](core/event-bus.md) | drop-oldest + in-stream `Lagged{lost}` marker | `falcon_event_bus_lagged_events_total` |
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
recovery; the container orchestrator restarts it, driven by a liveness
healthcheck ([operations/deployment.md](operations/deployment.md)). That
healthcheck probes **liveness and never readiness** — readiness is an alert
channel, not a kill switch ([api/http.md](api/http.md)), and a full disk
must not restart-loop the server at the moment an operator needs it up to
triage. The numeric targets this recovery model is held to — crash-to-ready
and the bounded loss window — are pinned in
[operations/backup-restore.md](operations/backup-restore.md). See
[core/shutdown.md](core/shutdown.md).

Persistence is two-plane and intentionally loosely coupled: SQLite holds
metadata (cameras, recordings, segments, events, faces, audit), object
storage holds segment bytes. The join key is the segment's `storage_key`
string — there is no transactional coupling between the planes, and
components are written to tolerate one plane leading the other (see
[db/schema.md](db/schema.md) A-numbers and
[stream/retention.md](stream/retention.md)).

### Public crate surfaces

The re-export lists in each `lib.rs` are the inter-crate contract; the
table above names what each crate is for. Additions to a public surface
belong to the doc that owns the module being exported, but the *existence*
of the export is governed here: nothing becomes `pub` in `lib.rs` without a
doc owning it.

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
  tracked as [#1](https://github.com/justin13888/Falcon/issues/1). The
  client half of that boundary is implemented in
  `falcon-ingest/src/onvif/` ([stream/onvif.md](stream/onvif.md)) —
  discovery, media, device information, PTZ calls, and pull-point events,
  the last of which feeds device-side motion into recording
  ([stream/recording.md](stream/recording.md) "ONVIF-triggered
  force-open"). The boundary is now implemented in full. Falcon
  never speaks vendor cloud APIs and never manages camera firmware —
  brand-specific integrations are an unbounded, untestable support matrix,
  and firmware management is a security liability that belongs to vendor
  tools. Rejected: per-brand "optimized" API clients, automatic firmware
  updates. Two surfaces now depend on this boundary being implemented: the
  PTZ mutations designed in [api/graphql.md](api/graphql.md), and the
  `falcon camera-test` compatibility program
  ([operations/camera-compatibility.md](operations/camera-compatibility.md)),
  which uses ONVIF `GetDeviceInformation` to make community compatibility
  reports verifiable rather than self-asserted.
- **D9 — Notification delivery is not Falcon's job.** Falcon emits events
  over MQTT and GraphQL subscriptions; Home Assistant and other automation
  consumers turn them into email, push, and SMS. They already own the
  user's notification preferences, quiet hours, and device registry, none of
  which Falcon has any business modelling. Rejected: a built-in SMTP client
  and mobile push integration (owning delivery retries, bounce handling, and
  per-user notification state is precisely the adjacent-job growth
  [philosophy.md](philosophy.md) T1 forbids); outbound webhooks as a
  *notification* feature (see [server/mqtt.md](server/mqtt.md)). The honest
  cost: an operator with no automation platform gets less out of Falcon than
  a comparable all-in-one NVR gives them. That is accepted, not overlooked.
- **D8 — Client surface: a first-party web frontend, and no native apps.**
  *(Revised. This decision previously pinned a deliberately minimal ops UI
  and rejected a bundled SPA outright; the SPA rejection is withdrawn. The
  rest of the boundary stands unchanged.)* The binary serves and embeds one
  first-party **web** NVR frontend — live grid, playback timeline with
  export, camera administration, face management, motion-zone editing, PTZ
  controls, browser PKCE login — described in
  [server/ops-ui.md](server/ops-ui.md). The withdrawn rejection was argued
  on "a second product to maintain," which is true and is the accepted
  cost: an NVR whose only first-party surface is a diagnostics page pushes
  every ordinary operator task — reviewing footage, adding a camera — onto
  software we do not ship, and the ecosystem has not filled that gap.
  What still holds, and is the durable half of this decision:
  **GraphQL remains the only API** ([api/graphql.md](api/graphql.md) D5) —
  the frontend is a client of the same public surface third parties use,
  granted no private endpoint, so a third-party client can always reach
  feature parity. **There are no first-party native mobile or desktop
  apps**; the web frontend is the whole first-party client story, and
  Home Assistant (MQTT discovery + HLS, S40/S41) remains a first-class
  consumer rather than a fallback. Rejected: native apps (a per-platform
  release, notification, and store-review burden with no capability the
  browser lacks here); a backend-for-frontend tier serving the UI privileged
  endpoints (it would make the first-party client structurally better than
  every other one).

## Assumptions

- **A1** — Deployment target is a single host (container or bare) with a
  persistent volume. The camera-count target is **~50 per node with NVDEC
  hardware decode, low tens on CPU-only decode**, so per-camera task chains
  and a single SQLite database remain adequate. The bottleneck is decode for
  analysis, not recording: recording is passthrough remuxing and nearly
  free. Sizing formulas, the NVDEC session-limit caveat, and host
  preparation are in [operations/host-setup.md](operations/host-setup.md);
  the target is a design goal that has not yet been measured.
- **A2** — Cameras speak RTSP carrying **H.264 or H.265**, both first-class
  and both recorded by passthrough remuxing; frames arrive as whole Annex-B
  access units. Cameras that carry audio deliver it over the same RTSP
  session. Audio is optional in every sense — many cameras have no
  microphone — so no component may assume its presence.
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
[`SLICES.md`](https://github.com/justin13888/Falcon/blob/master/SLICES.md).)
