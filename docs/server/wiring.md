# Server wiring

**Owns:** `falcon-server/src/wiring.rs`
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
8. CV implementation selection per the matrix (`wiring.rs:65-84`) and the
   shared `WallClock` (`wiring.rs:85`).
9. Per configured camera: **database
   reconciliation first** — the camera's row is created (state
   `connecting`) or, if present, its name/url/transport refreshed from
   config, *before* anything else runs, because `recordings`/`segments`
   rows FK-reference `cameras` and the supervisor's `set_state` must have
   a row to hit (config is the identity source of truth; runtime state
   columns are untouched on update). Then: HLS assembler (bootstrap +
   register), a `SegmentWritten` bus-listener task feeding it, ingest +
   muxer + motion gate + `Recorder`, all owned by a `CameraSupervisor`
   spawned on a child token. A teed camera gets **its own**
   `KeyframeBroadcaster::for_camera(id, KEYFRAME_RING_CAPACITY = 128)`
   carrying a `cv:keyframes:{id}` `HealthSignal`, handed to the supervisor
   via `with_keyframe_broadcaster` — which installs `tee_keyframes` inside
   the supervised chain ([stream/keyframes](../stream/keyframes.md)) —
   **when `(detection.enabled && cameras.*.detection_enabled) ||
   (face.enabled && cameras.*.face_enabled)`**; a camera opted out of both
   object detection and face recognition records normally but is never teed
   to the CV pipeline.
10. Retention sweeper, hourly interval (`wiring.rs:169-186`).
11. `DetectionScheduler` consuming the `select_all` merge of every teed
    camera's keyframe subscription, kept alive by a chained `pending()`
    stream so the supervised task never exits early when no camera is teed
    (`max_faces_per_frame: 8`) — spawned **when `detection.enabled ||
    face.enabled`**; only with both off is the scheduler never started and no
    camera teed. When detection is off but faces are on, the scheduler's object
    detector is an inert `StubObjectDetector` so the same scheduler still drives
    the face stack over teed keyframes. The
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
`spawn_supervised_unit` (the signal handler, each camera supervisor, each
HLS bus-listener, the retention sweeper, the CV scheduler, the
face-matcher refresh task, the `db-pool-metrics` sampler, the
`health-recorder`, and — when
configured — the ops listener, the disk monitor, the `orphan-sweeper`
([stream/retention](../stream/retention.md)), and the MQTT publisher
([server/mqtt](mqtt.md))) so any task exit trips process-wide shutdown
([architecture](../architecture.md) D5,
[core/shutdown](../core/shutdown.md)).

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
| Keyframe tee | always | `tee_keyframes` wrapping each camera's frame stream, feeding that camera's `KeyframeBroadcaster` | — | as designed: each teed camera's own broadcaster (`for_camera` + `cv:keyframes:{id}` health, `wiring.rs`) is handed to its `CameraSupervisor` via `with_keyframe_broadcaster`; the CV scheduler consumes a `select_all` merge of all teed subscriptions |
| Motion gate | `cameras.*.motion_gating` | `PayloadDeltaGate` when `true` | `AlwaysRecord` when `false` | as designed: `select_motion_gate(cam_cfg.motion_gating)` |
| Keyframe decoder | always | `OpenH264Decoder` | — | as designed: `OpenH264Decoder` (`wiring.rs:329`) |
| Object detector | `detection.enabled` **and** `ModelStore::ensure(detection.model_path, detection.model_sha256)` succeeds ([cv/models](../cv/models.md)) | `OrtYoloDetector` | `StubObjectDetector` + startup `WARN` naming the missing model | as designed: `select_object_detector` runs `ModelStore::ensure` — file present ⇒ `OrtYoloDetector`, `ModelNotFound` ⇒ stub + loud `warn!`, `IntegrityFailed` ⇒ startup aborts; `detection.enabled = false` skips detector selection (the scheduler still spawns if `face.enabled`); a camera is teed to the CV broadcaster when `(detection.enabled && cameras.*.detection_enabled) || (face.enabled && cameras.*.face_enabled)` |
| Face detector | `face.enabled` + model via `ModelStore` (sha-verified) | `OrtRetinaFaceDetector` | `StubFaceDetector` + `WARN` | as designed: `select_face_detector` runs `ModelStore::ensure(face.detector_model_path, face.detector_model_sha256)` — file present ⇒ `OrtRetinaFaceDetector` (score threshold from `face.detector_confidence`), `ModelNotFound` ⇒ `StubFaceDetector` + loud `warn!`, `IntegrityFailed` ⇒ startup aborts; skipped entirely when `face.enabled = false` |
| Face embedder | `face.enabled` + model via `ModelStore` (sha-verified) | `OrtArcFaceEmbedder` | `StubFaceEmbedder` + `WARN` | as designed: `select_face_embedder` runs `ModelStore::ensure(face.embedder_model_path, face.embedder_model_sha256)` — file present ⇒ `OrtArcFaceEmbedder` (512-d, `[-1, 1]` inputs), `ModelNotFound` ⇒ `StubFaceEmbedder::zeros(512)` + `warn!`, `IntegrityFailed` ⇒ aborts |
| Face matcher | `face.enabled` | `CosineFaceMatcher` + periodic and mutation-triggered index refresh | — | as designed: matcher built unconditionally and carried in `GraphQLContext`; refreshed at startup, every 60s by a supervised task, and after each `enrollFace`/`deleteFaceIdentity` mutation (`wiring.rs`) |
| Retention | per camera | one supervised sweeper iterating cameras, each honoring its own `retention_days` (0 = keep forever) | — | as designed (`wiring.rs`; [stream/retention](../stream/retention.md)) |
| Token verifier | `auth.enabled` | `OidcVerifier` | `NoAuthVerifier` | as designed (`wiring.rs:236-244`) |
| HTTP middleware | `server.cors_allow_origins` | `CorsLayer` (policy in [api/http](../api/http.md)) + `TraceLayer` | — | as designed: `cors_layer(&server.cors_allow_origins)` + `TraceLayer::new_for_http()` layered on the merged router |
| `public_origin` | `server.public_origin` | use it verbatim | **required**: startup error when unset and `server.bind` is a wildcard address (`0.0.0.0`/`[::]`) — the fallback `http://{bind}` would be unusable | as designed: `resolve_public_origin` errors on wildcard binds, falls back to `http://{bind}` only for concrete loopback/routable binds |

### Pinned constants set here

| Constant | Value | Where |
|---|---|---|
| Event bus capacity | 2 048 | `wiring.rs:56` |
| Keyframe broadcaster capacity | 128 | `wiring.rs:88` |
| HLS window size | 12 segments | `wiring.rs:96` ([stream/hls](../stream/hls.md)) |
| HLS target duration | `ceil(cameras.*.segment_duration_seconds)` as u32 | `wiring.rs:95` |
| Synthetic ingest cadence | default: keyframe every 30 frames, frame interval `segment_duration/30` (one keyframe per segment); overridden by `synthetic://…?fps=` (frame interval `1/fps`) and `?keyframe_every=` (`synthetic_cadence`) | `wiring.rs` |
| Retention sweep interval | 3 600 s | `wiring.rs` |
| Retention per-sweep cap | 200 segments (shared across cameras) | `RetentionConfig::new` |
| Scheduler `max_faces_per_frame` | 8 | `wiring.rs:194` |
| Face-matcher refresh interval | 60 s | `FACE_MATCHER_REFRESH_INTERVAL`, `wiring.rs` |
| Disk sample interval | 60 s | `DISK_SAMPLE_INTERVAL`, `wiring.rs` |

The recorder's `target_segment_duration` comes from
`cameras.*.segment_duration_seconds`; everything else uses
`RecorderConfig::defaults_for_camera` (`wiring.rs:127-133`).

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
  `dev-noauth` (safety gate) and `cuda` (link-time necessity)
  ([server/runtime](runtime.md)).

## Assumptions

- **A1** — `FalconConfig` was loaded and validated before `run_server` is
  called ([server/runtime](runtime.md)); wiring re-validates nothing.
- **A2** — Camera count is small (units to low tens): one supervisor
  chain, one HLS assembler, and one bus-listener task per camera is
  acceptable ([architecture](../architecture.md) A1).
- **A3** — The process environment supplies secrets (S3 keys, master key)
  via env vars readable at wiring time (`wiring.rs:289`).

## Current deviations

None.
