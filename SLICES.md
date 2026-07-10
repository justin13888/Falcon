# SLICES.md — code changes required to conform to `docs/`

The documents under [`docs/`](docs/README.md) are the single source of truth
for Falcon's design. Their **Design** sections describe the target system;
their **Current deviations** sections (`V<n>` entries) record every place
today's code differs. This file maps all of those deviations onto concrete,
ordered work slices.

Conventions:

- Deviations are referenced as `<doc> V<n>`, e.g. `stream/hls.md V1`.
- Each slice lists: **Docs** (deviations it discharges), **Files**,
  **Change**, **Depends on**, **Verify**.
- A slice is done when its code lands, its `V` entries are deleted from the
  owning docs, and its checkbox here is ticked.
- The [coverage table](#coverage-table) at the bottom proves every deviation
  in every doc is mapped to exactly one slice.

Phases are ordered by risk and dependency: Phase 1 is mechanical cleanup,
Phase 2 fixes observable behavior, Phase 3 builds the missing production
capabilities, Phase 4 is ops/testing/doc debt. Within a phase, slices are
independent unless *Depends on* says otherwise.

---

## Phase 1 — Consistency and dead code

### S1: Remove dead error types; give wiring a real error
- [x] **Docs:** core/errors.md V1, V2; core/event-bus.md V2
- **Files:** `falcon-core/src/error.rs`, `falcon-core/src/event_bus.rs`, `falcon-core/src/lib.rs`, `falcon-server/src/wiring.rs`
- **Change:** Delete `ShutdownError` (never constructed) and its re-export. Delete `ConfigError::InvalidUrl` (never constructed). Delete `EventBusError` entirely — `publish` is fire-and-forget by design (core/event-bus.md D2). While here, stop `wiring.rs` fabricating `ConfigError::Read` with fake paths for storage-build failures (core/errors.md V3 — discharged in S9's error type if preferred; see note there): introduce a `WiringError` (thiserror) in falcon-server and map storage/db build failures into it honestly.
- **Depends on:** —
- **Verify:** `cargo build --workspace` + `cargo test --workspace`; `grep -r "ShutdownError\|EventBusError\|InvalidUrl"` returns nothing outside docs.

### S2: One canonical `CameraState`
- [x] **Docs:** core/event-bus.md V1; db/schema.md V2
- **Files:** `falcon-core/src/event_bus.rs`, `falcon-db/src/types.rs`, `falcon-db/src/repositories/camera.rs`, `falcon-stream/src/supervisor.rs`
- **Change:** Keep `falcon_core::CameraState` as the single enum. Delete `CameraDbState`; `falcon-db` gains `as_db_str()/parse_db_str()` (or a private mapping) for the pinned strings `disabled|connecting|healthy|degraded|unhealthy` (core/event-bus.md Design). `CameraRepo::set_state` and `Camera.state` use the core enum. Delete the hand mapping in `supervisor.rs`.
- **Depends on:** —
- **Verify:** `cargo test -p falcon-db -p falcon-stream`; round-trip test for all five variants.

### S3: Storage backend `list` ordering + dead branch
- [x] **Docs:** storage/backends.md V1, V2; storage/interface.md V1
- **Files:** `falcon-storage/src/backend.rs`, `falcon-storage/src/storage.rs`
- **Change:** `OpendalStorage::list` collects all matching entries, sorts by key, **then** truncates to `limit` (drain-then-sort-then-truncate, storage/backends.md Design) so `after`-pagination is globally consistent. Collapse the identical-arms `NotFound` branch in `map_err`. Add the ascending-order guarantee to the `Storage::list` doc comment so trait doc matches the contract in storage/interface.md.
- **Depends on:** —
- **Verify:** New unit test: 3 pages over ≥7 keys inserted in non-lexicographic order yield a globally sorted, gap-free walk on both fs and memory backends.

### S4: Redundant storage — concurrent replicas, honest fallback latency
- [x] **Docs:** storage/redundancy.md V1, V2
- **Files:** `falcon-storage/src/redundant.rs`
- **Change:** Replica fan-out runs one task per replica (`JoinSet` or `futures::join_all` inside the spawned task) instead of sequentially. The `falcon_storage_put_seconds` sample for `fallback_ok` measures only that backend's attempt (fresh `Instant` per attempt), not elapsed-since-put-start; replicas already measure per-backend.
- **Depends on:** —
- **Verify:** Existing redundancy tests pass; new test with two slow replicas proves wall-clock ≈ max not sum.

### S5: Shutdown helper fixes
- [x] **Docs:** core/shutdown.md V1, V2
- **Files:** `falcon-core/src/shutdown.rs`
- **Change:** Unify span parenting: both `spawn_supervised` and `spawn_supervised_unit` use `info_span!(parent: Span::current(), "supervised", task = name)`. Fix `await_with_timeout` to return the actual count of unfinished tasks on timeout (track completions; on timeout return `total - completed`), matching its doc comment.
- **Depends on:** —
- **Verify:** Unit test: 3 handles, 1 hangs past timeout → returns 1.

### S6: Comment, naming, and dead-dependency hygiene
- [ ] **Docs:** core/observability.md V1; stream/ingest.md V3; stream/recording.md V3; stream/keyframes.md V2; stream/supervision.md V1; api/auth.md V2; server/wiring.md V13; server/runtime.md V1
- **Files:** `falcon-stream/src/recorder.rs`, `ingest.rs`, `pipeline.rs`, `supervisor.rs`, `muxer.rs` (comment), `lib.rs` (comment), `falcon-api/src/auth.rs`, `falcon-server/src/wiring.rs`, `falcon-server/Cargo.toml`
- **Change:** Rename frame counters to `falcon_recorder_frames_recorded_total` / `..._skipped_total` (Prometheus `_total` convention; update docs/core/observability.md catalog in same PR). Fix stale/false doc comments: synthetic payload byte layout (`ingest.rs`), wall-clock vs PTS cut policy (`recorder.rs:30-32`), stale storage-key form (`recorder.rs:36`), `auth.rs` module doc mis-stating dev-noauth as `--release`-specific, `falcon-stream/src/lib.rs` "(Phase 5) LL-HLS" claim (LL-HLS is a non-goal, stream/hls.md D1), `muxer.rs` "ffmpeg Phase 9" promise (superseded by stream/recording.md D-muxer). Remove the `let _ = Utc::now()`-style lint hacks in `pipeline.rs`/`supervisor.rs` (drop the unused imports instead). Delete `_ensure_storage_backend_kind_compiles`. Drop the unused `listenfd` dependency.
- **Depends on:** —
- **Verify:** `cargo build --workspace`; `/metrics` shows renamed counters; `cargo machete` (or `cargo udeps`) no longer flags `listenfd`.

### S7: `CameraRepo::set_state` returns NotFound
- [x] **Docs:** db/repositories.md V1
- **Files:** `falcon-db/src/repositories/camera.rs`
- **Change:** `set_state` checks `rows_affected() == 0` → `DbError::NotFound`, matching every other must-hit mutation (db/repositories.md Design contract table).
- **Depends on:** —
- **Verify:** Unit test: `set_state` on a random `CameraId` returns `NotFound`.

### S8: Config load hardening
- [x] **Docs:** configuration.md V2, V3, V4
- **Files:** `falcon-core/src/config.rs`
- **Change:** `FalconConfig::load` invokes `EncryptionConfig::check()` (and extend it to verify the env var / file is non-empty when `enabled`). Replace the `Box::leak` in per-camera validation with an owned-string error path. Add a load-time rule: `auth.enabled = true` requires `issuer` and `audience`, failing with an actionable message naming the exact keys (configuration.md Design).
- **Depends on:** —
- **Verify:** Unit tests: encryption enabled + missing key errors at load; auth enabled + no issuer errors at load with the pinned message; no leaks on repeated invalid loads (drop the leak-dependent test if any).

---

## Phase 2 — Correctness and API contract

### S9: Actually supervise the composition root
- [ ] **Docs:** core/shutdown.md V3; server/wiring.md V11; core/errors.md V3; architecture.md V4
- **Files:** `falcon-server/src/wiring.rs`
- **Change:** Replace the five bare `tokio::spawn`s (signal, per-camera supervisors, sweeper, CV scheduler) with `spawn_supervised`/`spawn_supervised_unit` so any task exit trips the root token (architecture.md D5). Post-serve drain becomes `await_with_timeout(handles, 30s)` instead of untimed awaits. Storage/db build failures return the honest `WiringError` from S1 instead of fabricated `ConfigError::Read`.
- **Depends on:** S1, S5
- **Verify:** Integration test (or manual): kill the sweeper task → process exits cleanly; SIGTERM under load exits within the drain timeout.

### S10: Persisted event identity end-to-end
- [ ] **Docs:** api/graphql.md V1, V2
- **Files:** `falcon-cv/src/scheduler.rs`, `falcon-stream/src/recorder.rs`, `falcon-stream/src/supervisor.rs`, `falcon-core/src/event_bus.rs`, `falcon-api/src/types.rs`, `falcon-api/src/schema.rs`
- **Change:** Producer contract (api/graphql.md Design): the bus `Event` envelope carries the persisted row's identity — producers construct `Event { id: row_id, at: occurred_at, payload }` (add an `Event::with_identity` constructor) instead of `Event::new` minting fresh values. GraphQL subscription resolvers map from the full envelope (id, at) + payload; delete the `EventId::new()` / `Utc::now()` fabrication in `DetectionEventOut::from`, `FaceMatch::from`, `CameraStateChange`, `SystemHealth::from_event`.
- **Depends on:** —
- **Verify:** End-to-end test: subscribe to `detectionEvents`, insert via scheduler, assert the subscription event's `id` equals the DB row id and `acknowledgeDetection(eventId)` succeeds with it.

### S11: Pagination policy everywhere
- [ ] **Docs:** api/graphql.md V3, V4, V5
- **Files:** `falcon-api/src/schema.rs`, `falcon-db/src/repositories/{segment,camera,face,system_event,audit}.rs` (add limit/offset params where missing)
- **Change:** Apply the pinned policy (api/graphql.md Design): every list field takes `limit` (default 50, clamp to hard cap 500) + `offset`. Add args to `segments`, `cameras`, `faceIdentities`; convert `systemHealth` (was fixed 32) and `auditLog` (was fixed 50) to paginated; clamp `recordings`/`detectionEvents`.
- **Depends on:** —
- **Verify:** Schema-level tests: limit=9999 clamps to 500; defaults are 50; `segments(recordingId, limit, offset)` pages correctly.

### S12: Real readiness, CORS, and request tracing
- [ ] **Docs:** api/http.md V1, V2; server/wiring.md V10
- **Files:** `falcon-api/src/routes.rs`, `falcon-server/src/wiring.rs`
- **Change:** `/health/ready` executes `SELECT 1` on the pool and a storage `head` probe on a sentinel key; any failure → `503` with JSON detail (api/http.md Design). `ApiState` gains the needed handles (pool + storage) or a `ReadinessProbe` closure. Wiring installs `CorsLayer` built from `server.cors_allow_origins` (exact-origin allowlist; empty = no CORS headers) and `TraceLayer` on the router.
- **Depends on:** —
- **Verify:** Integration test: ready = 200 with live deps; stop DB (in-memory: drop pool) → 503. CORS preflight from an allowed origin echoes it; disallowed origin gets no ACAO header.

### S13: `public_origin` startup validation
- [ ] **Docs:** server/wiring.md V12
- **Files:** `falcon-server/src/wiring.rs`
- **Change:** If `server.public_origin` is unset and the bind address is unroutable (`0.0.0.0` / `[::]`), startup fails with an actionable error naming the key; the `http://{bind}` fallback remains only for concrete loopback binds (server/wiring.md Design).
- **Depends on:** —
- **Verify:** `falcon config-validate` / `serve` with default bind and no public_origin errors; with `bind=127.0.0.1:3000` it starts.

### S14: Per-camera retention
- [ ] **Docs:** stream/retention.md V1; server/wiring.md V9
- **Files:** `falcon-stream/src/retention.rs`, `falcon-db/src/repositories/segment.rs`, `falcon-server/src/wiring.rs`
- **Change:** `SegmentRepo` gains `list_expired_for_camera(camera_id, cutoff, limit)`. The sweeper iterates the configured cameras each tick, computing a per-camera cutoff from that camera's `retention_days` (0 = keep forever). Wiring passes the full camera map, not the first entry's policy (stream/retention.md Design).
- **Depends on:** —
- **Verify:** Test with two cameras (1-day vs 30-day retention) and aged segments: only the 1-day camera's segments are deleted.

### S15: Migration 0004 — init segment key on the recording row
- [ ] **Docs:** db/schema.md V1; stream/hls.md V1
- **Files:** `falcon-db/migrations/0004_recording_init_key.sql` (new), `falcon-db/src/types.rs`, `falcon-db/src/repositories/recording.rs`, `falcon-stream/src/recorder.rs`, `falcon-stream/src/hls.rs`
- **Change:** `ALTER TABLE recordings ADD COLUMN init_storage_key TEXT` (nullable — pre-0004 rows lack it). Recorder stores the init key when it uploads the init segment. HLS resolves the init segment from the recording row; the `rsplit_once("/seg-")` derivation remains only as a fallback for legacy rows (or is dropped once data is migrated — doc pins the fallback window).
- **Depends on:** —
- **Verify:** Migration applies on an existing DB; end-to-end test asserts `/streams/{id}/init.m4s` serves bytes fetched via the recording row.

### S16: Face matcher freshness
- [ ] **Docs:** cv/face.md V3; server/wiring.md V8
- **Files:** `falcon-cv/src/matcher.rs`, `falcon-api/src/schema.rs`, `falcon-server/src/wiring.rs`
- **Change:** `enrollFace` / `deleteFaceIdentity` mutations trigger `FaceMatcher::refresh()` after commit (matcher handle enters `GraphQLContext`); wiring also spawns a periodic refresh (supervised, interval pinned in cv/face.md Design — 60s) as a safety net for out-of-band DB edits.
- **Depends on:** S9 (supervised spawn helper usage)
- **Verify:** Test: enroll via GraphQL, then `match_face` finds the new enrollment without restart.

### S17: Honor `cameras.*.motion_gating`
- [ ] **Docs:** stream/recording.md V2; server/wiring.md V4
- **Files:** `falcon-server/src/wiring.rs`
- **Change:** Per camera: `motion_gating = true` selects `PayloadDeltaGate`, `false` selects `AlwaysRecord` (stream/recording.md Design; the SSIM-grade gate remains future work behind the same trait).
- **Depends on:** —
- **Verify:** Unit test on the selection function; recorder metrics show skipped frames with the gate on and a static synthetic stream.

### S18: Detection sampling throttle (`detection.interval`)
- [ ] **Docs:** cv/pipeline.md V2
- **Files:** `falcon-cv/src/scheduler.rs`, `falcon-server/src/wiring.rs`
- **Change:** `SchedulerConfig` gains `sample_interval` wired from `detection.interval` (default 500ms). The scheduler drops keyframes arriving within `sample_interval` of the last **processed** keyframe per camera, *before* decode/inference (cv/pipeline.md Design); the existing debounce continues to gate event emission after inference. Also respect `detection.enabled` and per-camera `detection_enabled`/`face_enabled` flags here or in S23/S24 wiring (docs pin them as live keys).
- **Depends on:** —
- **Verify:** Unit test with `TestClock`/mock detector: 10 keyframes in 1s at 500ms interval → ≤3 inferences.

---

## Phase 3 — Production capability

### S19: RTSP ingest (`RetinaCameraIngest`)
- [ ] **Docs:** stream/ingest.md V1, V2; server/wiring.md V2
- **Files:** `falcon-stream/src/ingest.rs` (or new `ingest/retina.rs`), `falcon-server/src/wiring.rs`
- **Change:** Implement `RetinaCameraIngest` per stream/ingest.md Design: `retina` session with credentials from `username`/`password_env`, transport per `cameras.*.transport`, demux to Annex-B access units, `is_keyframe` from NAL type via `h264-reader`, parameter sets into `StreamParameters`. No internal reconnection (supervisor loops). Wiring dispatches on URL scheme: `rtsp://` → retina; the synthetic ingest remains selectable for dev/test configs (scheme or explicit flag per the doc).
- **Depends on:** —
- **Verify:** Against the compose `mediamtx` + an ffmpeg test pattern publisher: camera goes Healthy, segments accumulate, keyframes flagged; kill the stream → supervisor backoff/reconnect observed.

### S20: Real fMP4 muxer (`Mp4SegmentMuxer`)
- [ ] **Docs:** stream/recording.md V1; stream/hls.md V2, V3; architecture.md V2
- **Files:** `falcon-stream/src/muxer.rs` (or new `muxer/fmp4.rs`), `falcon-stream/src/hls.rs`, `falcon-server/src/wiring.rs`
- **Change:** Implement `Mp4SegmentMuxer` per stream/recording.md Design: init = `ftyp`+`moov` with `avcC` from SPS/PPS; media segments = `moof`+`mdat` with Annex-B→AVCC length-prefix repackaging, sequence number and `baseMediaDecodeTime` from segment sequence/PTS; no transcoding. Wire it as the production muxer; demote `ConcatSegmentMuxer` to a test fixture whose `content_type()` stops claiming `video/iso.segment`. HLS master playlist derives `CODECS` (and resolution-based `BANDWIDTH` estimate) from `StreamParameters`/SPS instead of hardcoding `avc1.42e01f`/2000000.
- **Depends on:** S19 (real SPS/PPS to mux; can be developed against captured fixtures first)
- **Verify:** `ffprobe` validates init+segment concatenation; hls.js (or `ffplay` on the playlist) plays the live stream; end-to-end test asserts `styp/moof/mdat` box structure.

### S21: Connect the keyframe tee
- [ ] **Docs:** stream/keyframes.md V1; stream/supervision.md V2; cv/pipeline.md V3; server/wiring.md V1; architecture.md V1
- **Files:** `falcon-server/src/wiring.rs`, `falcon-stream/src/supervisor.rs` (thread the tee into the recorder chain)
- **Change:** Every camera's frame stream is wrapped with `tee_keyframes(stream, broadcaster)` between ingest and recorder, so the keyframe bus feeds the `DetectionScheduler` (stream/keyframes.md Design). Delete the `let _ = keyframe_bus` escape hatch.
- **Depends on:** —
- **Verify:** End-to-end test: synthetic camera + mock decoder/detector → `falcon_cv_keyframes_processed_total` increments; detection rows appear.

### S22: Real keyframe decoder (`OpenH264Decoder`)
- [ ] **Docs:** cv/pipeline.md V1; server/wiring.md V5
- **Files:** `falcon-cv/src/decoder.rs` (or new `decoder/openh264.rs`), `falcon-cv/Cargo.toml`, `falcon-server/src/wiring.rs`
- **Change:** Implement `OpenH264Decoder` per cv/pipeline.md Design (in-process `openh264` crate, Annex-B keyframe → RGB `DynamicImage`; license note pinned in the doc). Wire as production decoder; `ConstantDecoder` demoted to tests.
- **Depends on:** S21 (useful only once keyframes flow); S19 for real streams
- **Verify:** Unit test decoding a checked-in H.264 IDR fixture to expected dimensions; e2e with RTSP camera yields non-blank frames (assert non-constant pixel variance).

### S23: Model-gated ORT object detection
- [ ] **Docs:** cv/detection.md V1, V2; cv/models.md V1; server/wiring.md V6
- **Files:** `falcon-server/src/wiring.rs`, `falcon-cv/src/model_store.rs` (as-is), `falcon-cv/tests/` (new, model-gated)
- **Change:** Wiring resolves `detection.model_path` through `ModelStore::ensure` (verifying `model_sha256` when set): file present → `OrtYoloDetector`; absent → stub + prominent startup `warn!` (server/wiring.md impl-selection matrix). `detection.enabled=false` skips the scheduler entirely. Add `#[ignore]`-by-default (env-gated) integration tests that run real YOLO inference when a model file is provided.
- **Depends on:** S21, S22 (for end-to-end value; wiring change itself independent)
- **Verify:** Startup log matrix: with/without model file selects the right impl; gated test passes with `FALCON_TEST_YOLO_MODEL=… cargo test -- --ignored`.

### S24: ORT face stack (RetinaFace + ArcFace)
- [ ] **Docs:** cv/face.md V1, V2; server/wiring.md V7
- **Files:** `falcon-cv/src/face.rs` (or new `ort_retinaface.rs`), `falcon-cv/src/ort_arcface.rs`, `falcon-cv/src/image_ops.rs`, `falcon-server/src/wiring.rs`
- **Change:** Implement `OrtRetinaFaceDetector` per cv/face.md Design (loads `face.detector_model_path`, score threshold `face.detector_confidence`, NMS, landmark output). Fix ArcFace input normalization to the pinned `[−1,1]` (`(x/255 − 0.5)/0.5`). Wire both through `ModelStore` with the same present-or-stub-with-warning rule as S23. Landmark-based alignment lands with the detector's landmarks (scoped in the doc as the follow-up decision if deferred).
- **Depends on:** S23 (shares the selection scaffolding)
- **Verify:** Model-gated test: known face image → detection + embedding; enrolled identity matches above threshold; normalization change validated against a reference embedding.

---

## Phase 4 — Operations, testing, documentation debt

### S25: Populate `testkit`
- [ ] **Docs:** operations/testing.md V1, V2; core/ids-and-time.md V1; architecture.md V3
- **Files:** `testkit/src/*.rs`, consumers' `Cargo.toml` dev-deps
- **Change:** Implement the fixture set pinned in operations/testing.md Design: `TestClock` (manual-advance `Clock` impl — `falcon-core/src/clock.rs` doc already references it), config builders, camera/Annex-B frame fixtures, in-memory `Repositories` + memory-`Storage` bundle helper, JWKS/JWT fixtures. Migrate at least the duplicated setup in `falcon-api/tests/*` onto it.
- **Depends on:** —
- **Verify:** `cargo test --workspace`; `testkit` has ≥1 consumer per fixture family.

### S26: Test debt — auth, server, dead dev-deps
- [ ] **Docs:** operations/testing.md V3, V4, V5
- **Files:** `falcon-api/tests/` (new `oidc.rs`), `falcon-server/tests/` (new smoke test), `falcon-storage/` (proptest or remove), crate `Cargo.toml`s
- **Change:** `OidcVerifier` gets wiremock-backed tests (discovery, JWKS rotation/TTL, RSA+EC keys, aud/iss/exp/skew failures) — the wiremock dev-dep is finally used. `falcon-server` gets a boot smoke test (in-memory config → serve → /health/live → shutdown) using its declared dev-deps. `proptest` in falcon-storage is either used (StorageKey validation properties) or removed.
- **Depends on:** S25
- **Verify:** `cargo test --workspace`; no unused dev-deps flagged.

### S27: Pin the toolchain to stable
- [ ] **Docs:** operations/deployment.md V1
- **Files:** `rust-toolchain.toml`
- **Change:** `channel = "1.85"` (stable, matching `rust-version` and the Dockerfile) instead of undated `nightly`.
- **Depends on:** — (run `cargo build --workspace` first to confirm nothing needs nightly)
- **Verify:** Clean `cargo build --workspace && cargo test --workspace` on stable 1.85; Docker image builds.

### S28: Deploy hygiene — dex, RUST_LOG, migrations COPY
- [ ] **Docs:** operations/deployment.md V2, V3, V4; core/observability.md V2
- **Files:** `deploy/dex.yaml`, `deploy/Dockerfile`, `deploy/compose.yaml`
- **Change:** dex example reconfigured per api/auth.md D1 (Falcon is a pure resource server): device-flow client or documented SPA redirect, with a comment stating tokens are obtained out-of-band — remove the nonexistent `/oidc/callback` redirect. Remove the dead `RUST_LOG` ENV from the image and compose (log filter comes from `observability.log_filter`; the doc pins this) — or, if env-based override is genuinely wanted, that is a config feature to propose against configuration.md first, not an ENV. Remove the redundant `/app/migrations` COPY (migrations are compile-time embedded).
- **Depends on:** —
- **Verify:** `docker build` succeeds; compose stack boots; obtaining a dex token via the documented flow authenticates a GraphQL request.

### S29: README and pointer docs
- [ ] **Docs:** — (housekeeping mandated by docs/README.md; no V entries)
- **Files:** `README.md`, `falcon-api/README.md`, `falcon-stream/README.md`
- **Change:** Trim the root README to overview + quickstart + a pointer into `docs/`; delete its hand-maintained feature matrix and architecture details now owned by `docs/architecture.md`. Replace the two crate READMEs' duplicated design content (including `falcon-api`'s driftable hand-written SDL sketch) with short pointers to the owning docs.
- **Depends on:** — (best done last, after Phase 1–3 change what's true)
- **Verify:** No design assertion appears in a README that contradicts `docs/`.

---

## Coverage table

Every deviation in every doc, mapped to exactly one slice.

| Doc | Deviation | Slice |
|---|---|---|
| architecture.md | V1 analysis path disconnected | S21 |
| architecture.md | V2 recording path non-playable | S20 |
| architecture.md | V3 testkit empty | S25 |
| architecture.md | V4 supervision helpers unused | S9 |
| configuration.md | V1 dead config keys | S12 (cors), S17 (motion_gating), S18 (interval, enabled, per-camera flags), S23/S24 (model paths+sha, detector_confidence), S19 (camera url/credentials/transport), S8 (auth.client_id: delete) — see note below |
| configuration.md | V2 EncryptionConfig::check orphaned | S8 |
| configuration.md | V3 Box::leak in validation | S8 |
| configuration.md | V4 auth default footgun | S8 |
| core/ids-and-time.md | V1 TestClock doc reference | S25 |
| core/event-bus.md | V1 parallel CameraDbState | S2 |
| core/event-bus.md | V2 dead EventBusError::Closed | S1 |
| core/observability.md | V1 counter `_total` naming | S6 |
| core/observability.md | V2 RUST_LOG never read | S28 |
| core/shutdown.md | V1 span parenting inconsistency | S5 |
| core/shutdown.md | V2 await_with_timeout count | S5 |
| core/shutdown.md | V3 wiring bypasses supervision | S9 |
| core/errors.md | V1 dead ShutdownError | S1 |
| core/errors.md | V2 dead ConfigError::InvalidUrl | S1 |
| core/errors.md | V3 fabricated ConfigError::Read in wiring | S9 |
| storage/interface.md | V1 list doc omits ordering | S3 |
| storage/backends.md | V1 list page-local sort | S3 |
| storage/backends.md | V2 dead map_err branch | S3 |
| storage/redundancy.md | V1 sequential replicas | S4 |
| storage/redundancy.md | V2 fallback latency sample | S4 |
| db/schema.md | V1 no migration 0004 | S15 |
| db/schema.md | V2 CameraDbState duplicate | S2 |
| db/repositories.md | V1 set_state no NotFound | S7 |
| stream/ingest.md | V1 no RTSP implementation | S19 |
| stream/ingest.md | V2 synthetic hardwired | S19 |
| stream/ingest.md | V3 payload doc-comment wrong | S6 |
| stream/recording.md | V1 concat muxer in production | S20 |
| stream/recording.md | V2 motion_gating dead | S17 |
| stream/recording.md | V3 wall-clock comment wrong | S6 |
| stream/keyframes.md | V1 tee never invoked | S21 |
| stream/keyframes.md | V2 lint hack in tee | S6 |
| stream/hls.md | V1 init key string-split | S15 |
| stream/hls.md | V2 hardcoded BANDWIDTH/CODECS | S20 |
| stream/hls.md | V3 segments not fMP4 | S20 |
| stream/retention.md | V1 first-camera retention | S14 |
| stream/supervision.md | V1 lint hacks in mark_state | S6 |
| stream/supervision.md | V2 chain lacks keyframe tee | S21 |
| cv/pipeline.md | V1 ConstantDecoder in production | S22 |
| cv/pipeline.md | V2 detection.interval dead | S18 |
| cv/pipeline.md | V3 zero keyframes (mirror) | S21 |
| cv/detection.md | V1 stub detector unconditional | S23 |
| cv/detection.md | V2 ORT path untested | S23 |
| cv/face.md | V1 ArcFace [0,1] normalization | S24 |
| cv/face.md | V2 no ORT face detector | S24 |
| cv/face.md | V3 matcher refresh startup-only | S16 |
| cv/models.md | V1 ModelStore dead code | S23 |
| api/graphql.md | V1 fabricated event identity | S10 |
| api/graphql.md | V2 fabricated state/health timestamps | S10 |
| api/graphql.md | V3 unpaginated list fields | S11 |
| api/graphql.md | V4 hardcoded 32/50 limits | S11 |
| api/graphql.md | V5 no hard cap clamp | S11 |
| api/auth.md | V1 WS auth header-only, silent fallthrough | S12 |
| api/auth.md | V2 module doc misstates dev-noauth | S6 |
| api/http.md | V1 readiness stub | S12 |
| api/http.md | V2 no CORS layer | S12 |
| server/wiring.md | V1 keyframe tee not installed | S21 |
| server/wiring.md | V2 synthetic ingest unconditional | S19 |
| server/wiring.md | V3 concat muxer wired | S20 |
| server/wiring.md | V4 motion_gating unread | S17 |
| server/wiring.md | V5 ConstantDecoder wired | S22 |
| server/wiring.md | V6 stub object detector | S23 |
| server/wiring.md | V7 stub face stack | S24 |
| server/wiring.md | V8 matcher refresh startup-only | S16 |
| server/wiring.md | V9 first-camera retention | S14 |
| server/wiring.md | V10 no CORS/Trace middleware | S12 |
| server/wiring.md | V11 bare spawns, untimed drain | S9 |
| server/wiring.md | V12 public_origin fallback | S13 |
| server/wiring.md | V13 dead compile-check helper | S6 |
| server/runtime.md | V1 unused listenfd dep | S6 |
| operations/deployment.md | V1 nightly toolchain drift | S27 |
| operations/deployment.md | V2 dex redirect to missing route | S28 |
| operations/deployment.md | V3 dead RUST_LOG env | S28 |
| operations/deployment.md | V4 redundant migrations COPY | S28 |
| operations/testing.md | V1 testkit empty | S25 |
| operations/testing.md | V2 TestClock doc reference | S25 |
| operations/testing.md | V3 falcon-server untested, dead dev-deps | S26 |
| operations/testing.md | V4 OidcVerifier untested | S26 |
| operations/testing.md | V5 proptest unused | S26 |

**Note on configuration.md V1** (the one deliberately multi-slice row):
it is an umbrella deviation ("every key consumed or deleted") whose
constituent keys are each made live (or deleted) by the slice that owns the
consuming feature, as itemized in the table row. configuration.md's V1
entry itemizes every dead key; strike each key from that entry as its
owning slice lands, and delete the entry when the list is empty. `api/auth.md` V1's WS
`connection_init` token path is implemented alongside the CORS/browser
work in S12 since both exist for browser clients.
