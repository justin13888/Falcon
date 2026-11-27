---
title: "Server wiring"
status: draft
---

**Owns:** `falcon-server/src/wiring.rs`, `falcon-server/src/camera_registry.rs`, `falcon-server/src/ptz.rs`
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
3. SQLite pool; migrations when `database.auto_migrate` (`wiring.rs:46-49`).
4. `Repositories::from_pool` (`wiring.rs:50`).
5. Storage stack (`build_storage`, below) (`wiring.rs:53`).
6. Event bus: `BroadcastEventBus::new(2_048)`; then the supervised
   `health-recorder` task (`record_health_events`), which persists every
   `SystemHealth` bus event as a `system_events` row (severity `Up`→`Info`,
   `Degraded`→`Warn`, `Down`→`Error`) so the GraphQL `systemHealth` query
   observes live degradations; a failed insert is logged and skipped —
   health reporting never dies over bookkeeping
   ([core/event-bus](../core/event-bus.md) degradation-signaling
   convention).
7. HLS registry (`wiring.rs:59`).
7a. **Decode backend probe and selection.** Before any CV or motion-gate
   construction, resolve `decode.backend` (default `auto`): `nvdec`
   attempts an NVDEC probe (open a decoder session against the driver and
   decode a synthetic keyframe) and **aborts startup** on failure; `auto`
   runs the same probe and falls back to `OpenH264Decoder` on failure with
   a loud `WARN` naming the probe error and the throughput consequence;
   `cpu` skips the probe. Either outcome publishes a `cv:decode`
   `SystemHealth` component ([cv/pipeline](../cv/pipeline.md)) so the
   selected backend is visible in `/health/ready` and the GraphQL
   `systemHealth` query, not just in a boot log line an operator scrolled
   past. The probe runs on `spawn_blocking` — driver initialization can
   stall.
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
   constructed, then populated. Per configured camera: **database
   reconciliation first** — the camera's row is created (state
   `connecting`) or, if present, its name/url/transport refreshed from
   config, *before* anything else runs, because `recordings`/`segments`
   rows FK-reference `cameras` and the supervisor's `set_state` must have
   a row to hit (config is the identity source of truth; runtime state
   columns are untouched on update). Then `CameraRegistry::start` builds
   the chain: HLS assembler (bootstrap + register), a `SegmentWritten`
   bus-listener task feeding it, ingest +
   muxer + motion gate + `Recorder`, all owned by a `CameraSupervisor`
   spawned on a child token. A teed camera gets **its own**
   `KeyframeBroadcaster::for_camera(id, KEYFRAME_RING_CAPACITY = 128)`
   carrying a `cv:keyframes:{id}` `HealthSignal`, handed to the supervisor
   via `with_keyframe_broadcaster` — which installs `tee_keyframes` inside
   the supervised chain ([stream/keyframes](../stream/keyframes.md)) —
   plus a forwarder task pumping its subscription into the scheduler's
   keyframe channel, **when `(detection.enabled &&
   cameras.*.detection_enabled) ||
   (face.enabled && cameras.*.face_enabled) ||
   cameras.*.motion_gating`** — motion gating is a decoded-keyframe
   consumer ([stream/keyframes](../stream/keyframes.md) "Two consumers"),
   so a gated camera is always teed; its `LumaDeltaGate` is registered in
   the `MotionGateDirectory` on start and removed on stop. A camera opted
   out of all three records normally but is never teed to the CV
   pipeline.
9a. **Runtime-camera resurrection.** Every `cameras` row absent from the
   config map — created through `addCamera` in an earlier run — gets a
   chain too, built from the row with the pinned runtime defaults (D6), so
   a camera added through the admin surface keeps recording across
   restarts. Any start failure aborts boot (D3).
10. Retention sweeper, hourly interval (`wiring.rs`). Its camera set is the
    **config-declared** cameras; runtime-added cameras carry
    `retention_days = 0` (D6), which the sweeper would skip anyway.
11. `DetectionScheduler` consuming the registry's keyframe channel (a
    bounded mpsc, `CV_KEYFRAME_QUEUE_CAPACITY = 16`, fed by the per-camera
    forwarder tasks), kept alive by a chained `pending()`
    stream so the supervised task never exits early when no camera is teed
    (`max_faces_per_frame: 8`) — spawned **when `detection.enabled ||
    face.enabled || any camera has motion_gating = true`**; only with all
    three off is the channel never created and no camera teed. When
    detection is off, the scheduler's object detector is an inert
    `StubObjectDetector` so the same scheduler still drives the face stack
    and/or acts as the motion-gate decode pump: it decodes every delivered
    keyframe once, feeds the `MotionGateDirectory` sink before its sampling
    throttle, and only then samples for inference (decode-then-throttle,
    [stream/keyframes](../stream/keyframes.md)). The
    supervised face-matcher refresh task on a 60s interval
    (`FACE_MATCHER_REFRESH_INTERVAL`, the safety net for out-of-band enrollment
    DB edits) is always started.
12. Disk monitor, only when a filesystem backend is configured: a
    `DiskMonitor` over every filesystem root
    ([storage/interface](../storage/interface.md)), sampled at construction
    and then every 60 s (`DISK_SAMPLE_INTERVAL`) by a supervised
    `disk-monitor` task (on `spawn_blocking` — a dying disk is when
    `statvfs` may stall). Its handle feeds the readiness `disk` check.
13. GraphQL context/schema, token verifier, release-safety guard,
    `ApiState`, router = API merged with the HLS router, plus the ops-UI
    router when `server.enable_ui`
    ([server/ops-ui](ops-ui.md); `wiring.rs`).
14. Ops listener, only when `observability.metrics_bind` is set: bind it,
    serve `ops_router(OpsState { metrics, readiness })` from a supervised
    task with the same graceful-shutdown token. The metrics handle then goes
    **only** to the ops router — `ApiState.metrics = None`, so `/metrics`
    is absent (404) from the main bind
    ([api/http](../api/http.md) route table).
15. Bind `server.bind` and serve with graceful shutdown on the root token.
16. Drain: join supervised tasks with a bounded timeout
    (`await_with_timeout`, 30s, [core/shutdown](../core/shutdown.md)), then
    drop the observability guard (`wiring.rs`).

Long-running tasks are started with `spawn_supervised` /
`spawn_supervised_unit` (the signal handler, the retention sweeper, the CV
scheduler, the
face-matcher refresh task, the `db-pool-metrics` sampler, the
`health-recorder`, and — when
configured — the ops listener, the disk monitor, the `orphan-sweeper`
([stream/retention](../stream/retention.md)), the audio classification
consumer ([cv/audio](../cv/audio.md), only when `audio.enabled`), and the
MQTT publisher ([server/mqtt](mqtt.md))) so any task exit trips
process-wide shutdown
([architecture](../architecture.md) D5,
[core/shutdown](../core/shutdown.md)). **Camera-chain tasks** (each camera
supervisor, HLS bus-listener, and CV keyframe forwarder) use the
registry's `spawn_chain` variant with one deliberate deviation from that
contract: an `Ok` exit after the chain's *own* token was cancelled is a
deliberate removal or rebuild and trips nothing; every other exit —
an error, or an `Ok` with the chain token intact — still trips
process-wide shutdown (D5).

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
registration, and its `KeyframeBroadcaster` when
teed). Boot populates it by running the per-camera step (step 9)
for every configured camera and step 9a for every runtime-created DB row;
afterwards it is the single mutation point.
It reaches the GraphQL layer as the **`CameraLifecycle`** trait handle in
`GraphQLContext` (`falcon-api/src/context.rs`; the server-side impl is
`RegistryCameraLifecycle`), so the camera
mutations act on it after their DB write commits
([api/graphql](../api/graphql.md)). The CV side is dynamic by
construction: the scheduler consumes one bounded mpsc channel owned by the
registry, and each teed camera runs a forwarder task pumping its own
broadcaster subscription into it — adding or removing a camera adds or
removes a sender, never touches the scheduler. A full channel
backpressures the forwarder so the loss lands on that camera's broadcast
ring, preserving per-camera `cv:keyframes:{id}` lag accounting.

| Mutation | Effect after the DB write commits |
|---|---|
| `addCamera` | Build the chain exactly as step 9 does — ingest per URL scheme, muxer, motion gate, `Recorder`, HLS assembler bootstrap + register, `SegmentWritten` listener — on a **new child token** of the root, and insert the handle. If the camera qualifies for teeing (`(detection.enabled && detection_enabled) \|\| (face.enabled && face_enabled) \|\| motion_gating` — runtime cameras carry `motion_gating = false` per D6), its `KeyframeBroadcaster` is created and its subscription added to the scheduler's merged stream. |
| `updateCamera` | **Teardown then rebuild**, not in-place mutation: cancel the camera's child token, await its chain with the same bounded timeout as shutdown, deregister its assembler, then build a fresh chain from the updated row. A URL, transport, segment-duration, or CV-opt-in change touches every stage of the chain; rebuilding is one code path shared with add, whereas selective reconfiguration would be a matrix of partial-restart cases each with its own way to be subtly wrong. The rebuild is a **recording boundary**, not a data loss: the closed recording ends and a new one opens ([stream/recording](../stream/recording.md)). |
| `removeCamera` | Cancel the child token, await the chain, deregister the HLS assembler, drop the broadcaster and its scheduler subscription, and remove the handle. Segments already written are **not** deleted by the mutation; retention owns byte deletion ([stream/retention](../stream/retention.md)). |
| `setCameraZones` / `clearCameraZones` | **Rebuild from the stored base config** (`CameraRegistry::rebuild_current` via `camera_zones_changed`): every chain stores the base `CameraConfig` it was requested with, and `start` resolves the effective zones through the one merge point (`config_with_zone_override`) — the committed `zones_json` override when set, the base zones otherwise ([stream/recording](../stream/recording.md) precedence rule). Rebuilding from the *base* (not the previously merged config) is what makes clearing work: a deleted override falls back to config zones, never to a stale copy. Same recording boundary as `updateCamera`; a camera with no running chain is a no-op and the persisted zones apply at its next start. An override that fails zone validation (out-of-band edit) refuses the chain build loudly. |

Pinned properties:

- **The chain is cancelled, never detached.** Every rebuild and removal
  goes through the child token and awaits the join, so a camera can never
  have two concurrent chains writing segments under the same `camera_id`.
- **Failure to start is a mutation error, not a process failure.** A
  camera whose ingest cannot be constructed (unsupported scheme) returns a
  GraphQL error and leaves the registry
  untouched — construction is fallible *before* anything registers or
  spawns, and `addCamera` additionally compensates by deleting the
  just-created row so no poison row survives for the next boot. The
  mutations also refuse an unparsable or non-`rtsp`/`synthetic` URL up
  front ([api/graphql](../api/graphql.md)), so the chain-start failure
  path is defensive, not routine. The D3 fail-fast-at-boot rule governs
  *boot*, and one bad
  admin form submission must not take down a recording server. A camera
  that starts and *then* fails (unresolvable host, dead camera) is
  ordinary supervision
  ([stream/supervision](../stream/supervision.md)) — it flaps and retries
  like any other.
- **Config is still the boot source of truth** — for identity. The
  reconciliation in step 9 continues to refresh config-declared cameras'
  name/url/transport on startup. A camera created at runtime and absent
  from the config file survives restarts because it is a `cameras` row —
  step 9a rebuilds its chain from the row with the pinned runtime defaults
  (D6); a camera whose config entry and DB row disagree resolves to config
  at boot, unchanged. The one pinned exception is **zones**: reconciliation
  never touches `cameras.zones_json`, and a non-NULL override beats the
  config file's zones at every chain build
  ([stream/recording](../stream/recording.md) precedence rule).
- **MQTT discovery follows.** A camera added or removed at runtime
  re-emits (or clears) its Home Assistant discovery entries rather than
  waiting for a restart ([server/mqtt](mqtt.md) A3).

### Storage stack (`build_storage`, `wiring.rs:288-332`)

Secrets resolve through a `std::env::var` closure (`wiring.rs:289`).
`OpendalStorage::from_config` builds the primary and each entry of
`storage.fallbacks` / `storage.replicas`. Composition rule
(`wiring.rs:315-324`): with **no** fallbacks and **no** replicas, the
bare primary is used directly; otherwise everything is wrapped in
`RedundantStorage::new(primary, fallbacks, replicas,
storage.fallback_budget)`. Finally, iff `storage.encryption.enabled`, the
whole stack is wrapped in
`EncryptedStorage::new(base, ChaCha20Encryption::new(build_key_vault(…)))`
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
| Keyframe tee | always | `tee_keyframes` wrapping each camera's frame stream, feeding that camera's `KeyframeBroadcaster` | — | as designed: each teed camera's own broadcaster (`for_camera` + `cv:keyframes:{id}` health, `camera_registry.rs`) is handed to its `CameraSupervisor` via `with_keyframe_broadcaster`; a per-camera forwarder task feeds the CV scheduler's bounded channel, so teed cameras join and leave at runtime |
| Motion gate | `cameras.*.motion_gating` | `LumaDeltaGate` when `true` — decoded-keyframe luma delta + SSIM built from the camera's `motion_*` thresholds ([stream/recording](../stream/recording.md)) | `AlwaysRecord` when `false` | as designed: `select_motion_gate(&cam_cfg, &analysis_capability)` builds the luma gate — carrying the step-7a decode backend's codec capability (`analysis_capability_from_decoder`, exhaustive over `VideoCodec`), so a camera whose stream codec the backend cannot decode **fails open and records continuously** instead of starving Idle ([stream/recording](../stream/recording.md) D11) — and registers it in the `MotionGateDirectory` (the `DecodedKeyframeSink` the scheduler feeds); `PayloadDeltaGate` is a dev/test stand-in no TOML value reaches; `cameras.*.zones` are resolved by `resolve_motion_zones` (a zone without `sensitivity` inherits `motion_sensitivity`) and rasterized to masks at gate construction — runtime `addCamera` cameras carry no zones ([stream/recording](../stream/recording.md) "Per-camera polygon zones") |
| Decode backend | `decode.backend` = `auto` \| `nvdec` \| `cpu` | `NvdecDecoder` when NVDEC probes successfully | `OpenH264Decoder` (CPU) — under `auto`, selected after a failed probe with a loud startup `WARN`; under `nvdec`, a failed probe **aborts startup** rather than silently costing throughput; under `cpu`, no probe runs | as designed: `select_decode_backend` (falcon-cv `decoder/backend.rs`) resolved once in step 7a, WARN + `cv:decode` degrade on fallback, abort on explicit-`nvdec` failure — with the caveat that the probe's session stage cannot yet succeed pending the nvcuvid engine ([cv/pipeline](../cv/pipeline.md) V4/D8), so NVDEC is not selectable on any host today |
| Audio classifier | `audio.enabled` **and** `ModelStore::ensure(audio.model_path, audio.model_sha256)` succeeds ([cv/models](../cv/models.md)) | `OrtYamnetClassifier` | `StubAudioClassifier` + startup `WARN` naming the missing model; **`audio.enabled = false` (the default) skips selection entirely and the audio task is never spawned** | as designed: `build_audio_rig` returns `None` with audio off (no classifier, no frame channel, no ingest audio, no tee, no task); enabled, `select_audio_classifier` runs `ModelStore::ensure` — present ⇒ `OrtYamnetClassifier` (threshold from `audio.confidence_threshold`), `ModelNotFound` ⇒ stub + loud `warn!`, `IntegrityFailed` ⇒ startup aborts. The rig's channel feeds one supervised `audio-analyzer` task fed by every chain's `tee_audio`; `audio.trigger_recording` wires the analyzer's `RecordingTrigger` to the `MotionGateDirectory`'s `force_open` ([stream/recording](../stream/recording.md) "Audio-triggered force-open") |
| Keyframe decoder | always | whatever the **Decode backend** row selected — one decoder handle shared by the CV scheduler and the motion gate | — | as designed: the step-7a selection's decoder (wrapped in `TimedDecoder` for `falcon_cv_decode_seconds`) is the handle the scheduler consumes, and the motion gates ride the scheduler's pre-throttle decode through `with_motion_sink(MotionGateDirectory)` — one decode per keyframe, two consumers |
| Object detector | `detection.enabled` **and** `ModelStore::ensure(detection.model_path, detection.model_sha256)` succeeds ([cv/models](../cv/models.md)) | `OrtYoloDetector` | `StubObjectDetector` + startup `WARN` naming the missing model | as designed: `select_object_detector` runs `ModelStore::ensure` — file present ⇒ `OrtYoloDetector`, `ModelNotFound` ⇒ stub + loud `warn!`, `IntegrityFailed` ⇒ startup aborts; `detection.enabled = false` skips detector selection (the scheduler still spawns if `face.enabled`); a camera is teed to the CV broadcaster when `(detection.enabled && cameras.*.detection_enabled) || (face.enabled && cameras.*.face_enabled)` |
| Face detector | `face.enabled` + model via `ModelStore` (sha-verified) | `OrtRetinaFaceDetector` | `StubFaceDetector` + `WARN` | as designed: `select_face_detector` runs `ModelStore::ensure(face.detector_model_path, face.detector_model_sha256)` — file present ⇒ `OrtRetinaFaceDetector` (score threshold from `face.detector_confidence`), `ModelNotFound` ⇒ `StubFaceDetector` + loud `warn!`, `IntegrityFailed` ⇒ startup aborts; skipped entirely when `face.enabled = false` |
| Face embedder | `face.enabled` + model via `ModelStore` (sha-verified) | `OrtArcFaceEmbedder` | `StubFaceEmbedder` + `WARN` | as designed: `select_face_embedder` runs `ModelStore::ensure(face.embedder_model_path, face.embedder_model_sha256)` — file present ⇒ `OrtArcFaceEmbedder` (512-d, `[-1, 1]` inputs), `ModelNotFound` ⇒ `StubFaceEmbedder::zeros(512)` + `warn!`, `IntegrityFailed` ⇒ aborts |
| Face matcher | `face.enabled` | `CosineFaceMatcher` + periodic and mutation-triggered index refresh | — | as designed: matcher built unconditionally and carried in `GraphQLContext`; refreshed at startup, every 60s by a supervised task, and after each `enrollFace`/`deleteFaceIdentity` mutation (`wiring.rs`) |
| Retention | per camera | one supervised sweeper iterating cameras, each honoring its own `retention_days` (0 = keep forever) | — | as designed (`wiring.rs`; [stream/retention](../stream/retention.md)) |
| Token verifier | `auth.enabled` | `OidcVerifier` | `NoAuthVerifier` | as designed (`wiring.rs:236-244`) |
| HTTP middleware | `server.cors_allow_origins`, `server.allowed_hosts` | `CorsLayer` and the `refuse_foreign_requests` Host/Origin checks (policy in [api/http](../api/http.md)) + `TraceLayer` | — | as designed: `cors_layer(&server.cors_allow_origins)`, then `refuse_foreign_requests` outside it, then `track_http_metrics` outside both, + `TraceLayer::new_for_http()` layered on the merged router |
| `public_origin` | `server.public_origin` | use it verbatim | **required**: startup error when unset and `server.bind` is a wildcard address (`0.0.0.0`/`[::]`) — the fallback `http://{bind}` would be unusable | as designed: `resolve_public_origin` errors on wildcard binds, falls back to `http://{bind}` only for concrete loopback/routable binds |

### Pinned constants set here

| Constant | Value | Where |
|---|---|---|
| Event bus capacity | 2 048 | `wiring.rs` |
| Keyframe broadcaster capacity | 128 | `KEYFRAME_RING_CAPACITY`, `camera_registry.rs` |
| CV keyframe channel capacity | 16 | `CV_KEYFRAME_QUEUE_CAPACITY`, `wiring.rs` |
| Audio frame channel capacity | 256 | `AUDIO_FRAME_QUEUE_CAPACITY`, `wiring.rs` — the tees' shared hand-off to the `audio-analyzer`; `try_send`, drops shed analysis copies only ([cv/audio](../cv/audio.md) D3) |
| HLS window size | 12 segments | `HLS_WINDOW_SEGMENTS`, `camera_registry.rs` ([stream/hls](../stream/hls.md)) |
| HLS target duration | `ceil(cameras.*.segment_duration_seconds)` as u32 | `camera_registry.rs` |
| Runtime-camera defaults | segment 2 s, retention 0, gating off, CV opted in | `camera_config_from_row`, `camera_registry.rs` (D6) |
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
  matrix's stub fallbacks (detector/face) are the deliberate exceptions:
  a missing *model file* degrades to a stub with a WARN because video
  recording must not be hostage to CV assets.
- **D4 — Config-driven selection, not cargo features.** The matrix keys
  off runtime config (URL scheme, `enabled` flags, model presence), so
  one binary serves dev, test, and prod. The only cargo features are
  `dev-noauth` (safety gate) and `cuda` (GPU-support necessity — it
  carries the ort CUDA EP and forwards to falcon-cv's internal `nvdec`
  feature for the NVDEC probe/backend; both are runtime-dlopen, never
  link-time, [cv/pipeline](../cv/pipeline.md) D8)
  ([server/runtime](runtime.md)). Even under `cuda`, *which* backend runs
  is still the `decode.backend` config key: the feature only makes NVDEC
  available to probe.
- **D5 — Camera mutations reach the registry through a trait handle, not a
  command channel.** `GraphQLContext` carries `Arc<dyn CameraLifecycle>`
  (`falcon-api`), implemented by the server's `RegistryCameraLifecycle`
  over the `CameraRegistry`. A trait call gives the mutation a synchronous
  `Result` — "camera chain failed to start" surfaces as the mutation's own
  field error — which a fire-and-forget command channel cannot without
  reinventing request/response on top. Rejected: an mpsc command channel
  (loses the error path), and putting the registry type itself in the
  context (would drag `falcon-server` internals into `falcon-api`).
- **D6 — Runtime cameras run on pinned defaults.** `addCamera` carries
  only name/url/transport, so a DB-only camera runs with
  `camera_config_from_row`'s pinned values: segment duration 2 s,
  `retention_days = 0` (keep forever — an admin-created camera is never
  silently deleted), motion gating off (always record), detection and face
  opted in (still gated on the global `detection.enabled` /
  `face.enabled`). Declaring the camera in the config file overrides all
  of this at the next boot (config resolves conflicts, pinned above).
  Rejected: widening `AddCameraInput` to the full config shape now — the
  admin UI that would exercise it ships later
  (`SLICES.md` S73), and a guessed input shape would freeze into a public
  contract.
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
- **A2** — The scale target is **~50 cameras per node with NVDEC hardware
  decode, and low tens on CPU-only decode**. One supervisor chain, one HLS
  assembler, and one bus-listener task per camera remains acceptable at
  that count — the per-camera task overhead is negligible next to decode
  cost, which is what actually sets the ceiling and why the two figures
  differ by the decode backend (matrix row *Decode backend*,
  [cv/pipeline](../cv/pipeline.md)). CPU, RAM, GPU, disk-throughput, and
  network sizing for a given camera count is
  [host setup](../operations/host-setup.md).
- **A3** — The process environment supplies secrets (S3 keys, master key)
  via env vars readable at wiring time (`wiring.rs:289`).

## Current deviations

None.

- *(V14 was discharged by S70: camera CRUD mutations act live through the
  `CameraRegistry` — `addCamera` starts the supervised chain, `updateCamera`
  rebuilds it, `removeCamera` tears it down and clears its retained MQTT
  discovery — and runtime-created cameras are restored from their DB rows
  at boot ([server/mqtt](mqtt.md), [api/graphql](../api/graphql.md)).
  Number retired, never reused.)*
- *(V15 was discharged by S64: `select_motion_gate` selects `LumaDeltaGate`
  from the camera's `motion_*` thresholds, registers it in the
  `MotionGateDirectory` the scheduler feeds pre-throttle, and
  `PayloadDeltaGate` is unreachable from configuration
  ([stream/recording](../stream/recording.md)). Zone configuration landed
  with S65 ([stream/recording](../stream/recording.md) "Per-camera polygon
  zones"). Number retired, never reused.)*
- *(V16 was discharged by S62: step 7a resolves `decode.backend` through
  `select_decode_backend` with the staged NVDEC probe on `spawn_blocking`,
  the `auto` fallback WARNs and degrades `cv:decode`, and explicit `nvdec`
  aborts startup on a failed probe. The remaining nvcuvid-session gap is
  registered at [cv/pipeline](../cv/pipeline.md) V4, not here. Number
  retired, never reused.)*
- *(V17 was discharged by S68: `build_audio_rig` gates the whole subsystem
  on `audio.enabled` — off means no classifier, no channel, no ingest
  audio, no tee, and no task at all; on, `select_audio_classifier` runs the
  present-or-stub-with-warn `ModelStore` selection and one supervised
  `audio-analyzer` task consumes the per-camera audio tees
  ([cv/audio](../cv/audio.md)). Number retired, never reused.)*
