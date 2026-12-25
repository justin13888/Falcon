---
title: "Server wiring"
status: draft
---

**Owns:** `falcon-server/src/wiring.rs`, `falcon-server/src/wiring/generation.rs`, `falcon-server/src/camera_registry.rs`, `falcon-server/src/reconciler.rs`, `falcon-server/src/config_import.rs`
**Related:** [server/runtime](runtime.md), [configuration](../configuration.md), [architecture](../architecture.md), [core/shutdown](../core/shutdown.md), [core/event-bus](../core/event-bus.md), [stream/hls](../stream/hls.md), [stream/supervision](../stream/supervision.md), [stream/retention](../stream/retention.md), [cv/pipeline](../cv/pipeline.md), [cv/models](../cv/models.md), [api/http](../api/http.md), [api/auth](../api/auth.md), [storage/redundancy](../storage/redundancy.md), [storage/encryption](../storage/encryption.md)

## Purpose

`run_server` (`falcon-server/src/wiring.rs:35`) is the composition root:
the one place where configuration is turned into concrete implementations
and the whole dependency graph is assembled and run until shutdown
([architecture](../architecture.md) D1). This document pins the startup
order, the storage-stack construction, the release-safety guard, and — the
heart of it — the implementation-selection matrix.

## Design

### Startup order

1. `GracefulShutdown` root token (`wiring.rs:39`).
2. Signal handler task wired to it (`wiring.rs:41-44`,
   [server/runtime](runtime.md)).
   Then the probes (adr/0076): the supervised `heartbeat` task `/livez`
   reads, and the ops listener on `server.ops_bind`, serving
   `ops_router(OpsState { probes, metrics })` from a supervised task. The
   metrics handle goes **only** to the ops router, so `/metrics` is absent
   (404) from the main bind ([api/http](../api/http.md) route table). From
   here `/startupz` reports each step below as it completes.
3. The instance lock on SQLite, then the pool; migrations when
   `database.auto_migrate` (`wiring/wire_db.rs`). `/startupz` step
   `migrations` done. On PostgreSQL the server takes its place in the
   cluster here, and asks for cameras once the first generation is built.
4. `Repositories::from_pool` (`wiring.rs:50`).
5. Storage stack (`build_storage`, below) (`wiring.rs:53`). With
   encryption on, the master key is read and decoded once here, and every
   stored data key must be wrapped under it (adr/0051), so a bad or
   unrotated key fails boot; `/startupz` step `keys` done. After the model
   selection in step 8, step `models` is done.
6. Event bus: `BroadcastEventBus::new(2_048)`; then the supervised
   `health-recorder` task (`record_health_events`), which persists every
   `SystemHealth` bus event as a `system_events` row (severity `Up`→`Info`,
   `Degraded`→`Warn`, `Down`→`Error`) so the GraphQL `systemHealth` query
   observes live degradations; a failed insert is logged and skipped —
   health reporting never dies over bookkeeping
   ([core/event-bus](../core/event-bus.md) degradation-signaling
   convention).
7. HLS registry (`wiring.rs:59`).
7a. **Keyframe decoder.** Before any CV or motion-gate construction, build
   the one shared `OpenH264Decoder`, wrapped in `TimedDecoder`
   (`wire_vision::keyframe_decoder`). There is no backend to select
   (adr/0013).
8. CV implementation selection per the matrix (`wiring.rs:65-84`) and the
   shared `WallClock` (`wiring.rs:85`). This includes the
   `AudioClassifier`, selected **only when `audio.enabled = true`**
   (default `false`): a model that passes `ModelStore::ensure` gives
   `OrtYamnetClassifier`, a missing model gives `StubAudioClassifier` plus
   a startup `WARN`, and an integrity failure aborts. With
   `audio.enabled = false` no classifier is selected and the audio
   consumer task is **not spawned at all** — no idle task, no bus
   subscription, no `audio_events` writes.
9. The **runtime camera registry** (`CameraRegistry`,
   `falcon-server/src/camera_registry.rs` — the runtime lifecycle below) is
   constructed, then populated by the **reconciler**
   (`falcon-server/src/reconciler.rs`, adr/0046): every `cameras` row is
   turned into a `CameraConfig` — its stored settings, zones and masks,
   its credentials opened with the master key — and
   `CameraRegistry::start` builds the chain: HLS assembler, the live path teeing its ingest
   (`falcon-server/src/live_path.rs`, adr/0068), ingest +
   muxer + motion gate + `Recorder`, all owned by a `CameraSupervisor`
   spawned on a child token. Every camera gets **its own**
   `KeyframeBroadcaster::for_camera(id, KEYFRAME_RING_CAPACITY = 128)`
   carrying a `cv:keyframes:{id}` `HealthSignal`, handed to the supervisor
   via `with_keyframe_broadcaster` — which installs `tee_keyframes` inside
   the supervised chain ([stream/keyframes](../stream/keyframes.md)). A
   `snapshot-tap` task holds its latest keyframe in `Snapshots`
   (`falcon-server/src/snapshots.rs`, adr/0065), decoded only when a
   snapshot is asked for. A motion-gated camera
   also gets a forwarder task pumping its subscription into the motion
   gates' decode pump — motion gating is a decoded-keyframe consumer
   ([stream/keyframes](../stream/keyframes.md) "Two consumers") — and its
   `LumaDeltaGate` is registered in the `MotionGateDirectory` on start and
   removed on stop. A camera is **analysed** when object detection runs
   (`detection.enabled` and its model loaded) and
   `cameras.*.detection_enabled`: its chain adds a `camera-analyzer` task
   fed by an `analysis-substream` task reading `substream_url`, or, with
   no substream, by an `analysis-keyframes` task reading the broadcaster.
   `analysis_source` picks which (adr/0011). A camera neither gated nor
   analysed records normally and decodes nothing.
9a. **A camera that cannot start does not stop the server.** Its row is
   marked `unhealthy` with the reason, and the reconciler leaves it until
   its revision changes.
10. Retention sweeper, every 5 minutes (`wire_record.rs`, adr/0044). Each
    sweep reads every camera row and its stored recording settings
    (`recording_json`), or keep-forever for a camera with none (D6).
11. The analysis rig (adr/0011), **when object detection runs**: one
    `InferenceScheduler` pool over the detector, shared by every camera's
    analyzer, and the supervised `analysis-deferred-writes` task retrying
    the detection and face rows the analyzers deferred during a database
    outage every 5 s (cause `analysis-writes` on `cv:persistence`). With
    detection off or its model missing there is no rig and no camera is
    analysed. Separately, the `detection-scheduler` task is the **motion
    gates' decode pump**, spawned only when some camera has a `motion`
    recording mode: it consumes the registry's keyframe channel (a
    bounded mpsc, `CV_KEYFRAME_QUEUE_CAPACITY = 16`, fed by the gated
    cameras' forwarder tasks, kept alive by a chained `pending()` stream),
    decodes each keyframe once and feeds the `MotionGateDirectory`. Its
    detector is inert and it runs no face stack: detection and faces run
    in the analyzers. The
    supervised face-matcher refresh task on a 60s interval
    (`FACE_MATCHER_REFRESH_INTERVAL`, the safety net for out-of-band enrollment
    DB edits) is always started.
12. Disk monitor, only when a filesystem backend is configured: a
    `DiskMonitor` over every filesystem root
    ([storage/interface](../storage/interface.md)), sampled at construction
    and then every 60 s (`DISK_SAMPLE_INTERVAL`) by a supervised
    `disk-monitor` task (on `spawn_blocking` — a dying disk is when
    `statvfs` may stall). It feeds the disk gauges and, from the
    primary's root, the sweeper's eviction, never `/readyz` (adr/0076).
    With a persistent backend, the supervised `store-identity` task checks
    every store each minute ([storage/identity](../storage/identity.md));
    the first check runs as the storage stack is built, before chunk
    recovery.
    With encryption on, the supervised `key-provisioner` task stores
    the data keys of today, tomorrow and the day after for every camera
    and `system` at once and then hourly (`PROVISION_INTERVAL`), so a
    database backup taken at any time, even before its day's first pass,
    holds the keys of the next day's footage (adr/0052,
    [operations/backup-restore](../operations/backup-restore.md)); a
    failed pass is logged and retried.
13. GraphQL context/schema, token verifier, release-safety guard,
    `ApiState`, router = API merged with the HLS router, plus the ops-UI
    router when `server.enable_ui`
    ([server/ops-ui](ops-ui.md); `wiring.rs`).
14. Install the readiness probe (database, storage, store identity, camera
    ownership over the camera registry; never disk) into the shared `Probes`, so both
    listeners' `/readyz` answer from it.
15. Bind `server.bind` and serve with graceful shutdown on the root token.
16. Drain: join supervised tasks with a bounded timeout
    (`await_with_timeout`, 30s, [core/shutdown](../core/shutdown.md)), then
    drop the observability guard (`wiring.rs`).

Long-running tasks are started with `spawn_supervised` (the signal
handler, the retention sweeper, the CV scheduler, the face-matcher refresh
task, the `db-pool-metrics` sampler, the `health-recorder`, and — when
configured — the ops listener, the disk monitor, the `orphan-sweeper`
([stream/retention](../stream/retention.md)), the audio classification
consumer ([cv/audio](../cv/audio.md), only when `audio.enabled`)), from a
factory, so any exit before shutdown restarts the task after a jittered
backoff and never stops the process (adr/0054,
[core/shutdown](../core/shutdown.md)). **Camera-chain tasks** use the
registry's `spawn_chain`, which runs `supervise` under the chain's *own*
token, so removing or rebuilding a camera ends them. The camera
supervisor, the HLS bus listener, the CV keyframe forwarder, and the
camera's analyzer and its feed are all made again on restart. The
analysis channel exists once per chain, so its sender and receiver sit
behind locks and a new feed or analyzer carries on where the dead one
stopped (`AnalysisRig::camera_tasks`). A restarted analyzer degrades
`cv:camera:{id}` under the cause `analyzer-restart` until it has run
60 s without ending, and first closes the review items the dead one
left open.

### Runtime camera lifecycle

Camera CRUD is not a database operation with a restart attached: a camera
added through `addCamera` starts recording, a camera removed through
`removeCamera` stops, and both happen while the process keeps running. An
admin UI ([server/ops-ui](ops-ui.md)) that silently required a restart
would be worse than no admin UI — the operator would believe the camera was
live and it would not be.

The composition root therefore keeps a **`CameraRegistry`**
(`falcon-server/src/camera_registry.rs`): the live map
from `camera_id` to that camera's chain handle (its child
`CancellationToken`, the join handles of its `CameraSupervisor`,
bus-listener, and — when teed — CV-forwarder tasks, its HLS assembler
registration, its `KeyframeBroadcaster` when teed, and the
`config_revision` it was built from).

The database is the source of truth; the **`Reconciler`** makes the
registry match it (adr/0046). `reconcile(id)` compares the row's
`config_revision` with the running chain's: absent row ⇒ stop the chain;
no chain ⇒ start; older revision ⇒ rebuild; equal ⇒ nothing. It runs in
two ways:

- **After an API write**, through the **`CameraLifecycle`** trait handle in
  `ApiContext` (`falcon-api/src/context.rs`; the server-side impl is
  `ReconcilerLifecycle`): `camera_changed(id)` / `camera_removed(id)`.
- **On a 10 s poll** (`RECONCILE_INTERVAL`), which picks up a write made
  elsewhere — `falcon config import`, another replica, a direct edit.

The CV side is dynamic by construction: the scheduler consumes one bounded
mpsc channel owned by the registry, and each teed camera runs a forwarder
task pumping its own broadcaster subscription into it — adding or removing
a camera adds or removes a sender, never touches the scheduler. A full
channel backpressures the forwarder so the loss lands on that camera's
broadcast ring, preserving per-camera `cv:keyframes:{id}` lag accounting.

| Change | Effect |
|---|---|
| camera added | Build the chain exactly as step 9 does on a **new child token** of the generation, and insert the handle. |
| camera edited (any field, zones, masks, credentials) | **Teardown then rebuild**, not in-place mutation: cancel the camera's child token, await its chain with the same bounded timeout as shutdown, deregister its assembler, then build a fresh chain from the row. Rebuilding is one code path shared with add, whereas selective reconfiguration would be a matrix of partial-restart cases each with its own way to be subtly wrong. The rebuild is a **recording boundary**, not a data loss: the closed recording ends and a new one opens ([stream/recording](../stream/recording.md)). |
| camera removed | Cancel the child token, await the chain, deregister the HLS assembler, drop the broadcaster and its scheduler subscription, and remove the handle. Its footage is deleted with it: the rows by cascade, the objects at a later orphan sweep. A camera with footage under a hold, or being exported, cannot be removed ([stream/retention](../stream/retention.md)). |

Pinned properties:

- **The chain is cancelled, never detached.** Every rebuild and removal
  goes through the child token and awaits the join, so a camera can never
  have two concurrent chains writing segments under the same `camera_id`.
- **Failure to start is a camera state, not a request or process
  failure.** The API write has already committed; a chain that cannot be
  built marks the camera `unhealthy` with the reason, and the reconciler
  remembers the failed revision so the poll does not retry it every 10 s.
  The next edit retries. A camera that starts and *then* fails
  (unresolvable host, dead camera) is ordinary supervision
  ([stream/supervision](../stream/supervision.md)).

### Runtime generations (`wiring/generation.rs`)

The settings document (`[ingest]`, `[detection]`, `[face]`, `[audio]`)
feeds the models, the analysis rig, the audio rig, the scheduler and every
chain, so a settings change rebuilds them all as one **generation**: a
child shutdown scope holding the registry, the reconciler and its poll,
the analysis and audio tasks, and the API router. What does not depend on
settings — the pool, storage, the event bus, the HLS registry, auth, the
alert workers, the camera meters and `storage:writes` health the fault
monitor watches, the listeners — lasts across generations (`Lasting`).

`PUT /api/settings` saves the document, then asks the serve loop to
rebuild (`ReloadLifecycle`) and waits for the answer. The loop stops the
running generation, drains it (30 s), and starts the next. Between the two
the main listener answers `503` with `Retry-After: 1` (`RouterSlot`). A
generation that cannot start is rolled back: the previous settings start
again and the loop stores them again over the failed document unless a
newer one was saved meanwhile (`reload::SettingsRuntime`), whether or not
the writer still waits; the API answers 422. The loop
also polls the stored revision every 10 s, so an import or another
replica's write applies too; a document equal to the running one is not
rebuilt. Stored settings that cannot start at boot fall back to the
defaults with the `settings` health component degraded, rather than
refusing to start.

### Storage stack (`build_storage`, `wiring.rs:288-332`)

Secrets resolve through a `std::env::var` closure (`wiring.rs:289`).
`OpendalStorage::from_config` builds the primary and each entry of
`storage.fallbacks` / `storage.replicas`. Composition rule
(`wiring.rs:315-324`): with **no** fallbacks and **no** replicas, the
bare primary is used directly; otherwise everything is wrapped in
`RedundantStorage::new(primary, fallbacks, storage.fallback_budget)`, with
the database's `DbOutbox` when there are replicas. `spawn_replicators` then
starts one supervised task per replica, and `backup::spawn_snapshotter` the
`db-snapshot` task ([storage/redundancy](../storage/redundancy.md),
adr/0063). Finally, iff `storage.encryption.enabled`, the
whole stack is wrapped in
`EncryptedStorage::new(base, envelope)`, the chunk store seals through the
same `Envelope` (over the master key and the `data_keys` repository), and
the credential sealer shares it whether or not footage is encrypted
(`wiring.rs:325-331`) — encryption sits **outside** redundancy (D2).

### Release-safety guard

When the `dev-noauth` cargo feature is **not** compiled in and
`auth.enabled = false`, startup bails with *"auth.enabled = false but the
`dev-noauth` feature is not compiled in. Refusing to start without
auth."* (`wiring.rs:245-251`). The guard is feature-gated, not
profile-gated: a debug build without the feature refuses too. The runtime
`dev_noauth` flag handed to the API is exactly `!config.auth.enabled`
(`wiring.rs:252`); see [api/auth](../api/auth.md) for the two-layer
semantics.

### The implementation-selection matrix

Each integration point is a trait; this table is the selection contract
(target design — every row whose *Today* column differs is a numbered
deviation):

| Integration point | Config condition | Production impl | Fallback impl | Today |
|---|---|---|---|---|
| Camera ingest | `cameras.*.url` scheme | `RetinaCameraIngest` (`rtsp://`) | `SyntheticCameraIngest` (`synthetic://` only — explicit, never a fallback) | as designed: `build_camera_ingest` three-way dispatch — `rtsp://` ⇒ retina, `synthetic://` ⇒ synthetic with URL-tuned cadence, anything else ⇒ `WiringError::UnsupportedCameraScheme` (defensive; config validation already rejects it, [configuration](../configuration.md)) |
| Segment muxer | always | `Mp4SegmentMuxer` (fMP4) | — | as designed: `Mp4SegmentMuxer::new()` per camera (`wiring.rs:410`); `ConcatSegmentMuxer` is a test fixture only |
| Keyframe tee | every camera | `tee_keyframes` wrapping the camera's frame stream, feeding its `KeyframeBroadcaster` | — | as designed: each camera's own broadcaster (`for_camera` + `cv:keyframes:{id}` health, `camera_registry.rs`) is handed to its `CameraSupervisor` via `with_keyframe_broadcaster`; its `snapshot-tap` task holds the latest keyframe, a gated camera's forwarder task feeds the decode pump's bounded channel and a keyframe-analysed camera's `analysis-keyframes` task feeds its analyzer, so cameras join and leave at runtime |
| Motion gate | the camera's stored recording settings | `LumaDeltaGate` when some mode is `motion` — decoded-keyframe luma delta + SSIM built from the camera's `motion_*` thresholds ([stream/recording](../stream/recording.md)) | `AlwaysRecord` otherwise | as designed: `select_motion_gate(&cam_cfg, &analysis_capability)` builds the luma gate — carrying the step-7a decoder's codec capability (`analysis_capability_from_decoder`, exhaustive over `VideoCodec`), so a camera whose stream codec the decoder cannot decode **fails open and records continuously** instead of starving Idle ([stream/recording](../stream/recording.md) D11) — and registers it in the `MotionGateDirectory` (the `DecodedKeyframeSink` the scheduler feeds); `PayloadDeltaGate` is a dev/test stand-in no TOML value reaches; `cameras.*.zones` are resolved by `resolve_motion_zones` (a zone without `sensitivity` inherits `motion_sensitivity`) and rasterized to masks at gate construction — runtime `addCamera` cameras carry no zones ([stream/recording](../stream/recording.md) "Per-camera polygon zones") |
| Audio classifier | `audio.enabled` **and** `ModelStore::ensure(audio.model_path, audio.model_sha256)` succeeds ([cv/models](../cv/models.md)) | `OrtYamnetClassifier` | `StubAudioClassifier` + startup `WARN` naming the missing model ([cv/audio](../cv/audio.md#stubaudioclassifier)); **`audio.enabled = false` (the default) skips selection entirely and the audio task is never spawned** | as designed: `build_audio_rig` returns `None` with audio off (no classifier, no frame channel, no ingest audio, no tee, no task); enabled, `select_audio_classifier` runs `ModelStore::ensure` — present ⇒ `OrtYamnetClassifier` (threshold from `audio.confidence_threshold`), `ModelNotFound` ⇒ stub + loud `warn!`, `IntegrityFailed` ⇒ startup aborts. The rig's channel feeds one supervised `audio-analyzer` task fed by every chain's `tee_audio`; `audio.trigger_recording` wires the analyzer's `RecordingTrigger` to the `MotionGateDirectory`'s `force_open` ([stream/recording](../stream/recording.md) "Audio-triggered force-open") |
| Keyframe decoder | always | `OpenH264Decoder` (CPU, H.264 only) — one decoder handle shared by the CV scheduler and the motion gate | — | as designed: the step-7a decoder (wrapped in `TimedDecoder` for `falcon_cv_decode_seconds`) is the handle the scheduler consumes, and the motion gates ride the scheduler's pre-throttle decode through `with_motion_sink(MotionGateDirectory)` — one decode per keyframe, two consumers |
| Object detector | `detection.enabled` **and** `ModelStore::ensure(detection.model_path, detection.model_sha256)` succeeds ([cv/models](../cv/models.md)) | `OrtYoloDetector` (batched, on the configured execution provider) | none: no analysis rig, so no camera is analysed, with a startup `WARN` naming the missing model ([cv/detection](../cv/detection.md#missing-model-disables-analysis)) | as designed: `select_object_detector` runs `ModelStore::ensure` — file present ⇒ `OrtYoloDetector`, `ModelNotFound` ⇒ `None` + loud `warn!`, `IntegrityFailed` ⇒ startup aborts; `detection.enabled = false` skips detector selection; faces run only on tracked people, so `face.enabled` without a detector produces nothing (startup `WARN`); a camera is analysed when the rig exists and `cameras.*.detection_enabled` |
| Face detector | `face.enabled` + model via `ModelStore` (sha-verified) | `OrtScrfdDetector` or `OrtRetinaFaceDetector` | none: no face is matched or enrolled, with a startup `WARN` | as designed: `select_face_detector` runs `ModelStore::ensure(face.detector_model_path, face.detector_model_sha256)` — file present ⇒ `load_face_detector` picks SCRFD or RetinaFace by output count (score threshold from `face.detector_confidence`, execution provider and threads from `detection.*`), `ModelNotFound` ⇒ `None` + loud `warn!`, `IntegrityFailed` ⇒ startup aborts; skipped entirely when `face.enabled = false` |
| Face embedder | `face.enabled` + model via `ModelStore` (sha-verified) | `OrtArcFaceEmbedder` | none, as for the detector | as designed: `select_face_embedder` runs `ModelStore::ensure(face.embedder_model_path, face.embedder_model_sha256)` — file present ⇒ `OrtArcFaceEmbedder` (512-d, `[-1, 1]` inputs), `ModelNotFound` ⇒ `None` + `warn!`, `IntegrityFailed` ⇒ aborts. Both models present also build the API's `FaceEnroller` ([cv/face](../cv/face.md)); without it enrollment answers 503 |
| Plate reader | `plates.enabled` + object detector + both models via `ModelStore` (sha-verified) | `OrtPlateReader`, one for all cameras | none: no plate is read, with a startup `WARN` | as designed: `select_plates`; `IntegrityFailed` on either model ⇒ startup aborts (adr/0080) |
| Event search | `search.enabled` + all three files via `ModelStore` (sha-verified) | `OrtClip`, behind the API's `EventSearcher` and one supervised `event-search-embedder` task | none: no thumbnail is embedded and `/api/search` answers 503, with a startup `WARN` | as designed: `select_search`; `IntegrityFailed` on any file ⇒ startup aborts (adr/0081) |
| Event descriptions | `descriptions.enabled` + all four files via `ModelStore` (sha-verified) | `OrtSmolVlm`, behind one supervised `event-describer` task | none: nothing new is described, with a startup `WARN` when a file is missing; stored descriptions are still shown | as designed: `wire_describe.rs` |
| Face matcher | `face.enabled` | `CosineFaceMatcher` + periodic and mutation-triggered index refresh | — | as designed: matcher built unconditionally and carried in `GraphQLContext`; refreshed at startup, every 60s by a supervised task, and after each `enrollFace`/`deleteFaceIdentity` mutation (`wiring.rs`) |
| Retention | per camera | one supervised sweeper tiering, expiring and quota-trimming each camera's chunks by its effective recording settings (adr/0044) | — | as designed (`wire_record.rs`; [stream/retention](../stream/retention.md)) |
| Authentication | `auth.enabled`; OIDC when `auth.issuer` and `auth.audience` are set | `Authn` over the account store, with `OidcVerifier` when OIDC is configured; HLS behind `require_stream_access`; the one-time setup token logged while no account exists | every credential is the development admin (`dev-noauth` builds only) | as designed (`wire_api.rs`, [api/auth](../api/auth.md)) |
| HTTP middleware | `server.cors_allow_origins` | `CorsLayer` (policy in [api/http](../api/http.md)) + `TraceLayer` | — | as designed: `cors_layer(&server.cors_allow_origins)` + `TraceLayer::new_for_http()` layered on the merged router |
| `public_origin` | `server.public_origin` | use it verbatim | **required**: startup error when unset and `server.bind` is a wildcard address (`0.0.0.0`/`[::]`) — the fallback `http://{bind}` would be unusable | as designed: `resolve_public_origin` errors on wildcard binds, falls back to `http://{bind}` only for concrete loopback/routable binds |

### Pinned constants set here

| Constant | Value | Where |
|---|---|---|
| Event bus capacity | 2 048 | `wiring.rs` |
| Keyframe broadcaster capacity | 128 | `KEYFRAME_RING_CAPACITY`, `camera_registry.rs` |
| CV keyframe channel capacity | 16 | `CV_KEYFRAME_QUEUE_CAPACITY`, `wiring.rs` |
| Audio frame channel capacity | 256 | `AUDIO_FRAME_QUEUE_CAPACITY`, `wiring.rs` — the tees' shared hand-off to the `audio-analyzer`; `try_send`, drops shed analysis copies only ([cv/audio](../cv/audio.md) D3) |
| Decrypted fragment cache | 64 MiB for all cameras | `FRAGMENT_CACHE_BYTES`, `wiring.rs` ([stream/hls](../stream/hls.md)) |
| Camera defaults | segment 2 s, retention 0, gating off, CV opted in | `CameraSettings::default`, `falcon-core/src/config/settings.rs` (D6) |
| Reconcile and settings poll | 10 s | `RECONCILE_INTERVAL`, `reconciler.rs`; `wiring.rs` |
| Chain drain timeout (remove/rebuild) | 30 s | `CHAIN_DRAIN_TIMEOUT`, `camera_registry.rs` |
| Synthetic ingest cadence | default: keyframe every 30 frames, frame interval `segment_duration/30` (one keyframe per segment); overridden by `synthetic://…?fps=` (frame interval `1/fps`) and `?keyframe_every=` (`synthetic_cadence`) | `wiring.rs` |
| Retention sweep interval | 3 600 s | `wiring.rs` |
| Retention per-sweep cap | 200 segments (shared across cameras) | `RetentionConfig::new` |
| Scheduler `max_faces_per_frame` | 8 | `wiring.rs:194` |
| Face-matcher refresh interval | 60 s | `FACE_MATCHER_REFRESH_INTERVAL`, `wiring.rs` |
| Disk sample interval | 60 s | `DISK_SAMPLE_INTERVAL`, `wiring.rs` |

The recorder's `target_segment_duration` comes from
`cameras.*.segment_duration_seconds`; everything else uses
`RecorderConfig::defaults_for_camera` (`camera_registry.rs`).

## Decisions

- **D1 — One composition root.** All implementation choices live in
  `run_server`/`build_storage`; swapping an impl is a one-line change here
  and nowhere else ([architecture](../architecture.md) D1). Rejected: DI
  frameworks and per-crate factory registries.
- **D2 — Encrypt outside redundancy.** `EncryptedStorage` wraps the
  (possibly redundant) stack, so plaintext is encrypted once and every
  backend — primary, fallback, replica — stores identical ciphertext.
  Encrypting per-backend would multiply AEAD work and let an unencrypted
  replica slip in by construction. Rejected: redundancy-outside-encryption.
- **D3 — Fail fast at boot.** Any construction error (pool, migration,
  storage config, OIDC discovery, bind) aborts startup with an error;
  there is no degraded partial boot. Corollary of
  [architecture](../architecture.md) D5: the orchestrator restarts a
  clean failure faster than an operator debugs a half-alive process. The
  matrix's missing-model fallbacks (no detector, no faces, a stub
  audio model) are the deliberate exceptions: a missing *model file* degrades
  with a WARN because video recording must not be hostage to CV assets.
- **D4 — Config-driven selection, not cargo features.** The matrix keys
  off runtime config (URL scheme, `enabled` flags, model presence), so
  one binary serves dev, test, and prod. The only server cargo feature is
  `dev-noauth` (safety gate, [server/runtime](runtime.md)).
- **D5 — Camera writes reach the registry through a trait handle and a
  poll.** `ApiContext` carries `Arc<dyn CameraLifecycle>` (`falcon-api`),
  implemented by the server's `ReconcilerLifecycle`, so a write applies at
  once; the reconciler's poll covers every other writer. Both converge on
  one comparison of revisions, so applying twice is a no-op. Rejected:
  database notifications (`LISTEN`/`NOTIFY` exists on PostgreSQL only).
- **D6 — Every camera runs its stored settings.** A camera's whole
  configuration is one `CameraSettings` document on its row (adr/0046);
  an API-added camera without settings gets `CameraSettings::default()`:
  segment 2 s, detection and face opted in (still gated on the global
  switches). Its recording settings sit apart in `recording_json`
  (adr/0044); with none it records continuously and keeps footage
  forever. An import writes them for every camera it carries.
- **D7 — The CV scheduler consumes one registry-owned channel, not a
  rebuilt merge.** Rebuilding the scheduler's `select_all` merge on every
  camera change would mean restarting the scheduler (dropping its
  debounce/dedup state) or teaching it dynamic subscription management.
  Per-camera forwarder tasks into one bounded mpsc keep the scheduler
  oblivious to camera churn while the bounded hand-off preserves
  per-camera lag accounting on the broadcast rings. Rejected: scheduler
  restarts on camera change; an unbounded channel (hides backpressure).

## Assumptions

- **A1** — `FalconConfig` was loaded and validated before `run_server` is
  called ([server/runtime](runtime.md)); wiring re-validates nothing.
- **A2** — The scale target is **8 cameras with analysis on a 4-core CPU
  and no GPU** (adr/0011). One supervisor chain, one HLS assembler, and
  one bus-listener task per camera remains acceptable at that count — the
  per-camera task overhead is negligible next to decode cost, which is
  what actually sets the ceiling ([cv/pipeline](../cv/pipeline.md)). CPU,
  RAM, disk-throughput, and
  network sizing for a given camera count is
  [host setup](../operations/host-setup.md).
- **A3** — The process environment supplies secrets (S3 keys, master key)
  via env vars readable at wiring time (`wiring.rs:289`).

## Current deviations

None.

- *(V14 was discharged by S70: camera CRUD mutations act live through the
  `CameraRegistry` — `addCamera` starts the supervised chain, `updateCamera`
  rebuilds it, `removeCamera` tears it down — and runtime-created cameras are restored
  from their DB rows at boot ([api/graphql](../api/graphql.md)).
  Number retired, never reused.)*
- *(V15 was discharged by S64: `select_motion_gate` selects `LumaDeltaGate`
  from the camera's `motion_*` thresholds, registers it in the
  `MotionGateDirectory` the scheduler feeds pre-throttle, and
  `PayloadDeltaGate` is unreachable from configuration
  ([stream/recording](../stream/recording.md)). Zone configuration landed
  with S65 ([stream/recording](../stream/recording.md) "Per-camera polygon
  zones"). Number retired, never reused.)*
- *(V16 was discharged by S62, and its backend selection was later
  withdrawn with NVDEC (adr/0013). Number retired, never reused.)*
- *(V17 was discharged by S68: `build_audio_rig` gates the whole subsystem
  on `audio.enabled` — off means no classifier, no channel, no ingest
  audio, no tee, and no task at all; on, `select_audio_classifier` runs the
  present-or-stub-with-warn `ModelStore` selection and one supervised
  `audio-analyzer` task consumes the per-camera audio tees
  ([cv/audio](../cv/audio.md)). Number retired, never reused.)*
