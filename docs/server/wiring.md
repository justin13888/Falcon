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
6. Event bus: `BroadcastEventBus::new(2_048)` (`wiring.rs:56`).
7. HLS registry (`wiring.rs:59`).
8. CV implementation selection per the matrix (`wiring.rs:65-84`) and the
   shared `WallClock` (`wiring.rs:85`).
9. `KeyframeBroadcaster::new(128)` (`wiring.rs:88`), then per configured
   camera (`wiring.rs:90-166`): HLS assembler (bootstrap + register), a
   `SegmentWritten` bus-listener task feeding it (`wiring.rs:104-113`),
   ingest + muxer + motion gate + `Recorder`, all owned by a
   `CameraSupervisor` spawned on a child token (`wiring.rs:146-165`).
10. Retention sweeper, hourly interval (`wiring.rs:169-186`).
11. `DetectionScheduler` consuming the keyframe bus (`wiring.rs:189-219`;
    `max_faces_per_frame: 8`, `wiring.rs:194`).
12. GraphQL context/schema, token verifier, release-safety guard,
    `ApiState`, router = API merged with the HLS router
    (`wiring.rs:222-260`).
13. Bind `server.bind` and serve with graceful shutdown on the root token
    (`wiring.rs:262-270`).
14. Drain: join supervised tasks with a bounded timeout
    (`await_with_timeout`, [core/shutdown](../core/shutdown.md)), then
    drop the observability guard (target; see V11 for today's untimed
    drain, `wiring.rs:272-282`).

Long-running tasks are started with `spawn_supervised` /
`spawn_supervised_unit` so any task exit trips process-wide shutdown
([architecture](../architecture.md) D5,
[core/shutdown](../core/shutdown.md)) — target; today they are bare
`tokio::spawn` (V11).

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
| Camera ingest | `cameras.*.url` scheme `rtsp` | `RetinaCameraIngest` | `SyntheticCameraIngest` (non-rtsp/test configs) | synthetic unconditional (`wiring.rs:117-123`) — V2 |
| Segment muxer | always | `Mp4SegmentMuxer` (fMP4) | — | `ConcatSegmentMuxer` (`wiring.rs:125`) — V3 |
| Keyframe tee | always | `tee_keyframes` wrapping each camera's frame stream, feeding the `KeyframeBroadcaster` | — | broadcaster created but never fed (`wiring.rs:88`, `wiring.rs:278-281`) — V1 |
| Motion gate | `cameras.*.motion_gating` | `PayloadDeltaGate` when `true` | `AlwaysRecord` when `false` | `AlwaysRecord` unconditional (`wiring.rs:126`) — V4 |
| Keyframe decoder | always | `OpenH264Decoder` | — | `ConstantDecoder` (`wiring.rs:196`) — V5 |
| Object detector | `detection.enabled` **and** `ModelStore::load(detection.model_path, detection.model_sha256)` succeeds ([cv/models](../cv/models.md)) | `OrtYoloDetector` | `StubObjectDetector` + startup `WARN` naming the missing model | stub unconditional (`wiring.rs:65`) — V6 |
| Face detector | `face.enabled` + model via `ModelStore` (sha-verified) | `OrtRetinaFaceDetector` | `StubFaceDetector` + `WARN` | stub (`wiring.rs:66-70`); no RetinaFace impl exists in `falcon-cv` — V7 |
| Face embedder | `face.enabled` + model via `ModelStore` (sha-verified) | `OrtArcFaceEmbedder` | `StubFaceEmbedder` + `WARN` | `StubFaceEmbedder::zeros(512)` (`wiring.rs:71-75`) — V7 |
| Face matcher | `face.enabled` | `CosineFaceMatcher` + periodic and mutation-triggered index refresh | — | real matcher, startup-only refresh (`wiring.rs:76-84`) — V8 |
| Retention | per camera | one sweeper per camera using its own `retention_days` | — | single global sweeper on the **first** camera's setting (`wiring.rs:169-177`) — V9 |
| Token verifier | `auth.enabled` | `OidcVerifier` | `NoAuthVerifier` | as designed (`wiring.rs:236-244`) |
| HTTP middleware | `server.cors_allow_origins` | `CorsLayer` (policy in [api/http](../api/http.md)) + `TraceLayer` | — | none (`wiring.rs:260`) — V10 |
| `public_origin` | `server.public_origin` | use it verbatim | **required**: startup error when unset and `server.bind` is a wildcard address (`0.0.0.0`/`[::]`) — the fallback `http://{bind}` would be unusable | silent fallback to `http://{bind}` (`wiring.rs:222-228`) — V12 |

### Pinned constants set here

| Constant | Value | Where |
|---|---|---|
| Event bus capacity | 2 048 | `wiring.rs:56` |
| Keyframe broadcaster capacity | 128 | `wiring.rs:88` |
| HLS window size | 12 segments | `wiring.rs:96` ([stream/hls](../stream/hls.md)) |
| HLS target duration | `ceil(cameras.*.segment_duration_seconds)` as u32 | `wiring.rs:95` |
| Synthetic ingest cadence | keyframe every 30 frames, frame interval `segment_duration/30` | `wiring.rs:120-122` |
| Retention sweep interval | 3 600 s | `wiring.rs:177` |
| Retention default (no cameras) | 30 days | `wiring.rs:175` |
| Scheduler `max_faces_per_frame` | 8 | `wiring.rs:194` |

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

- **V1** — The keyframe tee is never installed: `tee_keyframes` is
  unused, the broadcaster is created and dropped unfed
  (`falcon-server/src/wiring.rs:88`, `wiring.rs:278-281`), so the
  `DetectionScheduler` receives zero keyframes and the entire analysis
  path is dead end-to-end ([architecture](../architecture.md) V1).
- **V2** — Ingest is `SyntheticCameraIngest` unconditionally
  (`wiring.rs:117-123`); no `RetinaCameraIngest` exists yet (the `retina`
  dependency is declared, `falcon-stream/Cargo.toml:35`).
- **V3** — Muxer is the byte-concatenation placeholder
  `ConcatSegmentMuxer` (`wiring.rs:125`); no `Mp4SegmentMuxer` exists
  ([stream/recording](../stream/recording.md)).
- **V4** — Motion gate is `AlwaysRecord` unconditionally
  (`wiring.rs:126`); `cameras.*.motion_gating` is unread
  ([configuration](../configuration.md) V1).
- **V5** — Decoder is `ConstantDecoder` (`wiring.rs:196`); no
  `OpenH264Decoder` exists ([cv/pipeline](../cv/pipeline.md)).
- **V6** — Object detector is `StubObjectDetector::new(vec![])`
  unconditionally (`wiring.rs:65`); `detection.enabled`, `model_path`,
  `model_sha256` are never read and `ModelStore` is never invoked.
- **V7** — Face detector/embedder are stubs (`wiring.rs:66-75`); no
  RetinaFace ORT impl exists in `falcon-cv`, and the existing
  `OrtArcFaceEmbedder` is not wired.
- **V8** — `CosineFaceMatcher` refreshes only once at startup, warn-on-
  failure (`wiring.rs:78-80`); enrollments added later via GraphQL are
  invisible to matching until restart.
- **V9** — Retention uses the first camera's `retention_days` for all
  cameras, default 30 with none configured (`wiring.rs:169-177`).
- **V10** — No middleware: neither `CorsLayer` nor `TraceLayer` is
  applied to the router (`wiring.rs:260`).
- **V11** — Tasks are spawned with bare `tokio::spawn` (`wiring.rs:41-44`,
  `:106`, `:160`, `:182`, `:209`) instead of `spawn_supervised`, so a
  crashed supervisor/sweeper/scheduler does **not** trip process shutdown
  — contradicting [architecture](../architecture.md) D5 — and the
  post-serve drain awaits handles without any timeout
  (`wiring.rs:272-277`).
- **V12** — `public_origin` silently falls back to `http://{bind}`
  (`wiring.rs:222-228`); with the default `0.0.0.0:3000` bind this
  materializes client-facing URLs like `http://0.0.0.0:3000/streams/…`
  that no client can use. Target: startup error demanding
  `server.public_origin` when the bind is a wildcard address.
- **V13** — Dead code: `_ensure_storage_backend_kind_compiles`
  (`wiring.rs:336-339`) exists only to satisfy an import lint and should
  be deleted with the import it props up.
