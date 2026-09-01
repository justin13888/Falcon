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
capabilities, Phase 4 is ops/testing/doc debt, Phase 5 is productionization,
Phase 6 is streaming-robustness hardening. Within a phase, slices are
independent unless *Depends on* says otherwise.

Phases 1–6 are complete: they brought the code into conformance with the
documents as they stood. **Phases 7–9 are different in kind.** Their
deviations were not discovered in the code — they were created deliberately
by expanding the target design in the documents first, which is the corpus's
own mechanism for adding scope honestly (see
[`docs/README.md`](docs/README.md): Design sections describe the target
system, and anything not yet built is a `V` entry). Phase 7 hardens what
already runs, Phase 8 expands what Falcon can ingest and analyze, and
Phase 9 turns it into something an operator uses directly. **Phase 10**
closes the issues S30 filed that Phase 9 left open, after auditing which of
them the intervening work had already satisfied.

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
- [x] **Docs:** core/observability.md V1; stream/ingest.md V3; stream/recording.md V3; stream/keyframes.md V2; stream/supervision.md V1; api/auth.md V2; server/wiring.md V13; server/runtime.md V1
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
- [x] **Docs:** core/shutdown.md V3; server/wiring.md V11; core/errors.md V3; architecture.md V4
- **Files:** `falcon-server/src/wiring.rs`
- **Change:** Replace the five bare `tokio::spawn`s (signal, per-camera supervisors, sweeper, CV scheduler) with `spawn_supervised`/`spawn_supervised_unit` so any task exit trips the root token (architecture.md D5). Post-serve drain becomes `await_with_timeout(handles, 30s)` instead of untimed awaits. Storage/db build failures return the honest `WiringError` from S1 instead of fabricated `ConfigError::Read`.
- **Depends on:** S1, S5
- **Verify:** Integration test (or manual): kill the sweeper task → process exits cleanly; SIGTERM under load exits within the drain timeout.

### S10: Persisted event identity end-to-end
- [x] **Docs:** api/graphql.md V1, V2
- **Files:** `falcon-cv/src/scheduler.rs`, `falcon-stream/src/recorder.rs`, `falcon-stream/src/supervisor.rs`, `falcon-core/src/event_bus.rs`, `falcon-api/src/types.rs`, `falcon-api/src/schema.rs`
- **Change:** Producer contract (api/graphql.md Design): the bus `Event` envelope carries the persisted row's identity — producers construct `Event { id: row_id, at: occurred_at, payload }` (add an `Event::with_identity` constructor) instead of `Event::new` minting fresh values. GraphQL subscription resolvers map from the full envelope (id, at) + payload; delete the `EventId::new()` / `Utc::now()` fabrication in `DetectionEventOut::from`, `FaceMatch::from`, `CameraStateChange`, `SystemHealth::from_event`.
- **Depends on:** —
- **Verify:** End-to-end test: subscribe to `detectionEvents`, insert via scheduler, assert the subscription event's `id` equals the DB row id and `acknowledgeDetection(eventId)` succeeds with it.

### S11: Pagination policy everywhere
- [x] **Docs:** api/graphql.md V3, V4, V5
- **Files:** `falcon-api/src/schema.rs`, `falcon-db/src/repositories/{segment,camera,face,system_event,audit}.rs` (add limit/offset params where missing)
- **Change:** Apply the pinned policy (api/graphql.md Design): every list field takes `limit` (default 50, clamp to hard cap 500) + `offset`. Add args to `segments`, `cameras`, `faceIdentities`; convert `systemHealth` (was fixed 32) and `auditLog` (was fixed 50) to paginated; clamp `recordings`/`detectionEvents`.
- **Depends on:** —
- **Verify:** Schema-level tests: limit=9999 clamps to 500; defaults are 50; `segments(recordingId, limit, offset)` pages correctly.

### S12: Real readiness, CORS, and request tracing
- [x] **Docs:** api/http.md V1, V2; server/wiring.md V10
- **Files:** `falcon-api/src/routes.rs`, `falcon-server/src/wiring.rs`
- **Change:** `/health/ready` executes `SELECT 1` on the pool and a storage `head` probe on a sentinel key; any failure → `503` with JSON detail (api/http.md Design). `ApiState` gains the needed handles (pool + storage) or a `ReadinessProbe` closure. Wiring installs `CorsLayer` built from `server.cors_allow_origins` (exact-origin allowlist; empty = no CORS headers) and `TraceLayer` on the router.
- **Depends on:** —
- **Verify:** Integration test: ready = 200 with live deps; stop DB (in-memory: drop pool) → 503. CORS preflight from an allowed origin echoes it; disallowed origin gets no ACAO header.

### S13: `public_origin` startup validation
- [x] **Docs:** server/wiring.md V12
- **Files:** `falcon-server/src/wiring.rs`
- **Change:** If `server.public_origin` is unset and the bind address is unroutable (`0.0.0.0` / `[::]`), startup fails with an actionable error naming the key; the `http://{bind}` fallback remains only for concrete loopback binds (server/wiring.md Design).
- **Depends on:** —
- **Verify:** `falcon config-validate` / `serve` with default bind and no public_origin errors; with `bind=127.0.0.1:3000` it starts.

### S14: Per-camera retention
- [x] **Docs:** stream/retention.md V1; server/wiring.md V9
- **Files:** `falcon-stream/src/retention.rs`, `falcon-db/src/repositories/segment.rs`, `falcon-server/src/wiring.rs`
- **Change:** `SegmentRepo` gains `list_expired_for_camera(camera_id, cutoff, limit)`. The sweeper iterates the configured cameras each tick, computing a per-camera cutoff from that camera's `retention_days` (0 = keep forever). Wiring passes the full camera map, not the first entry's policy (stream/retention.md Design).
- **Depends on:** —
- **Verify:** Test with two cameras (1-day vs 30-day retention) and aged segments: only the 1-day camera's segments are deleted.

### S15: Migration 0004 — init segment key on the recording row
- [x] **Docs:** db/schema.md V1; stream/hls.md V1
- **Files:** `falcon-db/migrations/0004_recording_init_key.sql` (new), `falcon-db/src/types.rs`, `falcon-db/src/repositories/recording.rs`, `falcon-stream/src/recorder.rs`, `falcon-stream/src/hls.rs`
- **Change:** `ALTER TABLE recordings ADD COLUMN init_storage_key TEXT` (nullable — pre-0004 rows lack it). Recorder stores the init key when it uploads the init segment. HLS resolves the init segment from the recording row; the `rsplit_once("/seg-")` derivation remains only as a fallback for legacy rows (or is dropped once data is migrated — doc pins the fallback window).
- **Depends on:** —
- **Verify:** Migration applies on an existing DB; end-to-end test asserts `/streams/{id}/init.m4s` serves bytes fetched via the recording row.

### S16: Face matcher freshness
- [x] **Docs:** cv/face.md V3; server/wiring.md V8
- **Files:** `falcon-cv/src/matcher.rs`, `falcon-api/src/schema.rs`, `falcon-server/src/wiring.rs`
- **Change:** `enrollFace` / `deleteFaceIdentity` mutations trigger `FaceMatcher::refresh()` after commit (matcher handle enters `GraphQLContext`); wiring also spawns a periodic refresh (supervised, interval pinned in cv/face.md Design — 60s) as a safety net for out-of-band DB edits.
- **Depends on:** S9 (supervised spawn helper usage)
- **Verify:** Test: enroll via GraphQL, then `match_face` finds the new enrollment without restart.

### S17: Honor `cameras.*.motion_gating`
- [x] **Docs:** stream/recording.md V2; server/wiring.md V4
- **Files:** `falcon-server/src/wiring.rs`
- **Change:** Per camera: `motion_gating = true` selects `PayloadDeltaGate`, `false` selects `AlwaysRecord` (stream/recording.md Design; the SSIM-grade gate remains future work behind the same trait).
- **Depends on:** —
- **Verify:** Unit test on the selection function; recorder metrics show skipped frames with the gate on and a static synthetic stream.

### S18: Detection sampling throttle (`detection.interval`)
- [x] **Docs:** cv/pipeline.md V2
- **Files:** `falcon-cv/src/scheduler.rs`, `falcon-server/src/wiring.rs`
- **Change:** `SchedulerConfig` gains `sample_interval` wired from `detection.interval` (default 500ms). The scheduler drops keyframes arriving within `sample_interval` of the last **processed** keyframe per camera, *before* decode/inference (cv/pipeline.md Design); the existing debounce continues to gate event emission after inference. Also respect `detection.enabled` and per-camera `detection_enabled`/`face_enabled` flags here or in S23/S24 wiring (docs pin them as live keys).
- **Depends on:** —
- **Verify:** Unit test with `TestClock`/mock detector: 10 keyframes in 1s at 500ms interval → ≤3 inferences.

---

## Phase 3 — Production capability

### S19: RTSP ingest (`RetinaCameraIngest`)
- [x] **Docs:** stream/ingest.md V1, V2; server/wiring.md V2
- **Files:** `falcon-stream/src/ingest.rs` (or new `ingest/retina.rs`), `falcon-server/src/wiring.rs`
- **Change:** Implement `RetinaCameraIngest` per stream/ingest.md Design: `retina` session with credentials from `username`/`password_env`, transport per `cameras.*.transport`, demux to Annex-B access units, `is_keyframe` from NAL type via `h264-reader`, parameter sets into `StreamParameters`. No internal reconnection (supervisor loops). Wiring dispatches on URL scheme: `rtsp://` → retina; the synthetic ingest remains selectable for dev/test configs (scheme or explicit flag per the doc).
- **Depends on:** —
- **Verify:** Against the compose `mediamtx` + an ffmpeg test pattern publisher: camera goes Healthy, segments accumulate, keyframes flagged; kill the stream → supervisor backoff/reconnect observed.

### S20: Real fMP4 muxer (`Mp4SegmentMuxer`)
- [x] **Docs:** stream/recording.md V1; stream/hls.md V2, V3; architecture.md V2
- **Files:** `falcon-stream/src/muxer.rs` (or new `muxer/fmp4.rs`), `falcon-stream/src/hls.rs`, `falcon-server/src/wiring.rs`
- **Change:** Implement `Mp4SegmentMuxer` per stream/recording.md Design: init = `ftyp`+`moov` with `avcC` from SPS/PPS; media segments = `moof`+`mdat` with Annex-B→AVCC length-prefix repackaging, sequence number and `baseMediaDecodeTime` from segment sequence/PTS; no transcoding. Wire it as the production muxer; demote `ConcatSegmentMuxer` to a test fixture whose `content_type()` stops claiming `video/iso.segment`. HLS master playlist derives `CODECS` (and resolution-based `BANDWIDTH` estimate) from `StreamParameters`/SPS instead of hardcoding `avc1.42e01f`/2000000.
- **Depends on:** S19 (real SPS/PPS to mux; can be developed against captured fixtures first)
- **Verify:** `ffprobe` validates init+segment concatenation; hls.js (or `ffplay` on the playlist) plays the live stream; end-to-end test asserts `styp/moof/mdat` box structure.

### S21: Connect the keyframe tee
- [x] **Docs:** stream/keyframes.md V1; stream/supervision.md V2; cv/pipeline.md V3; server/wiring.md V1; architecture.md V1
- **Files:** `falcon-server/src/wiring.rs`, `falcon-stream/src/supervisor.rs` (thread the tee into the recorder chain)
- **Change:** Every camera's frame stream is wrapped with `tee_keyframes(stream, broadcaster)` between ingest and recorder, so the keyframe bus feeds the `DetectionScheduler` (stream/keyframes.md Design). Delete the `let _ = keyframe_bus` escape hatch.
- **Depends on:** —
- **Verify:** End-to-end test: synthetic camera + mock decoder/detector → `falcon_cv_keyframes_processed_total` increments; detection rows appear.

### S22: Real keyframe decoder (`OpenH264Decoder`)
- [x] **Docs:** cv/pipeline.md V1; server/wiring.md V5
- **Files:** `falcon-cv/src/decoder.rs` (or new `decoder/openh264.rs`), `falcon-cv/Cargo.toml`, `falcon-server/src/wiring.rs`
- **Change:** Implement `OpenH264Decoder` per cv/pipeline.md Design (in-process `openh264` crate, Annex-B keyframe → RGB `DynamicImage`; license note pinned in the doc). Wire as production decoder; `ConstantDecoder` demoted to tests.
- **Depends on:** S21 (useful only once keyframes flow); S19 for real streams
- **Verify:** Unit test decoding a checked-in H.264 IDR fixture to expected dimensions; e2e with RTSP camera yields non-blank frames (assert non-constant pixel variance).

### S23: Model-gated ORT object detection
- [x] **Docs:** cv/detection.md V1, V2; cv/models.md V1; server/wiring.md V6
- **Files:** `falcon-server/src/wiring.rs`, `falcon-cv/src/model_store.rs` (as-is), `falcon-cv/tests/` (new, model-gated)
- **Change:** Wiring resolves `detection.model_path` through `ModelStore::ensure` (verifying `model_sha256` when set): file present → `OrtYoloDetector`; absent → stub + prominent startup `warn!` (server/wiring.md impl-selection matrix). `detection.enabled=false` skips the scheduler entirely. Add `#[ignore]`-by-default (env-gated) integration tests that run real YOLO inference when a model file is provided.
- **Depends on:** S21, S22 (for end-to-end value; wiring change itself independent)
- **Verify:** Startup log matrix: with/without model file selects the right impl; gated test passes with `FALCON_TEST_YOLO_MODEL=… cargo test -- --ignored`.

### S24: ORT face stack (RetinaFace + ArcFace)
- [x] **Docs:** cv/face.md V1, V2; server/wiring.md V7
- **Files:** `falcon-cv/src/face.rs` (or new `ort_retinaface.rs`), `falcon-cv/src/ort_arcface.rs`, `falcon-cv/src/image_ops.rs`, `falcon-server/src/wiring.rs`
- **Change:** Implement `OrtRetinaFaceDetector` per cv/face.md Design (loads `face.detector_model_path`, score threshold `face.detector_confidence`, NMS, landmark output). Fix ArcFace input normalization to the pinned `[−1,1]` (`(x/255 − 0.5)/0.5`). Wire both through `ModelStore` with the same present-or-stub-with-warning rule as S23. Landmark-based alignment lands with the detector's landmarks (scoped in the doc as the follow-up decision if deferred).
- **Depends on:** S23 (shares the selection scaffolding)
- **Verify:** Model-gated test: known face image → detection + embedding; enrolled identity matches above threshold; normalization change validated against a reference embedding.

---

## Phase 4 — Operations, testing, documentation debt

### S25: Populate `testkit`
- [x] **Docs:** operations/testing.md V1, V2; core/ids-and-time.md V1; architecture.md V3
- **Files:** `testkit/src/*.rs`, consumers' `Cargo.toml` dev-deps
- **Change:** Implement the fixture set pinned in operations/testing.md Design: `TestClock` (manual-advance `Clock` impl — `falcon-core/src/clock.rs` doc already references it), config builders, camera/Annex-B frame fixtures, in-memory `Repositories` + memory-`Storage` bundle helper, JWKS/JWT fixtures. Migrate at least the duplicated setup in `falcon-api/tests/*` onto it.
- **Depends on:** —
- **Verify:** `cargo test --workspace`; `testkit` has ≥1 consumer per fixture family.

### S26: Test debt — auth, server, dead dev-deps
- [x] **Docs:** operations/testing.md V3, V4, V5
- **Files:** `falcon-api/tests/` (new `oidc.rs`), `falcon-server/tests/` (new smoke test), `falcon-storage/` (proptest or remove), crate `Cargo.toml`s
- **Change:** `OidcVerifier` gets wiremock-backed tests (discovery, JWKS rotation/TTL, RSA+EC keys, aud/iss/exp/skew failures) — the wiremock dev-dep is finally used. `falcon-server` gets a boot smoke test (in-memory config → serve → /health/live → shutdown) using its declared dev-deps. `proptest` in falcon-storage is either used (StorageKey validation properties) or removed.
- **Depends on:** S25
- **Verify:** `cargo test --workspace`; no unused dev-deps flagged.

### S27: Pin the toolchain to stable
- [x] **Docs:** operations/deployment.md V1
- **Files:** `rust-toolchain.toml`
- **Change:** `channel = "1.90"` (stable, matching `rust-version` and the Dockerfile) instead of undated `nightly`. (Originally landed as 1.85; superseded by the 1.90 pin documented in operations/deployment.md D3.)
- **Depends on:** — (run `cargo build --workspace` first to confirm nothing needs nightly)
- **Verify:** Clean `cargo build --workspace && cargo test --workspace` on the pinned stable; Docker image builds.

### S28: Deploy hygiene — dex, RUST_LOG, migrations COPY
- [x] **Docs:** operations/deployment.md V2, V3, V4; core/observability.md V2
- **Files:** `deploy/dex.yaml`, `deploy/Dockerfile`, `deploy/compose.yaml`
- **Change:** dex example reconfigured per api/auth.md D1 (Falcon is a pure resource server): device-flow client or documented SPA redirect, with a comment stating tokens are obtained out-of-band — remove the nonexistent `/oidc/callback` redirect. Remove the dead `RUST_LOG` ENV from the image and compose (log filter comes from `observability.log_filter`; the doc pins this) — or, if env-based override is genuinely wanted, that is a config feature to propose against configuration.md first, not an ENV. Remove the redundant `/app/migrations` COPY (migrations are compile-time embedded).
- **Depends on:** —
- **Verify:** `docker build` succeeds; compose stack boots; obtaining a dex token via the documented flow authenticates a GraphQL request.

### S29: README and pointer docs
- [x] **Docs:** — (housekeeping mandated by docs/README.md; no V entries)
- **Files:** `README.md`, `falcon-api/README.md`, `falcon-stream/README.md`
- **Change:** Trim the root README to overview + quickstart + a pointer into `docs/`; delete its hand-maintained feature matrix and architecture details now owned by `docs/architecture.md`. Replace the two crate READMEs' duplicated design content (including `falcon-api`'s driftable hand-written SDL sketch) with short pointers to the owning docs.
- **Depends on:** — (best done last, after Phase 1–3 change what's true)
- **Verify:** No design assertion appears in a README that contradicts `docs/`.

---

## Phase 5 — Productionization

Phase 5 differs from Phases 1–4 in one mechanical way: it builds *new*
capability rather than discharging recorded deviations, and each slice
lands its doc change and code change **in the same PR** (docs/README.md
governance), so no `V<n>` entries are created or discharged. The **Docs:**
line lists the owning documents updated by the slice. Very large items are
GitHub issues, not slices:
[#1 ONVIF Profile S](https://github.com/justin13888/Falcon/issues/1),
[#2 LL-HLS](https://github.com/justin13888/Falcon/issues/2),
[#3 H.265 passthrough](https://github.com/justin13888/Falcon/issues/3),
[#4 ops-UI PKCE login](https://github.com/justin13888/Falcon/issues/4),
[#5 fsync/WAL durability](https://github.com/justin13888/Falcon/issues/5).

### S30: Doc-only foundation — philosophy, kept-decisions, layout freeze, issues
- [x] **Docs:** new `philosophy.md`; architecture.md D7, D8; api/http.md D4; api/graphql.md D5; stream/hls.md D1 (amended), D5; stream/recording.md D6; core/ids-and-time.md D5; storage/encryption.md D8; storage/interface.md D6; cv/detection.md D6; docs/README.md index + reading order
- **Files:** `docs/*` (above), `falcon-stream/src/lib.rs` + `falcon-stream/src/hls.rs` (stale LL-HLS comments), this file
- **Change:** Codify the design tenets (`philosophy.md` T1–T5) and pin every standing technology choice as a decision with its rejected alternatives: axum (not Salvo), SQLite, no-transcode/no-hardware-codecs (permanent), chrono (not jiff), zeroize (not secrecy), ort, GraphQL-only API, LL-HLS as the latency path (not WebRTC/LL-DASH), ONVIF Profile S as the camera boundary (no brand APIs, no firmware), minimal ops UI as the only first-party client. Freeze the storage key scheme as layout v1. File issues #1–#5.
- **Depends on:** —
- **Verify:** Docs-only + comments; ownership index updated; every new D-number cited by philosophy.md resolves.

### S31: Explicit `synthetic://` scheme; reject unknown camera URL schemes
- [x] **Docs:** configuration.md (`cameras.*.url` scheme table), server/wiring.md (ingest matrix row), stream/ingest.md (synthetic URL params)
- **Files:** `falcon-core/src/config.rs`, `falcon-server/src/wiring.rs`, `testkit/src/config.rs`
- **Change:** `validate_camera_config` accepts only `rtsp://` and `synthetic://` (the `http`/`https` acceptance and its false "best-effort MJPEG" doc comment are deleted — no HTTP ingest exists). `synthetic://name?fps=30&keyframe_every=30` parameters are parsed in wiring and replace the hardcoded synthetic cadence. `select_ingest_kind` becomes a three-way dispatch with a defensive `WiringError::UnsupportedCameraScheme`. testkit emits `synthetic://` URLs.
- **Depends on:** S30
- **Verify:** figment `Jail` tests: `https://` camera rejected with the pinned message; `synthetic://…?fps=12` round-trips into ingest cadence; wiring dispatch unit tests; smoke test green.

### S32: Split ops bind — `observability.metrics_bind`
- [x] **Docs:** configuration.md (new key), api/http.md (route table gains a bind column; `OpsState`), server/wiring.md (second listener)
- **Files:** `falcon-core/src/config.rs`, `falcon-api/src/routes.rs`, `falcon-server/src/wiring.rs`
- **Change:** Optional `observability.metrics_bind` (default unset = today's single-bind behavior). When set, wiring binds a second listener serving `ops_router` (`/metrics`, `/health/live`, `/health/ready`) via `spawn_supervised_unit` under the same root token; the main bind keeps `/health/*` (orchestrator probes) but no longer mounts `/metrics`. Enables per-service firewall policy without path filtering.
- **Depends on:** S30
- **Verify:** Smoke-test variant with `metrics_bind = 127.0.0.1:0`: `/metrics` 404 on main bind, 200 on ops bind; readiness identical on both.

### S33: Failure hardening — disk watermark, boot quick_check, media-condition classification
- [x] **Docs:** api/http.md (readiness `disk` check + readiness-is-an-alert-channel D), db/repositories.md (unconditional boot `quick_check` D), storage/interface.md (`MediaCondition`), core/observability.md (disk gauges), configuration.md (`storage.disk_min_free_bytes`)
- **Files:** `falcon-storage/src/disk.rs` (new), `falcon-storage/src/error.rs`, `falcon-db/src/pool.rs`, `falcon-api/src/routes.rs`, `falcon-server/src/wiring.rs`, `falcon-core/src/config.rs`
- **Change:** statvfs sampler (via `rustix`) per filesystem backend root feeding `falcon_storage_disk_available_bytes{root}` / `falcon_storage_disk_used_ratio{root}` gauges; readiness gains a `disk` check failing below `storage.disk_min_free_bytes` (default 1 GiB) while recording continues best-effort. `PRAGMA quick_check` runs unconditionally after connect/migrate; failure aborts startup pointing at the backup runbook. `io::ErrorKind::{StorageFull,ReadOnlyFilesystem}` (+ opendal kinds) classify into a `MediaCondition` surfaced in put-failure metrics labels and readiness detail. Memory-corruption stance is documented (panic=abort + orchestrator restart + Poly1305-authenticated reads + quick_check), no code.
- **Depends on:** S32
- **Verify:** ErrorKind-mapping unit tests; corrupted-DB boot test (bit-flip a temp DB → startup fails); watermark→503 integration test with a tempfile root and an absurd threshold; gauges present in `/metrics`.

### S34: Metrics completeness — gauges, HTTP, pool
- [x] **Docs:** core/observability.md (catalog), api/http.md (middleware)
- **Files:** `falcon-stream/src/hls.rs`, `falcon-core/src/event_bus.rs`, `falcon-api/src/routes.rs`, `falcon-db/src/pool.rs`, `falcon-server/src/wiring.rs`
- **Change:** `falcon_hls_window_segments{camera}` gauge; `falcon_event_bus_lagged_events_total` counter + `falcon_event_bus_receivers` gauge; `falcon_http_requests_total{route,status}` + `falcon_http_request_seconds{route}` via a `MatchedPath`-labeled axum middleware (bounded cardinality); `falcon_db_pool_connections{state}` gauge. Per-GraphQL-operation metrics explicitly rejected (unbounded cardinality) in the catalog.
- **Depends on:** S32
- **Verify:** Smoke test scrapes `/metrics` and asserts each pinned name appears.

### S35: Crate hygiene — drop anyhow, first CI workflow
- [x] **Docs:** core/errors.md (C1 tightened: no `anyhow` anywhere), api/http.md (`ApiError::Internal` type), philosophy.md T5 already pins the ladder
- **Files:** `falcon-db/src/error.rs` + `repositories/*.rs`, `falcon-api/src/error.rs`, `falcon-cv/Cargo.toml`, `.github/workflows/ci.yml` (new)
- **Change:** `DbError`/`ApiError` opaque sources become `Box<dyn std::error::Error + Send + Sync>`; `falcon-cv`'s unused `anyhow` dep dropped; `cargo machete` findings cleared. First CI workflow: fmt + clippy + test on stable.
- **Depends on:** —
- **Verify:** `cargo test --workspace`; `grep -r anyhow` clean outside `Cargo.lock`; CI green on push.

### S36: Operator runbooks — reverse proxy, backup/restore, failure model
- [x] **Docs:** new `operations/reverse-proxy.md`, new `operations/backup-restore.md`, docs/README.md index
- **Files:** docs only
- **Change:** Reverse-proxy runbook: exactly two supported proxies — nginx and Traefik — with literal tested configs (TLS termination, `/graphql` WS upgrade, unbuffered live playlists, segment caching, no proxy CORS), `public_origin` rule, network policy for unauthenticated surfaces + the S32 ops bind; Caddy documented as rejected. Backup/restore runbook: SQLite via `VACUUM INTO`, segment store, `FALCON_MASTER_KEY` (loss = footage loss; AAD binding), config; restore order; two-plane consistency; failure-model table (Falcon-handles vs admin-handles: RAID/ECC/TLS/power-loss — no-fsync assumption tracked as #5).
- **Depends on:** S32, S33 (so the documented behavior exists)
- **Verify:** Docs-only; proxy configs validated by hand against the compose stack.

### S37: Minimal ops UI
- [x] **Docs:** new `server/ops-ui.md` (owns the UI files), api/http.md (route table row), configuration.md (`server.enable_ui`), docs/README.md index
- **Files:** `falcon-server/src/ui.rs` (new), `falcon-server/ui/{index.html,app.js,style.css,hls.min.js}` (new), `falcon-server/src/wiring.rs`, `falcon-core/src/config.rs`
- **Change:** Framework-free vanilla-JS page embedded via `include_bytes!` (vendored, SHA-pinned hls.js — LAN/air-gapped friendly), served at `GET /ui` behind `server.enable_ui` (default true). Camera grid (state, last-segment age) + live HLS players, readiness panel, detection-event feed (GraphQL query + WS subscription). Auth v1: works under dev-noauth; under real auth a paste-bearer-token field (sessionStorage → `connection_init`); in-browser PKCE is #4.
- **Depends on:** S30 (architecture D8), S31 (synthetic demo camera)
- **Verify:** Integration test: `/ui` 200 with UI enabled, 404 when disabled; manual compose walkthrough with a `synthetic://` camera.

### S38: `falcon-bench` — criterion micro-benches
- [x] **Docs:** new `operations/benchmarks.md` (owns `falcon-bench/*` + workflow), docs/README.md index
- **Files:** `falcon-bench/` (new crate), root `Cargo.toml`
- **Change:** Micro-benches over the hot paths, reusing testkit fixtures: fMP4 muxer repackaging throughput, XChaCha20 seal/open at 1–8 MB segment sizes, HLS playlist render + window ingest, event-bus fan-out. Baselines recorded per-machine under `falcon-bench/baselines/`.
- **Depends on:** S35 (dep churn settled first)
- **Verify:** `cargo bench -p falcon-bench` runs; first baseline JSON committed.

### S39: `falcon-bench` — e2e harness + bench workflow
- [x] **Docs:** operations/benchmarks.md (scenario + report-schema pinning)
- **Files:** `falcon-bench/src/main.rs`, `.github/workflows/bench.yml` (new)
- **Change:** clap binary that drives the compiled **release falcon binary as a child process** (true RSS/boot path): temp config with N `synthetic://` cameras, fs storage, dev-noauth, metrics_bind. Scenarios: record-throughput (scraped recorder/storage metrics), graphql-search p50/p95/p99 over seeded rows, boot-to-ready (cold/warm) + SIGTERM drain time, resources (peak RSS via `/proc` VmHWM, CPU via utime/stime). JSON report (pinned schema) + human table. Workflow: `workflow_dispatch` + nightly, quick micro-benches + reduced e2e, artifact upload, informational only — real numbers come from on-device runs. CV scenario model-gated like existing CV tests.
- **Depends on:** S31, S38
- **Verify:** Local full run (4 cams × 30 fps × 60 s) emits schema-valid JSON; reduced run green in the workflow.

### S40: MQTT publisher
- [x] **Docs:** new `server/mqtt.md`, configuration.md (`[mqtt]`), docs/README.md index, operations/deployment.md (mosquitto profile)
- **Files:** `falcon-server/src/mqtt.rs` (new), `falcon-server/src/wiring.rs`, `falcon-core/src/config.rs`, `Cargo.toml` (rumqttc), `deploy/compose.yaml`
- **Change:** Optional `[mqtt]` section (broker host:port, credentials via env-indirection, topic prefix). A supervised task subscribes to the event bus and publishes detections, face matches, camera state, and system health at QoS 1; availability (LWT) topic; reconnect inside the task (like the camera supervisor, broker flaps are expected operation).
- **Depends on:** S30
- **Verify:** Golden unit tests over the pure `map_event` topic/payload contract; smoke variant boots with `mqtt.broker` pointing at a dead port and asserts health/shutdown are unaffected (the risky path is broker unavailability); manual end-to-end against the compose `mqtt` profile's mosquitto. The originally planned in-process `rumqttd` dev-dep was rejected as heavy re-testing of rumqttc's own protocol conformance (server/mqtt.md D4).

### S41: Home Assistant MQTT discovery
- [x] **Docs:** server/mqtt.md (HA section)
- **Files:** `falcon-server/src/mqtt.rs`
- **Change:** Retained HA discovery payloads on every connect: `binary_sensor` motion + person per camera (ON edges + HA `off_delay: 30`), camera-state `sensor` (`value_json.state` template), one HA device per camera, availability-gated. The planned MQTT `camera` entity was cut: MQTT discovery cannot carry a stream URL, so live view is a documented one-line HA generic-camera config pointing at the HLS master playlist (server/mqtt.md).
- **Depends on:** S40
- **Verify:** Golden tests for discovery JSON and ON-edge state messages; manual HA verification path documented against the compose mosquitto.

---

## Phase 6 — Streaming robustness hardening

Additive hardening from the 2026-07-17 audit. No `V` deviation entries —
each slice extends the owning docs' Design sections in the same commit
(the S29 precedent). The closing doc commit pins the per-stage
backpressure/degradation map in architecture.md. Shared convention:
edge-triggered `HealthSignal` (S43) with components `camera:{id}`,
`cv:camera:{id}`, `cv:keyframes:{id}`, `cv:persistence`, `storage:disk`.

### S42: Production-shaped auth-on example config
- [x] **Docs:** configuration.md, operations/deployment.md
- **Files:** `deploy/falcon.example.toml`, `deploy/compose.yaml`, test parsing the example through `FalconConfig`
- **Change:** Example config enables auth (placeholder issuer/audience, dev-noauth escape hatch commented); compose overrides via `FALCON_AUTH__ISSUER`/`FALCON_AUTH__AUDIENCE` pointing at the bundled dex + `depends_on`. Fixes the currently-unbootable compose stack (release image + auth-off config).
- **Depends on:** —
- **Verify:** `falcon config validate` passes on the example; compose boots and a dex token authenticates GraphQL.

### S43: HealthSignal and system-event persistence
- [x] **Docs:** core/event-bus.md, server/wiring.md, stream/supervision.md, api/graphql.md
- **Files:** `falcon-core/src/event_bus.rs`, `falcon-server/src/wiring.rs`, `falcon-stream/src/supervisor.rs`
- **Change:** Edge-triggered `HealthSignal` (degrade/recover, no repeats); supervised `health-recorder` task persists bus `SystemHealth` events to `system_events` (populating the GraphQL `systemHealth` query for the first time); camera supervisor emits recovery (`Up`) after reconnect.
- **Depends on:** —
- **Verify:** Edge-trigger unit tests; flaky-ingest supervisor test sees Degraded then Up; bus event lands as a `system_events` row.

### S44: Per-camera keyframe broadcasters with lag signal
- [x] **Docs:** stream/keyframes.md, server/wiring.md, core/observability.md
- **Files:** `falcon-stream/src/keyframe.rs`, `falcon-server/src/wiring.rs`
- **Change:** One broadcaster per camera (replaces the shared instance); `subscribe()` counts `Lagged` drops as `falcon_keyframes_lagged_total{camera}` and degrades `cv:keyframes:{id}`, recovering after sustained clean delivery. CV consumes a `select_all` merge.
- **Depends on:** S43
- **Verify:** Lag on a capacity-4 broadcaster fires metric+degrade then recovers; lag on one camera does not degrade another.

### S45: Explicit RTSP timeouts and sturdier error classification
- [x] **Docs:** configuration.md, stream/ingest.md, core/observability.md
- **Files:** `falcon-core/src/config.rs` (`[ingest]`), `falcon-stream/src/error.rs`, `falcon-stream/src/ingest.rs`, `falcon-server/src/wiring.rs`
- **Change:** `ingest.connect_timeout` (per RTSP setup phase) and `ingest.read_timeout` (max inter-frame gap) with `StreamError::Timeout` + `falcon_ingest_timeouts_total`; error classification walks the `source()` chain for `io::Error` before substring fallback.
- **Depends on:** —
- **Verify:** Classifier unit tests; connect timeout against a never-responding listener; read-timeout unit on the factored poll helper.

### S46: Tolerate isolated corrupt access units
- [x] **Docs:** stream/ingest.md, core/observability.md
- **Files:** `falcon-stream/src/ingest.rs`
- **Change:** Malformed AVC access units are skipped (`falcon_ingest_invalid_frames_total{camera}`) instead of ending the session; teardown only after `ingest.max_consecutive_invalid_frames` (default 30) consecutive failures; valid frames reset the gate.
- **Depends on:** S45 (config section)
- **Verify:** Gate unit tests; stream test where 29 bad AUs skip and the 30th consecutive tears down.

### S47: Mid-stream SPS/PPS change rolls over to a fresh recording
- [x] **Docs:** stream/recording.md, stream/ingest.md, stream/hls.md, core/observability.md
- **Files:** `falcon-stream/src/frame.rs`, `falcon-stream/src/ingest.rs`, `falcon-stream/src/recorder.rs`
- **Change:** Recorder detects in-band parameter-set changes on keyframes (byte-compare; identical resends never trigger) and rolls to a new recording with a fresh init segment (0004 model: one init per recording), without touching the RTSP session. `falcon_recorder_param_rollovers_total{camera}`. HLS follows via the existing recording-switch path; no `EXT-X-DISCONTINUITY` (noted deviation).
- **Depends on:** —
- **Verify:** Extractor/eq units incl. identical-resend no-op; recorder test yields two recordings with distinct init keys and restarted sequences.

### S48: CV decode-failure degradation per camera
- [x] **Docs:** cv/pipeline.md, configuration.md, core/observability.md
- **Files:** `falcon-core/src/config.rs`, `falcon-cv/src/scheduler.rs`, `falcon-server/src/wiring.rs`
- **Change:** Consecutive keyframe-decode failures per camera (`falcon_cv_decode_failures_total{camera}`) degrade `cv:camera:{id}` at `detection.decode_failure_threshold` (default 10); first success recovers.
- **Depends on:** S43
- **Verify:** Failing-decoder scheduler test: exactly one Degraded at threshold, Up on success.

### S49: Bounded deferred-write queue for detection/face rows
- [x] **Docs:** cv/pipeline.md (Owns gains `deferred.rs`), docs/README.md index, configuration.md, core/observability.md
- **Files:** `falcon-cv/src/deferred.rs` (new), `falcon-cv/src/scheduler.rs`, `falcon-core/src/config.rs`
- **Change:** DB insert failures enqueue rows into a bounded FIFO (`detection.write_retry_capacity` 512, `write_retry_max_age` 5m, 5s flush); live events still publish immediately (timeliness over consistency — `acknowledgeDetection` may transiently miss). Overflow/expiry drops are loud (`falcon_cv_deferred_dropped_total{kind,reason}`, `cv:persistence` degrade); drain-to-empty recovers. Depth gauge.
- **Depends on:** S43
- **Verify:** Mock-repo fail-then-succeed lands rows with Degraded/Up; overflow drops oldest; clock-driven expiry.

### S50: fsync-on-close for filesystem segments
- [x] **Docs:** storage/backends.md, configuration.md, core/observability.md
- **Files:** `falcon-storage/src/backend.rs`, `falcon-core/src/config.rs`, `falcon-server/src/wiring.rs`, `deploy/falcon.example.toml`
- **Change:** `storage.fsync_on_write` (default true) makes the fs backend `sync_all` file + parent dir after close (opendal exposes no fsync capability); `falcon_storage_fsync_seconds` histogram; closes the no-fsync durability window tracked in operations/backup-restore.md.
- **Depends on:** —
- **Verify:** Durable fs round-trip; non-fs backends ignore the flag.

### S51: Orphaned-object reconciliation sweep
- [x] **Docs:** stream/retention.md (Owns gains `orphan.rs`), docs/README.md index, db/repositories.md, configuration.md, core/observability.md
- **Files:** `falcon-stream/src/orphan.rs` (new), `falcon-db/src/repositories/segment.rs`, `falcon-core/src/config.rs`, `falcon-server/src/wiring.rs`
- **Change:** Supervised sweep (post-boot + `storage.orphan_sweep_interval` 6h) lists `cameras/` on the primary backend and deletes objects older than `storage.orphan_grace` (1h) with no DB row (segments by storage key, inits by recording), bounded per sweep. Collects crash-mid-put garbage.
- **Depends on:** —
- **Verify:** Memory-storage matrix: old orphan deleted, rowed/fresh/live-recording objects kept, cap honored.

### S52: Emergency eviction under disk pressure
- [x] **Docs:** stream/retention.md, storage/interface.md, configuration.md, core/observability.md
- **Files:** `falcon-storage/src/disk.rs`, `falcon-db/src/repositories/segment.rs`, `falcon-stream/src/retention.rs`, `falcon-core/src/config.rs`, `falcon-server/src/wiring.rs`
- **Change:** When free bytes drop below `storage.disk_min_free_bytes`, the retention sweeper evicts oldest ended segments (active recordings excluded by SQL) until watermark + `storage.disk_evict_hysteresis_bytes` (512 MiB), ignoring `retention_days` (documented decision); `storage:disk` degrade + `falcon_storage_eviction_active` gauge + per-camera eviction counter. `storage.disk_evict_enabled` default true.
- **Depends on:** S43
- **Verify:** Fake-pressure test: oldest-first, skips active, stops at hysteresis, Degraded/Up pair; disabled flag → no deletions.

### S53: EXT-X-DISCONTINUITY and per-recording init maps on recording switches
- [x] **Docs:** stream/hls.md, stream/recording.md, feature-inventory.md
- **Files:** `falcon-stream/src/hls.rs`
- **Change:** Media playlist emits `#EXT-X-DISCONTINUITY` between consecutive window entries whose `recording_id` differs, with a fresh `#EXT-X-MAP` after each (current recording → plain `init.m4s`; older → `init.m4s?rec=<id>`, resolved via `RecordingRepo::get`, unknown/unparseable → 404, legacy NULL → `/seg-` fallback). `WindowEntry` carries `recording_id`; window sorted `(recording_id, sequence)` since sequences restart per recording. `#EXT-X-DISCONTINUITY-SEQUENCE` (RFC 8216, after MEDIA-SEQUENCE, before MAP) increments when a switch boundary leaves the front of the window. Single-recording playlist is byte-identical apart from the new `DISCONTINUITY-SEQUENCE:0` line. Discharges the last registered deviation in the docs tree (hls.md "no `#EXT-X-DISCONTINUITY`").
- **Depends on:** S15, S20
- **Verify:** `cargo test -p falcon-stream` — playlist across a switch (tag + re-emitted MAP + exact ordering), discontinuity-sequence increments only when the boundary is truncated away (else 0), single-recording byte-identity, init handler `?rec=`/current/unknown-404, DB bootstrap reconstructs the boundary.

---

## Phase 7 — Reliability, operations, and edge hardening

Phases 1–6 brought the code into conformance with the documents as they
stood. Phases 7–9 discharge deviations created by a deliberate *expansion*
of the target design: the documents were changed first, on purpose, and the
code has not caught up yet. Phase 7 is the smallest and least coupled of the
three — it hardens what already runs and can proceed independently of the
media and product work.

### S54: `falcon healthcheck` subcommand and container liveness probing
- [x] **Docs:** server/runtime.md V3, operations/deployment.md V5, V6
- **Files:** `falcon-server/src/cli.rs`, `falcon-server/src/main.rs`, `deploy/Dockerfile`, `deploy/compose.yaml`
- **Change:** Add a `healthcheck` subcommand that issues one HTTP GET against the server's own liveness endpoint and exits 0 when live, non-zero otherwise. Probe URL derives from `server.bind` with a wildcard host (`0.0.0.0`, `::`, empty) rewritten to loopback, port verbatim; `--url` overrides, `--timeout` bounds it. Current-thread runtime, following `migrate`'s precedent. Writes nothing to stdout — the exit status is the result. Then add the Dockerfile `HEALTHCHECK` (exec form; the distroless image has no shell and no curl, which is why the binary must probe itself) and the compose `healthcheck` block. **It probes `/health/live` and never `/health/ready`** — readiness is an alert channel and not a kill switch (api/http.md), and probing readiness would restart-loop the server on a full disk exactly when an operator needs it up to triage.
- **Depends on:** —
- **Verify:** Unit tests for wildcard-host rewriting and timeout behavior; `cargo test -p falcon-server --test smoke` extended to assert `healthcheck` exits 0 against a live server and non-zero against a dead port; `docker build` + `docker inspect` shows the health state transitioning to `healthy`. *Residual: the `docker build`/`docker inspect` step was not run when the slice landed (no Docker on the implementing machine); the subcommand, Dockerfile `HEALTHCHECK`, and compose block are in place and the exit-code contract is covered by the smoke test.*

### S55: OTLP initialization order
- [x] **Docs:** core/observability.md V3
- **Files:** `falcon-core/src/observability.rs`, `falcon-server/src/main.rs`
- **Change:** Resolve whether `init` installing the OTLP batch exporter before the Tokio runtime exists actually works, since the batch exporter expects runtime context. Either reorder initialization so a runtime is present (observability.md A2 as written), or split installation so the tracing/metrics planes come up early and the OTLP exporter is installed once the runtime is running. The deviation is discharged by *verification against a real collector*, not by reasoning — a silently non-exporting tracer is the failure mode being ruled out.
- **Depends on:** —
- **Verify:** Run against the compose otel-collector and assert spans actually arrive; add a regression test that fails if the exporter is installed outside runtime context. *Residual: the collector run was not possible when the slice landed (no Docker on the implementing machine). The code path is provably runtime-safe instead — `serve` builds the runtime before `init`, installing the exporter outside a runtime is a typed error, and both directions are regression-tested in `falcon-core/src/observability.rs` — but span arrival at a live collector remains unverified.*

### S56: `crash-recovery` benchmark scenario and reliability-target measurement
- [x] **Docs:** operations/benchmarks.md V1, V3, operations/backup-restore.md V1, V2
- **Files:** `falcon-bench/src/main.rs`, `.github/workflows/bench.yml`
- **Change:** Add the `crash-recovery` scenario: N repeated SIGKILLs of the running server under active recording load; after each, record time-to-ready, run `PRAGMA quick_check`, and measure storage/DB divergence in both directions. Report under `crash_recovery` in the existing `falcon-bench/v1` schema. Add it to the nightly reduced run. Then measure the documented targets (crash-to-ready ≤ 30 s; loss ≤ one in-flight segment per camera) and restate them in backup-restore.md against real numbers, plus a defined method for the recording-availability metric.
- **Depends on:** S39
- **Verify:** `cargo run -p falcon-bench -- --scenario crash-recovery` produces a schema-valid report; the scenario detects a deliberately introduced corruption; nightly workflow run is green and informational (no gating, per benchmarks.md D4).

### S57: SQLite durability under power loss
- [x] **Docs:** operations/backup-restore.md V3, operations/benchmarks.md V2
- **Files:** `falcon-db/src/pool.rs`, `falcon-db/src/repositories/segment.rs`, `docs/operations/backup-restore.md`
- **Change:** `synchronous=NORMAL` in WAL mode does not fsync the WAL at commit, so a **power loss** — not a process crash — can lose transactions the application was told had committed. Segment bytes are fsynced on close while their rows may not be, so the asymmetry produces bytes-without-row: footage that physically exists and is permanently invisible to the API. Resolve it: either move the segment-row write path to `synchronous=FULL` (one fsync per segment commit is ~6/s at 50 cameras, trivial on the SSD the metadata plane belongs on) or measure the real loss window under fault injection and restate the documented bound to match. **A green `crash-recovery` run from S56 does not discharge this** — SIGKILL never loses a write, so that scenario is not evidence about power loss and must not be allowed to close the question.
- **Depends on:** S56
- **Verify:** **Option taken: `synchronous=FULL`** on every pool connection (`falcon-db/src/pool.rs`) — the deviation is discharged by *design change*, not by measurement. SIGKILL evidence (S56 `crash-recovery`) explicitly does **not** discharge this and was not cited: SIGKILL never loses a completed write, so it proves nothing about power loss. No VM power-cut rig exists in this environment, so the measurement route was rejected (benchmarks.md D6 records the decision and the rejected alternative). Asserted in-repo: a `falcon-db` pool test queries the effective `PRAGMA synchronous` from a file-backed WAL pool and requires `2` (FULL). Residual, non-load-bearing: end-to-end fault-injection confirmation of the layers below SQLite stays as the narrowed benchmarks.md V2. backup-restore.md A3 restates the power-loss bound: a committed segment row survives; the remaining window is the per-camera in-flight segment whose row never committed, reconciled by the orphan sweeper as designed.

### S58: Trusted-proxy client IP, auth-failure logging and metrics
- [x] **Docs:** api/http.md V4, api/auth.md V4, V5, api/graphql.md V9, operations/reverse-proxy.md V2, core/observability.md V4 (auth rows only — see the note below the coverage table)
- **Files:** `falcon-api/src/routes.rs`, `falcon-api/src/auth.rs`, `falcon-api/src/schema.rs`, `falcon-core/src/config.rs`
- **Change:** Add `server.trusted_proxies` (list of CIDR strings, default `[]`, unparseable entry is a startup validation error). Honor `X-Forwarded-For` **only** when the peer address matches the allowlist, taking the rightmost untrusted hop; expose the result as a `ClientIp` request extension. Log every rejected token at WARN with client IP and reason, carrying no token material, and emit `falcon_auth_failures_total{reason,transport}`. Carry client IP into audit entries. The empty default is deliberate: honoring the header unconditionally is a client-IP spoofing vector.
- **Depends on:** —
- **Verify:** `cargo test -p falcon-api` — spoofed `X-Forwarded-For` from an untrusted peer is ignored; trusted peer resolves the correct hop; each auth-failure reason increments its label; no token bytes appear in captured logs.

### S59: Ship a reverse proxy and rate limiting in the dev stack
- [x] **Docs:** operations/reverse-proxy.md V1, api/http.md V3, operations/host-setup.md V4
- **Files:** `deploy/compose.yaml`, `deploy/nginx/`, `deploy/prometheus.yaml`, `deploy/prometheus-rules.yaml`
- **Change:** Add a proxy service to the compose stack carrying the documented rate-limit configuration, so the boundary pinned in api/http.md D6 is backed by something an operator can actually run and copy. Separate buckets for API and HLS traffic — segment fetches are high-rate by nature and must not share a bucket with GraphQL calls — with health endpoints exempt. Add the documented disk-free alerting rule example.
- **Depends on:** S58
- **Verify:** Compose stack comes up; a burst of GraphQL requests is throttled while concurrent HLS playback is unaffected; `/health/live` is never throttled; client IPs appear in Falcon's logs through the proxy. **Verified as shipped:** no container runtime exists in the implementing environment, so the runtime portion of this check is deferred to the next `docker compose up`; what was verified here is everything verifiable statically — compose + Prometheus YAML parse, the nginx config's directives cross-checked against nginx docs (zones/upstream at `http` level via conf.d, `limit_req`/`limit_conn` semantics, WS upgrade headers, `proxy_buffering off` on playlists, regex-location `proxy_pass` without URI), the doc listing and `deploy/nginx/falcon.conf` byte-identical, and `FALCON_SERVER__TRUSTED_PROXIES='["172.28.0.0/16"]'` proven to parse into `server.trusted_proxies` (and an invalid CIDR to fail startup) via `falcon config-validate` against the compose-shaped environment.

---

## Phase 8 — Media capability

H.265 as a first-class codec, hardware decode, real motion detection, and
audio. This phase changes what Falcon can ingest and analyze; Phase 9
depends on parts of it but the two can overlap.

### S60: H.265 ingest
- [x] **Docs:** stream/ingest.md V4
- **Files:** `falcon-stream/src/ingest.rs`, `falcon-stream/src/frame.rs`
- **Change:** RFC 7798 depacketization, VPS/SPS/PPS parameter-set parsing, IRAP keyframe detection, and codec-symmetric stream selection so an H.265 camera is chosen the same way an H.264 one is. Populate `StreamParameters.vps`, which the frame contract already carries and nothing has ever set.
- **Depends on:** S19
- **Verify:** `cargo test -p falcon-stream` against recorded HEVC RTSP fixtures — parameter sets parsed, IRAP access units flagged as keyframes, dimensions and framerate extracted; an H.264 camera is byte-identically unaffected.

### S61: H.265 passthrough remux and HEVC codec strings
- [x] **Docs:** stream/recording.md V4, stream/hls.md V4
- **Files:** `falcon-stream/src/muxer.rs`, `falcon-stream/src/hls.rs`
- **Change:** `hvcC` init-segment construction alongside the existing `avcC` path, Annex-B to length-prefixed conversion for HEVC NAL units, and `hvc1.*` codec-string derivation from the init segment with a pinned HEVC fallback constant. Passthrough only — **no transcoding is introduced here or anywhere else** (recording.md D6 stands unamended).
- **Depends on:** S60
- **Verify:** `cargo test -p falcon-stream` — muxed HEVC segments play in a standards-compliant player; codec string matches the bitstream's profile/tier/level; H.264 output is byte-identical to before.

### S62: Decode backend abstraction — NVDEC with CPU fallback
- [x] **Docs:** cv/pipeline.md V4, V6, V7, core/event-bus.md V4, server/wiring.md V16, operations/deployment.md V7, V8, operations/host-setup.md V1, V2, V3, core/observability.md V4 (decode rows only)
- **Files:** `falcon-cv/src/decoder.rs`, `falcon-core/src/config.rs`, `falcon-server/src/wiring.rs`, `deploy/Dockerfile`, `deploy/compose.yaml`, `.github/workflows/ci.yml`
- **Change:** Introduce the `decode.backend` selection (`auto` | `nvdec` | `cpu`, default `auto`) with a startup NVDEC probe. `auto` falls back to CPU with a **loud WARN naming the reason** — silent fallback on a 50-camera deployment is a performance cliff the operator must be told about — and degrades the `cv:decode` health component, which does not recover in-process because the selection is made once at startup. Emit `falcon_cv_decode_backend_active` and `falcon_cv_decode_seconds`. Add the CUDA image variant and the compose GPU device reservation. Measure the ~50-camera target and the real NVDEC concurrent-session limit on the deployed driver, and correct host-setup.md against the numbers.
- **Depends on:** —
- **Verify:** Backend selection unit tests with a mocked probe; on GPU hardware, `auto` selects NVDEC and the gauge reflects it; with the GPU removed, `auto` falls back, warns, and degrades `cv:decode`; `nvdec` explicitly requested with no device is a startup failure, not a silent fallback.
- **Landed with two honest narrowings** (no GPU hardware was available to this slice): the nvcuvid decode-session engine is pinned as an open seam because no safe-Rust nvcuvid binding exists (cv/pipeline.md D8 records the survey and the forward path; V4 narrowed accordingly — selection, probe, fallback, health, metrics, config, and both deploy artifacts all shipped and are tested), and the 50-camera / NVDEC-session measurements remain pending GPU hardware (host-setup.md V1/V3 narrowed; V2 discharged). No measured numbers are claimed anywhere.

### S63: H.265 decode on both backends
- [x] **Docs:** cv/pipeline.md V5
- **Files:** `falcon-cv/src/decoder.rs`, root `Cargo.toml`, `docs/philosophy.md`
- **Change:** NVDEC decodes HEVC directly. The CPU fallback is the **open question recorded as cv/pipeline.md D7**: `openh264` is H.264-only and there is no mature pure-Rust HEVC decoder, so the three candidates are ffmpeg FFI, libde265 FFI, and NVDEC-only-for-HEVC with no CPU fallback. Whichever is chosen, **tenet T2 is amended openly in this same PR** — the minimal-dependency and `unsafe_code = "forbid"` posture is not to be quietly abandoned. Note that the standing rejections targeted an ffmpeg *subprocess*; in-process FFI is a different tradeoff and must be argued on its own terms rather than settled by citing that precedent.
- **Depends on:** S60, S62
- **Verify:** HEVC keyframes decode to correct pixel data on the selected backend; if a CPU HEVC path lands, it produces frames matching the NVDEC output within tolerance; philosophy.md T2 reflects the outcome.
- **Landed (D7 decided openly):** candidate 3 — **NVDEC-only HEVC, no CPU H.265 decode path, zero new dependencies**. Both in-process FFI candidates (ffmpeg FFI, libde265 FFI) are rejected in cv/pipeline.md D7 on their own terms, argued separately from the standing ffmpeg-*subprocess* rejections. Because no FFI landed, **philosophy.md T2 stands unamended** per its own pinned rule — its pressure note now records the outcome as case law, and the capability gap is documented (feature-inventory.md) instead. Mechanics: `KeyframeDecoder::supports` + `SchedulerKeyframe.codec` form a codec gate ahead of decode; on the CPU backend an H.265 camera is excluded from analysis **once, loudly** — one WARN naming camera/codec/backend/remedy, a single `cv:camera:{id}` degradation (recovering only if the camera later delivers a supported codec), and `falcon_cv_unsupported_codec_keyframes_total{camera,codec}` — never a per-keyframe `NalDecode` storm and never counted toward `decode_failure_threshold`. `NvdecDecoder` declares HEVC on the engine seam, so GPU HEVC analysis lights up when the V4 nvcuvid engine lands with no scheduler change. pipeline.md V5 retired (resolved by design; the NVDEC-HEVC residual folded into V4). The "decode to correct pixel data" half of Verify is not claimable without the session engine and GPU hardware — that evidence rides V4; what is verified here is the gate (unit + scheduler tests: exclusion once, H.264 byte-identically unaffected, capability declared per backend).

### S64: Motion gate v2 — decoded luma delta, decode-then-throttle ordering
- [x] **Docs:** stream/recording.md V5, stream/keyframes.md V3, V4, server/wiring.md V15
- **Files:** `falcon-stream/src/motion.rs`, `falcon-stream/src/keyframe.rs`, `falcon-cv/src/scheduler.rs`, `falcon-server/src/wiring.rs`
- **Change:** Replace `PayloadDeltaGate` as the production gate with `LumaDeltaGate` — downscaled decoded-keyframe luma delta with SSIM refinement, plus cooldown hysteresis so recording does not flap. **Invert the sampling throttle:** decode every keyframe once, hand the image to the motion gate unconditionally, then let `detection.interval` gate *inference* only. The gate must see every keyframe or it misses motion; inference need not. `PayloadDeltaGate` is retired to a dev/test stand-in. This ordering bug would not surface in testing at realistic 0.5–1 Hz keyframe rates against a 500 ms interval — it only bites on short-GOP cameras — which is why the ordering is pinned rather than left implicit.
- **Depends on:** S62
- **Verify:** `cargo test` — synthetic frame sequences trigger and release the gate at the documented thresholds; hysteresis prevents flapping; a short-GOP camera fixture confirms the gate sees every keyframe while inference is still throttled.

### S65: Motion zones
- [x] **Docs:** stream/recording.md V6
- **Files:** `falcon-stream/src/motion.rs`, `falcon-core/src/config.rs`
- **Change:** Per-camera polygon zones in normalized `[0,1]` frame coordinates, each with its own sensitivity, rasterized to masks once at config load rather than per frame. Pixels outside every zone are ignored; an empty zone list means the whole frame at the camera default. A polygon that rasterizes to an empty mask at the analysis resolution is a **load error**, not a silently dead zone.
- **Depends on:** S64
- **Verify:** `cargo test` — motion inside a zone triggers, identical motion outside it does not; per-zone sensitivities apply independently; degenerate and out-of-range polygons are rejected at load with a clear message.

### S66: Audio model licensing review (blocking gate)
- [x] **Docs:** cv/audio.md V9
- **Files:** `docs/cv/audio.md`, `docs/operations/deployment.md`
- **Change:** Verify that the chosen audio classification model and its training-data provenance are redistributable under AGPL-3.0 before any model-shipping or download path is built. This is a **gate, not a task** — S68 must not ship ahead of it. Record the outcome in the doc; if the default model does not clear, choose one that does.
- **Depends on:** —
- **Verify:** Written license determination in cv/audio.md naming the model, its license, and the redistribution conclusion.

### S67: Audio demux and passthrough recording
- [x] **Docs:** stream/ingest.md V5, stream/recording.md V7, cv/audio.md V2, V3
- **Files:** `falcon-stream/src/ingest.rs`, `falcon-stream/src/recorder.rs`, `falcon-stream/src/muxer.rs`, `falcon-cv/src/pcm.rs`
- **Change:** SETUP and demux the RTSP audio stream (AAC per RFC 3640, Opus, PCM), emit audio `MediaFrame`s, and carry a second track in the fMP4 init segment — passthrough, no audio transcoding. Video keyframe boundaries remain authoritative for segment cutting; audio rides alongside. Add the PCM decode path (decode, mono downmix, resample) that classification will consume, flagging any new dependency against tenet T2 in the same PR.
- **Depends on:** S60
- **Verify:** `cargo test -p falcon-stream` — recorded segments carry a playable audio track in sync with video; a camera with no microphone is completely unaffected and grows no empty track.

### S68: Audio classification, events, and triggered recording
- [x] **Docs:** cv/audio.md V1, V4, V5, V6, V7, V8, db/schema.md V3, core/event-bus.md V3, api/graphql.md V6, server/mqtt.md V1, server/wiring.md V17, core/observability.md V4 (audio rows only)
- **Files:** `falcon-cv/src/audio.rs`, `falcon-cv/src/ort_yamnet.rs`, `falcon-db/migrations/0005_audio_events.sql`, `falcon-db/src/repositories/`, `falcon-core/src/event_bus.rs`, `falcon-api/src/schema.rs`, `falcon-server/src/mqtt.rs`, `falcon-server/src/wiring.rs`
- **Change:** `AudioClassifier` trait with an ORT production impl and a stub fallback selected the same way the object detector already is, provisioned through `ModelStore` with SHA-256 verification. Migration `0005_audio_events` following the `detection_events` precedent exactly, including its deliberate no-foreign-keys rule. `EventPayload::AudioEvent` published after the row insert. `audioEvents` query and subscription, HA sound binary sensor with retained discovery, and the audio metrics. Audio-triggered recording forces the motion gate open for a cooldown so a sound that matters starts recording a visually static frame — a one-way, non-blocking override, so a classifier failure can never stop a recording. The whole subsystem stays off by default.
- **Depends on:** S66, S67, S65
- **Verify:** `cargo test` across crates — classification produces debounced events; the DB row lands before the bus event; the trigger opens the gate and releases after cooldown; with `audio.enabled = false` no audio task is spawned at all; with audio on and no model, the stub is selected and warns.

---

## Phase 9 — Product surface

Historical playback, the first-party web frontend, and ONVIF. This is the
phase that turns Falcon from a correct recording engine into something an
operator uses directly.

### S69: Historical playback — VOD playlists and the timeline query
- [x] **Docs:** stream/hls.md V5, api/graphql.md V7
- **Files:** `falcon-stream/src/hls.rs`, `falcon-api/src/schema.rs`, `falcon-db/src/repositories/segment.rs`
- **Change:** Time-range VOD playlist generation — given a camera and a start/end instant, emit an `EXT-X-PLAYLIST-TYPE:VOD` playlist with `#EXT-X-DISCONTINUITY` and per-recording `#EXT-X-MAP` at recording boundaries exactly as the live playlist already does. A range spanning retention-deleted footage yields a gap, not an error. Add the backing `SegmentRepo` time-range query on the indexed `segments.started_at`, and the `playbackTimeline` GraphQL query returning recording boundaries, gaps, and per-segment timing. Pagination reuses the existing `clamp_limit`/`resolve_offset` helpers rather than introducing a second pagination shape. The live path is unchanged.
- **Depends on:** S53
- **Verify:** `cargo test` — a VOD playlist across a recording switch carries the right discontinuities and init maps; a range over deleted footage returns a gap; a range exceeding the documented maximum span is rejected; live playlists are byte-identical to before.

### S70: Runtime camera lifecycle
- [x] **Docs:** server/wiring.md V14, server/mqtt.md V2
- **Files:** `falcon-server/src/wiring.rs`, `falcon-server/src/camera_registry.rs`, `falcon-api/src/schema.rs`, `falcon-server/src/mqtt.rs`
- **Change:** A camera added, updated, or removed through GraphQL starts, reconfigures, or tears down its supervised task chain live, instead of changing SQLite and waiting for a restart. MQTT re-emits Home Assistant discovery on camera-set changes and clears retained configs for removed cameras. An admin UI that silently requires a restart is worse than no admin UI, which is why this blocks the frontend's camera administration.
- **Depends on:** —
- **Verify:** Integration test — a camera added at runtime begins recording without a restart and appears in HA discovery; a removed camera stops cleanly, releases its resources, and has its retained configs cleared; a reconfigured camera picks up new settings without dropping neighbors.

### S71: Frontend foundation — build pipeline, SPA fallback, PKCE login
- [x] **Docs:** server/ops-ui.md V1, V2, V8, api/auth.md V3
- **Files:** `falcon-server/ui/**`, `falcon-server/src/ui.rs`, `falcon-api/src/auth.rs`, `falcon-core/src/config.rs`, `deploy/Dockerfile`, `.github/workflows/ci.yml`
- **Change:** Replace the four hand-written `include_str!` assets with a Vite + Svelte + TypeScript build embedded into the binary, preserving the single-binary property and the SHA-256 pinning discipline for vendored assets. Add the SPA fallback route. Replace paste-the-token with browser Authorization Code + PKCE against the configured OIDC issuer, adding `auth.browser_client_id`. **Falcon stays a pure resource server** — the redirect lands on a static frontend route served by the SPA fallback, no axum handler parses the authorization code, and no session cookie or BFF tier is introduced.
- **Depends on:** S58
- **Verify:** Image builds and serves the bundle; deep links resolve through the SPA fallback; PKCE login against the compose dex issuer yields a working token; no new server route parses an authorization code.

### S72: Frontend — live grid, playback timeline, event feeds
- [x] **Docs:** server/ops-ui.md V3, V9, V10
- **Files:** `falcon-server/ui/**`
- **Change:** Live camera grid with per-camera HLS playback, the playback timeline with scrubbing, seeking, and range export against `playbackTimeline` and the VOD route, the audio event feed alongside the existing detection feed, and the `cv:decode` chip in the readiness strip. Landed as the routed views (`src/lib/router.ts`, `views/PlaybackView.svelte`, the generalized `EventFeed`) with the timeline math — page merging, server-tolerance gap recomputation, wall-clock↔media-offset mapping, VOD range/URL helpers — as vitest-covered pure logic in `src/lib/timeline.ts`; the `cv:decode` chip sources from `systemHealth` (the readiness payload carries database/storage/disk only).
- **Depends on:** S69, S71
- **Verify:** Manual and Playwright coverage — scrub across a recording boundary, seek into retention-deleted range and see a gap rather than an error, export a range, receive live detection and audio events over the subscription. (Vitest covers the timeline math including gap seeks and boundary handling; live-browser/Playwright verification remains outstanding.)

### S73: Frontend — camera administration and face management
- [x] **Docs:** server/ops-ui.md V4, V5
- **Files:** `falcon-server/ui/**`
- **Change:** Add, edit, and remove cameras through the existing GraphQL mutations, taking effect immediately via S70; enroll and delete face identities and review matches. Landed as `views/CamerasView.svelte` (forms mirroring `AddCameraInput`/`UpdateCameraInput`, errors surfaced by `code`, per-camera state/`ptzSupported`/`zonesSource`, admin-gated off `{ me { roles } }`) and `views/FacesView.svelte` — enrollment is a validated JSON-paste of the embedding vector because `EnrollFaceInput` takes embeddings and no image route exists; match review follows the `faceMatches` subscription (the schema has no historical match query).
- **Depends on:** S70, S71
- **Verify:** A camera added through the UI records without a restart; a face enrolled through the UI is matched by the running matcher after its refresh interval.

### S74: ONVIF Profile S client
- [x] **Docs:** operations/camera-compatibility.md V1
- **Files:** `falcon-stream/src/onvif/`, `falcon-core/src/config.rs`
- **Change:** The hand-rolled minimal SOAP client pinned by philosophy.md T2 — WS-Discovery, `GetProfiles`/`GetStreamUri`, `GetDeviceInformation`, and the PTZ service. This is the camera-integration boundary from architecture.md D7 and blocks both PTZ and the compatibility program. Tracked as [#1](https://github.com/justin13888/Falcon/issues/1). Landed as `docs/stream/onvif.md` + `falcon-stream/src/onvif/`; S74 itself added no config surface — the endpoint-source question it deliberately left open (stream/onvif.md D7) was settled by the S75 backend, which added the config-only `cameras.*.onvif_url` key to `falcon-core/src/config.rs` (configuration.md); real-hardware verification remains outstanding and is carried by the S76 evidence loop (stream/onvif.md A3).
- **Depends on:** —
- **Verify:** Against real ONVIF hardware and a recorded-fixture test — discovery finds a camera, stream URIs resolve, device information is retrieved; malformed SOAP responses fail cleanly rather than panicking.

### S75: PTZ
- [x] **Docs:** api/graphql.md V8, server/ops-ui.md V7
- **Files:** `falcon-api/src/schema.rs`, `falcon-stream/src/onvif/`, `falcon-server/ui/**`
- **Change:** Implement the designed PTZ mutation surface — continuous move, stop, absolute and relative move, preset recall — backed by the ONVIF PTZ service and gated on admin authorization, plus the frontend controls that drive it. Cameras without PTZ report the capability as absent rather than failing on use. **[backend landed — 5da9320:** `ptzPresets` + the five mutations over a `PtzBackend` trait in `GraphQLContext`, `OnvifPtzBackend` with the config-only `cameras.*.onvif_url` endpoint source (stream/onvif.md D7 resolved), `Camera.ptzSupported`; api/graphql.md V8 discharged, ops-ui.md V7 narrowed to the UI controls.**]** **[UI landed:** `components/PtzControls.svelte` on the camera-detail view — press-and-hold arrows/zoom → `ptzContinuousMove` with a 5 s deadman, release (and unmount mid-hold) → `ptzStop`, preset list via `ptzPresets`/`ptzGotoPreset`; hidden entirely for non-PTZ cameras and non-admins; `ptzAbsoluteMove`/`ptzRelativeMove` stay API-only (no UI gesture binds them, ops-ui.md PTZ). V7 discharged.**]**
- **Depends on:** S74, S71
- **Verify:** Against PTZ hardware — each mutation moves the camera as specified and `stop` halts it; a non-PTZ camera advertises no capability and its mutations are rejected with a clear error, not a timeout.

### S76: `falcon camera-test` and the compatibility program
- [x] **Docs:** server/runtime.md V2, operations/camera-compatibility.md V2, V3, V4, V5, cameras/tested.md V1
- **Files:** `falcon-server/src/cli.rs`, `falcon-stream/src/onvif/`, `docs/cameras/tested.md`
- **Change:** The `camera-test` subcommand probes a camera — RTSP DESCRIBE, codec, resolution, framerate, keyframe interval, transport — and pulls manufacturer, model, firmware, and serial via ONVIF `GetDeviceInformation`, emitting the pinned `falcon-camera-report/v1` JSON for pull-request submission. **Serials are hashed, never published in cleartext** — they are device identifiers and publishing them is a privacy leak. Requiring ONVIF-sourced device fields raises the effort of a fabricated report without pretending it is unforgeable; that limitation is stated rather than glossed. Seed the table only with genuinely tested hardware. Landed as `falcon-stream/src/probe/` (the observation library, `docs/stream/probe.md`) + `falcon-server/src/camera_test/` (report v1, serial hashing, `--verify` validator — server/runtime.md, discharging camera-compatibility.md V2/V3/V5). **cameras/tested.md V1 and camera-compatibility.md V4 remain, deliberately narrowed:** no real hardware existed in the development environment, entries are never fabricated, and both docs now record that submissions are open and the residual is hardware evidence, not tooling.
- **Depends on:** S74
- **Verify:** The subcommand emits schema-valid JSON against real hardware; hashing is stable and non-reversible; a camera that answers RTSP but not ONVIF produces a clearly incomplete report rather than a plausible-looking one. (Hermetic verification landed: schema-validity tests for complete and incomplete reports, known-answer hash vectors, probe tests against synthetic/scripted ingest and mock ONVIF; the real-hardware run is the community evidence loop, stream/onvif.md A3.)

### S77: Motion zone editor and zone mutations
- [x] **Docs:** server/ops-ui.md V6
- **Files:** `falcon-api/src/schema.rs`, `falcon-server/ui/**`, `falcon-core/src/config.rs`
- **Change:** GraphQL zone mutations plus the frontend polygon editor drawn over a camera's frame. Last capability in the phase by design: zones are configuration-managed until this lands (api/graphql.md D8), so the editor cannot precede the mutations. **[backend landed — ebf9f06:** `Camera.zones`/`zonesSource` + `setCameraZones`/`clearCameraZones` with falcon-core's pinned validation, persisted as the `cameras.zones_json` override (migration 0006; non-NULL beats config — the pinned precedence rule) and applied to the running camera via `camera_zones_changed`/`rebuild_current`; ops-ui.md V6 narrowed to the polygon editor canvas.**]** **[UI landed:** `components/ZoneEditor.svelte`, a hand-rolled SVG overlay on the camera-detail live player — click-to-draw, close-at-first-vertex, draggable vertices, per-zone name/sensitivity, normalized [0,1] state submitted verbatim through `setCameraZones`, `clearCameraZones` "return to config", `zonesSource` shown with an overwrite warning; the pinned validation messages are mirrored client-side (`src/lib/zones.ts`, vitest-covered) and the server's surface inline. V6 discharged.**]**
- **Depends on:** S65, S71
- **Verify:** A zone drawn in the UI persists, takes effect on the running camera without a restart, and produces the same gating behavior as the equivalent configuration file entry.

---

## Phase 10 — Latency, the last camera-integration surface, and durability policy

The four issues filed by S30 that were still open after Phase 9 close here,
plus the two gaps auditing them exposed. Like Phases 5–9 these slices build
new capability rather than discharging recorded deviations, so each lands its
doc change and code change in the same PR and **no `V<n>` entries are created
or discharged**.

Auditing the five issues against the code first was load-bearing: three of
them were already satisfied. [#3 H.265 passthrough](https://github.com/justin13888/Falcon/issues/3)
shipped in S60/S61/S63 and [#4 ops-UI PKCE login](https://github.com/justin13888/Falcon/issues/4)
in S71, both closed here with evidence rather than reimplemented; the fsync
half of [#5](https://github.com/justin13888/Falcon/issues/5) shipped in
S50/S57, leaving only the checkpoint policy (S81). Each of those issues also
asked for something the shipped design had deliberately decided against —
`hev1` codec strings (stream/recording.md D10), `auth.ui_client_id`
(S71's `auth.browser_client_id`), a nested `cameras.*.onvif` credential
table and a separate `falcon-onvif` crate (stream/onvif.md D3, D7). None is
reopened; each divergence is recorded on the issue it came from.

### S78: LL-HLS — partial fragments in the muxer
- [x] **Docs:** stream/recording.md ("Media segment" fragment-sequence pin), stream/hls.md D1 (superseded by S79)
- **Files:** `falcon-stream/src/muxer.rs`, `falcon-stream/src/recorder.rs`
- **Change:** `SegmentMuxer` grows a part-level API alongside `build_segment`; `build_media_segment` emits N `moof`+`mdat` fragments per segment instead of exactly one. The `mfhd.sequence_number = recorder segment sequence + 1` invariant is renegotiated to a monotonic per-recording fragment counter. `SegmentBuffer` gains a part cut at `part_target_seconds` alongside the existing keyframe and hard cuts; only the first part of a segment is independent (it carries the IDR). Passthrough is untouched — no transcoding is introduced (recording.md D6 stands unamended).
- **Depends on:** —
- **Verify:** `cargo nextest run -p falcon-stream` — a segment's bytes are the exact concatenation of its parts; fragment sequence numbers are monotonic across a recording; H.264 single-part output stays byte-identical to the pre-LL-HLS golden.

### S79: LL-HLS — playlist, parts route, and blocking reload
- [ ] **Docs:** stream/hls.md (Design: `EXT-X-PART`/`EXT-X-SERVER-CONTROL`/`EXT-X-PRELOAD-HINT`, the parts route, D1 superseded, D9, D10), operations/reverse-proxy.md
- **Files:** `falcon-stream/src/hls.rs`, `deploy/nginx/falcon.conf`, `falcon-core/src/config.rs`
- **Change:** `HlsAssembler` gains a bounded **in-memory** part buffer for the open segment — parts are never written to storage, so the object count and byte volume reaching disk are unchanged (operations/host-setup.md "Write budget"). The live media playlist emits `EXT-X-SERVER-CONTROL` (`CAN-BLOCK-RELOAD=YES`, `PART-HOLD-BACK`), `EXT-X-PART-INF`, per-part `EXT-X-PART` rows and an `EXT-X-PRELOAD-HINT`; `playlist_handler` blocks on `_HLS_msn`/`_HLS_part` against a per-camera watch channel. VOD playlists are unchanged. The reverse-proxy doc and shipped nginx config gain the HTTP/2 + unbuffered long-poll requirements.
- **Depends on:** S78
- **Verify:** `cargo nextest run -p falcon-stream` — playlist tag shape and hold-back arithmetic; a request for a future `_HLS_msn` parks and releases only on part publication; a stale `_HLS_msn` returns immediately; the part buffer is bounded; a plain-HLS client ignoring the new tags still parses a valid playlist.

### S80: ONVIF pull-point events
- [x] **Docs:** stream/onvif.md (D6 superseded, D8, Design: event service), stream/recording.md (ONVIF trigger), architecture.md D7, configuration.md, core/observability.md
- **Files:** `falcon-stream/src/onvif/events.rs`, `falcon-stream/src/motion.rs`, `falcon-server/src/wiring.rs`, `falcon-core/src/config.rs`
- **Change:** `CreatePullPointSubscription`/`PullMessages`/`Renew`/`Unsubscribe` in the existing hand-rolled SOAP idiom, and a supervised per-camera consumer. Where a decoding motion gate exists the events force it open through the seam audio-triggered recording already uses; where one cannot run — `motion_gating` off, or H.265 on a CPU-only backend, where the gate fails open and records continuously (recording.md D11) — the subscription instead backs a standalone `OnvifMotionGate`. Closes the last surface of [#1](https://github.com/justin13888/Falcon/issues/1).
- **Depends on:** —
- **Verify:** `cargo nextest run -p falcon-stream -p falcon-server` against mock SOAP endpoints — a motion notification opens the gate and releases after the cooldown; the subscription renews before expiry and re-subscribes after loss; a device with no event service degrades to the existing gate rather than failing the camera.

### S81: SQLite WAL checkpoint policy
- [x] **Docs:** db/repositories.md (pragma table, D9), configuration.md, core/observability.md
- **Files:** `falcon-db/src/pool.rs`, `falcon-core/src/config.rs`, `falcon-server/src/wiring.rs`, `deploy/falcon.example.toml`
- **Change:** Pin `wal_autocheckpoint` and `journal_size_limit` rather than inheriting SQLite's implicit defaults, and run `PRAGMA wal_checkpoint(TRUNCATE)` at graceful shutdown after every writer has drained. Closes the remaining half of [#5](https://github.com/justin13888/Falcon/issues/5); the fsync half shipped in S50/S57.
- **Depends on:** —
- **Verify:** `cargo nextest run -p falcon-db` against a file-backed pool — both pragmas read back at their configured values; the WAL stays bounded across a write burst and grows unbounded with auto-checkpointing disabled; shutdown truncates the WAL to zero bytes and emits the catalog's checkpoint counters; the flag off emits none.

### S82: Edge-hardware write budget
- [ ] **Docs:** operations/host-setup.md (Write budget, A-entry), storage/backends.md D7, operations/backup-restore.md
- **Files:** `docs/*` (above)
- **Change:** State, rather than leave implied, that the service's only steady-state filesystem writers are the segment store (`storage.primary.root`) and SQLite plus its WAL (`database.url`) — models are read-only at boot and logs go to stdout/stderr with no file appender — so pointing those two keys off the boot device leaves it with no steady-state writes. Add the SD-card/eMMC write-amplification guidance the durability issue asked for, and frame `storage.fsync_on_write = false` against it.
- **Depends on:** S79, S81
- **Verify:** Doc-only. The claim is checked by inspection of every production write site, and by S79's guarantee that LL-HLS parts stay in memory.

### S83: Frontend in the pre-handoff gate
- [x] **Docs:** operations/deployment.md (mise task table), operations/testing.md
- **Files:** `mise.toml`
- **Change:** `mise run check` runs `format:check`, `lint`, `test` and `docs:check`, none of which touch `falcon-server/ui` — so a frontend regression is invisible until CI runs after a push, which is exactly the wrong side of the handoff gate. Add `node` to `[tools]` and `ui:check`/`ui:test`/`ui:build` tasks mirroring the CI job, including its `dist` drift guard, and depend `check` on them.
- **Depends on:** —
- **Verify:** `mise run check` fails on a deliberately broken Svelte type and on a stale `ui/dist`, and passes on a clean tree.

---

## Coverage table

Every deviation in every doc, mapped to exactly one slice.

| Doc | Deviation | Slice |
|---|---|---|
| architecture.md | V1 analysis path disconnected | S21 |
| architecture.md | V2 recording path non-playable | S20 |
| architecture.md | V3 testkit empty | S25 |
| architecture.md | V4 supervision helpers unused | S9 |
| configuration.md | V5 unconsumed config keys (umbrella, reinstated) | S62 (`decode.backend`), S67/S68 (`[audio]`), S58 (`server.trusted_proxies`), S71 (`auth.browser_client_id`), S64 (`motion_sensitivity`, `motion_luma_threshold`, `motion_cooldown_seconds`), S65 (`zones`) — see note below |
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
| core/observability.md | V3 OTLP init order unverified | S55 |
| core/observability.md | V4 catalogued metrics not emitted (umbrella) | S58 (auth rows), S62 (decode rows), S68 (audio rows) — see note below |
| core/event-bus.md | V3 no `EventPayload::AudioEvent` | S68 |
| core/event-bus.md | V4 no `cv:decode` health component | S62 |
| db/schema.md | V3 no `audio_events` / migration 0005 | S68 |
| stream/ingest.md | V4 no H.265 ingest | S60 |
| stream/ingest.md | V5 no audio demux | S67 |
| stream/recording.md | V4 no H.265 remux | S61 |
| stream/recording.md | V5 no `LumaDeltaGate` | S64 |
| stream/recording.md | V6 no motion zones | S65 |
| stream/recording.md | V7 no audio track muxed | S67 |
| stream/keyframes.md | V3 motion gate is not a keyframe consumer | S64 |
| stream/keyframes.md | V4 sampling throttle precedes decode | S64 |
| stream/hls.md | V4 no HEVC codec strings | S61 |
| stream/hls.md | V5 no time-range VOD playlists | S69 |
| cv/pipeline.md | V4 no NVDEC backend | S62 |
| cv/pipeline.md | V5 no H.265 decode | S63 (resolved by design: NVDEC-only, no CPU path — residual folded into V4) |
| cv/pipeline.md | V6 no backend selection or probe | S62 |
| cv/pipeline.md | V7 no decode-backend observability | S62 |
| cv/audio.md | V1 no audio subsystem | S68 |
| cv/audio.md | V2 ingest surfaces no audio | S67 |
| cv/audio.md | V3 no PCM decode path | S67 |
| cv/audio.md | V4 no ORT audio classifier | S68 |
| cv/audio.md | V5 no stub classifier or wiring | S68 |
| cv/audio.md | V6 no audio table, payload, or API surface | S68 |
| cv/audio.md | V7 no audio-triggered recording | S68 |
| cv/audio.md | V8 no audio metrics emitted | S68 |
| cv/audio.md | V9 model licensing unverified (blocking) | S66 |
| api/graphql.md | V6 no audio query/subscription | S68 |
| api/graphql.md | V7 no historical playback query | S69 |
| api/graphql.md | V8 no PTZ surface | S75 |
| api/graphql.md | V9 audit entries carry no client IP | S58 |
| api/auth.md | V3 no browser PKCE login | S71 |
| api/auth.md | V4 no auth-failure logging or metric | S58 |
| api/auth.md | V5 no client IP in auth logs | S58 |
| api/http.md | V3 rate-limit boundary unshipped | S59 |
| api/http.md | V4 no client IP resolution | S58 |
| server/wiring.md | V14 camera CRUD database-only, restart required | S70 |
| server/wiring.md | V15 production gate is `PayloadDeltaGate` | S64 |
| server/wiring.md | V16 no decode backend selection | S62 |
| server/wiring.md | V17 no audio classifier selection | S68 |
| server/ops-ui.md | V1 no build pipeline | S71 |
| server/ops-ui.md | V2 no SPA fallback | S71 |
| server/ops-ui.md | V3 no playback timeline | S72 |
| server/ops-ui.md | V4 no camera administration | S73 |
| server/ops-ui.md | V5 no face management | S73 |
| server/ops-ui.md | V6 no motion zone editor | S77 |
| server/ops-ui.md | V7 no PTZ controls | S75 |
| server/ops-ui.md | V8 paste-the-token auth | S71 |
| server/ops-ui.md | V9 no audio event feed | S72 |
| server/ops-ui.md | V10 no `cv:decode` readiness chip | S72 |
| server/mqtt.md | V1 no audio publishing or discovery | S68 |
| server/mqtt.md | V2 discovery emitted only on broker connect | S70 |
| server/runtime.md | V2 no `camera-test` subcommand | S76 |
| server/runtime.md | V3 no `healthcheck` subcommand | S54 |
| operations/deployment.md | V5 no `HEALTHCHECK` or compose healthcheck | S54 |
| operations/deployment.md | V6 pointer to server/runtime.md V3 (not a separate gap) | S54 |
| operations/deployment.md | V7 no CUDA image variant | S62 |
| operations/deployment.md | V8 no GPU device reservation | S62 |
| operations/backup-restore.md | V1 reliability targets not continuously measured | S56 |
| operations/backup-restore.md | V2 availability target has no measurement tooling | S56 |
| operations/backup-restore.md | V3 `synchronous=NORMAL` vs the loss bound | S57 |
| operations/reverse-proxy.md | V1 no proxy or rate limiting shipped | S59 |
| operations/reverse-proxy.md | V2 `server.trusted_proxies` does not exist | S58 |
| operations/benchmarks.md | V1 no `crash-recovery` scenario | S56 |
| operations/benchmarks.md | V2 no power-loss testing | S57 |
| operations/benchmarks.md | V3 `crash-recovery` not in the nightly pass | S56 |
| operations/host-setup.md | V1 50-camera target unmeasured | S62 |
| operations/host-setup.md | V2 NVDEC does not exist | S62 |
| operations/host-setup.md | V3 NVDEC concurrency limit unverified | S62 |
| operations/host-setup.md | V4 no disk-free alerting example ships | S59 |
| operations/camera-compatibility.md | V1 no ONVIF client | S74 |
| operations/camera-compatibility.md | V2 no `falcon camera-test` | S76 |
| operations/camera-compatibility.md | V3 report schema unimplemented | S76 |
| operations/camera-compatibility.md | V4 the table is empty | S76 |
| operations/camera-compatibility.md | V5 consistency rules unautomated | S76 |
| cameras/tested.md | V1 no verified entries | S76 |

**Note on configuration.md V5** (the one deliberately multi-slice row):
it is an umbrella deviation ("every key consumed or deleted") whose
constituent keys are each made live (or deleted) by the slice that owns the
consuming feature, as itemized in the table row. configuration.md's V5
entry itemizes every unconsumed key; strike each key from that entry as its
owning slice lands, and delete the entry when the list is empty.

V5 was fully discharged once and then **reinstated** under the same number
when the Phase 7–9 design expansion introduced a fresh crop of documented
but unconsumed keys. Reusing the number is correct here and not a violation
of the never-reuse rule: the rule exists so a retired ID never silently
comes to mean something else, and this is the same umbrella with the same
semantics — "every documented key is consumed or deleted" — refilled with
new contents. Its history is recorded in the doc's own entry.

**Note on core/observability.md V4** — the second deliberate multi-slice
row, for the same structural reason. The metrics catalog is normative (a
metric not in the table does not ship), so a single deviation covers three
independent metric families landing in three different slices: the auth
rows in S58, the decode rows in S62, and the audio rows in S68. Strike each
family from the entry as its slice lands and delete the entry when the list
is empty.

**Note on operations/deployment.md V6** — not a third umbrella but its
inverse: a single gap that two documents can see. The missing `falcon
healthcheck` subcommand is owned and registered by server/runtime.md V3,
which owns `cli.rs`; deployment.md V6 exists only to name it as the blocker
for deployment.md V5. Both are discharged by S54, and the coverage table
lists both so that neither document's register appears incomplete.
