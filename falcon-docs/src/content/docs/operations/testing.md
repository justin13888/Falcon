---
title: "Testing"
status: draft
---

**Owns:** `testkit/src/*.rs`, `falcon-api/tests/*.rs`, `falcon-server/tests/*.rs`, `falcon-stream/tests/*.rs`, `falcon-stream/src/test_helpers.rs` + workspace testing conventions
**Related:** [architecture](../architecture.md), [operations/deployment](deployment.md), [core/ids-and-time](../core/ids-and-time.md), [db/repositories](../db/repositories.md), [storage/backends](../storage/backends.md), [api/graphql](../api/graphql.md), [api/auth](../api/auth.md)

## Purpose

How the workspace is tested: the conventions every crate follows (inline
unit tests, mock generation, in-memory infrastructure), the integration
suite in `falcon-api/tests`, and the role of `testkit` as the shared
fixture crate.

## Design

### Conventions

- **Inline unit tests.** Every module carries its tests in a
  `#[cfg(test)] mod tests` block in the same file, with local
  `#![allow(clippy::unwrap_used, clippy::indexing_slicing)]` escapes from
  the workspace lint wall ([operations/deployment](deployment.md) D4).
- **Crate-private helpers** live in a `#[cfg(test)]`-gated
  `test_helpers` module — `falcon-stream/src/test_helpers.rs:1-25` is the
  pattern: `insert_camera(repo, id)` seeds the camera row that
  foreign-key-bearing tests need (`falcon-stream/src/lib.rs:17-18`).
- **Mocks behind a feature.** Every library crate exposes a `mocks` cargo
  feature (`mocks = ["dep:mockall"]`, e.g. `falcon-cv/Cargo.toml`); traits
  are annotated `#[cfg_attr(any(test, feature = "mocks"),
  mockall::automock)]` (e.g. `falcon-core/src/event_bus.rs:136`,
  `falcon-db/src/repositories/audit.rs:14`) and the generated `Mock*`
  types are re-exported from `lib.rs`. Downstream crates consume them via
  dev-dependencies with `features = ["mocks"]`
  (`falcon-api/Cargo.toml` dev-deps). Production builds never compile
  mockall.
- **In-memory SQLite.** `Pool::connect_in_memory_for_tests()`
  (`falcon-db/src/pool.rs:100`) returns a migrated in-memory database;
  every repository/integration test uses it — no test touches disk unless
  it is specifically a filesystem-backend test.
- **In-memory object storage.** `OpendalStorage::memory()`
  (`falcon-storage/src/backend.rs:87`) is the storage backend for tests;
  combined with the in-memory pool, a full record-to-query pipeline runs
  in milliseconds with zero external services.
- **Config tests under `figment::Jail`** so `FALCON_*` env vars never
  leak between tests (`falcon-core/src/config.rs:806-808`).
- **Deterministic time** via `#[tokio::test(start_paused = true)]` for
  sleep-driven logic (`falcon-core/src/clock.rs:59-66`) and the `Clock`
  trait for injecting test clocks
  ([core/ids-and-time](../core/ids-and-time.md)).
- **Workspace test dependencies** (`Cargo.toml:101-107`): `mockall 0.13`,
  `criterion 0.7`, `proptest 1`, `tempfile 3`, `wiremock 0.6`,
  `assert_matches 1`.

### Integration tests (`falcon-api/tests/`)

The primary integration suite; it exercises the API crate against real
(in-memory) infrastructure rather than mocks. (`falcon-server/tests/`
adds the out-of-process boot smoke tests — see below.)

| File | Test | Covers |
|---|---|---|
| `schema.rs` | `me_returns_dev_user_under_noauth` | dev-admin injection surfaces through `me` |
| | `add_camera_and_query_it_back` | `addCamera` mutation → `cameras` query round-trip |
| | `live_stream_returns_url_for_camera` | `liveStream` URL materialization from `public_origin` |
| | `health_live_returns_200` | router-level probe via `tower::ServiceExt::oneshot` |
| | `unknown_camera_returns_null` | nullable lookup, no error |
| `end_to_end.rs` | `synthetic_camera_records_then_graphql_observes_segments` | the recording dataflow end-to-end: `SyntheticCameraIngest` → `Recorder` → memory storage + segment rows → GraphQL `cameras`/`recordings`/`segments`/`liveStream` observe them |
| | `face_enrollment_via_graphql_is_matchable_without_restart` | `enrollFace` / `deleteFaceIdentity` refresh the `GraphQLContext` matcher handle, so enrollment changes match (and stop matching) with no restart |
| | `supervised_camera_feeds_scheduler_and_persists_detections` | the analysis path end-to-end: supervised chain → keyframe tee → `KeyframeBroadcaster` → `DetectionScheduler` → detection rows |
| | `detection_subscription_id_matches_row_and_acknowledges` | the `detectionEvents` subscription delivers the persisted row's id, usable with `acknowledgeDetection` |
| `pagination.rs` | `cameras_defaults_to_50_and_clamps_to_500`, `cameras_offset_pages_the_result`, `segments_paginate_by_recording`, `system_health_defaults_to_50_not_the_old_fixed_32` | the pinned pagination policy (default 50, clamp 500, offset paging) across list fields |
| `host.rs` | `ready_is_200_with_live_dependencies`, `ready_is_503_when_storage_is_unavailable`, `ready_is_503_when_the_database_is_unavailable`, `ready_requires_an_owned_camera_when_cameras_are_expected`, the CORS cases | `/readyz` dependency checks (database, storage, store identity, camera ownership; never disk) and the `server.cors_allow_origins` exact-origin allowlist, over a real ephemeral-port server. `/livez` heartbeat staleness and `/startupz` steps are unit-tested in `falcon-api/src/host/probes/tests.rs` |
| `auth.rs` | `viewer_role_is_forbidden_on_every_admin_gated_field`, `viewer_role_can_read_non_admin_fields`, `missing_user_is_unauthenticated_on_require_user_fields`, `missing_user_is_unauthenticated_on_admin_gated_fields`, `anonymous_http_request_is_401_before_schema_execution`, `malformed_authorization_header_is_401` | authorization negatives: `FORBIDDEN` on all six admin-gated fields, `UNAUTHENTICATED` without a user, and the pre-execution HTTP 401 |
| `oidc.rs` | discovery + RSA/EC round-trips, aud/iss/exp/skew/kid rejection, JWKS cache + refetch, discovery-failure, key rotation | `OidcVerifier` against a `wiremock`-served issuer (`testkit::MockIssuer` + a bespoke `wiremock` server for rotation) |

`schema.rs` / `end_to_end.rs` build the schema with `User::dev_admin()` as
schema-level data and `dev_noauth: true`; the authenticated JWT path is
exercised separately in `oidc.rs`, and the denied paths in `auth.rs`.

### Boot smoke tests (`falcon-server/tests/`)

`smoke.rs` spawns the compiled `falcon` binary (`CARGO_BIN_EXE_falcon`)
with a `testkit::ConfigBuilder`-generated TOML config (in-memory storage,
temp-file SQLite, auth on against a `testkit::MockIssuer`), polls
`/livez` until it answers `200`, asserts `/startupz` and `/readyz` on the
ops listener, then sends SIGTERM and asserts a clean exit
(`server_boots_serves_livez_and_shuts_down`). A second
variant (`metrics_are_served_only_on_the_ops_bind`) boots with an
explicit `server.ops_bind` and asserts `/metrics` exists only on the ops listener.
Reaching a binary crate's wiring this way — out of process
over its HTTP surface — needs no `pub`/lib-target changes to
`falcon-server`. Auth is on because the default (`dev-noauth`-less) build
refuses to start with auth disabled; the probes are unauthenticated.

`example_config.rs` is a drift guard: it runs the binary's
`config-validate` against `deploy/falcon.example.toml` (the file the
compose stack mounts verbatim), so a key that drifts from `FalconConfig`
fails CI instead of an operator's boot.

### Failover

`falcon-server/tests/failover.rs` (adr/0075) runs two servers on one
PostgreSQL database and one store, and kills one: the other takes its
cameras within the lease, the gap in their footage is bounded, nothing is
recorded twice, and the timeline plays across it. Asked to stop instead, a
server stores all it recorded and hands its cameras over at once. Until
then a clip from either server holds the footage still in one's spool. It
uses the suite's
PostgreSQL server through `testkit::PostgresDatabase`.

### Live latency

`falcon-server/tests/live_latency.rs` (`mise run e2e:live`, adr/0068)
measures live view from camera to screen, the bar LL-HLS is on by default
for. It is `#[ignore]`d in `mise run test`, since it needs node and a
browser, and runs on every release pull request.

- The camera is `testkit::RtspCamera` over loopback. It films a clock: each
  640x368 frame is a barcode of the millisecond it was drawn at, encoded as
  H.264 in real time (25 fps, 2 s GOP).
- The server is the `falcon` binary with a camera's default settings and
  auth on.
- `falcon-server/ui/e2e/live-latency.mjs` signs in and plays the stream with
  the ops UI's own `src/lib/live.ts` in headless Chromium. It reads the
  barcode off each displayed frame for 20 s, after 5 s to settle.
- It fails when the 95th percentile exceeds 2 s, for either stream.

It covers muxing, delivery, player buffering and decoding. A real camera adds
its own encoding and network delay.

### `testkit`: the shared fixture crate

`testkit` is the designated home for fixtures needed by **more than one**
crate, consumed only as a dev-dependency (`testkit = { workspace =
true }`); production code must not depend on it
(`testkit/src/lib.rs:3-4`). Target contents:

| Fixture | Serves |
|---|---|
| `TestClock` — manual-advance `Clock` impl (`now()` from an atomic, `advance(dur)` wakes pending `sleep`s) | every debounce/backoff/retention test; already referenced by name in `falcon-core/src/clock.rs:4` (V2) |
| Config builders — `FalconConfig` presets (in-memory storage, one synthetic camera, auth off) | wiring/server tests without TOML files |
| Camera/frame fixtures — synthetic H.264 Annex-B access units with controlled keyframe cadence | recorder, muxer, keyframe-tee, decoder tests |
| Infra bundle — one helper returning migrated in-memory `Repositories` + memory `Storage` + `BroadcastEventBus` | collapses the copy-pasted preamble in `falcon-api/tests/*` |
| `RtspCamera` — an RTSP server over loopback playing one H.264 stream | the live-latency test; ingest without a media server |
| JWT/JWKS fixtures — RSA + EC (P-256) test keypairs, a JWKS document publishing both, RS256/ES256 signed-token builders, and a wiremock-based issuer serving discovery + JWKS (with a JWKS-fetch counter) | `OidcVerifier` tests in `falcon-api/tests/oidc.rs` and the `falcon-server` boot smoke test |

### Examples

Each library crate carries runnable examples under `examples/`, which
CLAUDE.md requires for each new feature group. They are not a second test
suite -- they are executable documentation for behaviour that is
counter-intuitive on first contact, and they compile under `cargo clippy
--workspace --all-targets` like everything else, so they cannot rot
silently.

| Example | Demonstrates |
|---|---|
| `falcon-core/examples/event_bus.rs` | fan-out; publishing with no subscribers; a slow subscriber losing events and being told, rather than blocking the producer |
| `falcon-storage/examples/encrypted_segments.rs` | the decorator stack; that bytes at rest are not the bytes written; that ciphertext is bound to its storage key, so a relocated object fails authentication |
| `falcon-stream/examples/fmp4_segment.rs` | init and media segments from the hand-written muxer; that nothing is transcoded. Writes files `ffprobe` reads as `h264 / avc1` |
| `falcon-live/examples/live_stream.rs` | live view from memory: a playlist growing by parts, and a blocking reload answered the moment its part is cut |
| `falcon-cv/examples/model_gating.rs` | why a fresh install detects nothing: missing model warns and degrades, mismatched hash aborts |

The selection criterion is "a first-time operator would otherwise be
surprised by this", not API coverage.

## Decisions

- **D1 — Mocks generated at the trait, gated by a feature.** `automock`
  at the definition site keeps mocks in lockstep with trait changes and
  costs production builds nothing; a `mocks` feature (not `cfg(test)`
  alone) lets *downstream* crates use them cross-crate. Rejected: a
  separate hand-written mocks crate (drift) and trait-object test doubles
  per test (boilerplate).
- **D2 — In-memory infrastructure over containers.** SQLite `:memory:` +
  opendal memory + the in-process bus make the full pipeline testable with
  no docker daemon, keeping CI trivial. The
  compose stack ([operations/deployment](deployment.md)) covers the
  cases that genuinely need real services (RTSP, OIDC, scraping).
  Rejected: testcontainers as the default substrate.
- **D3 — One shared fixture crate, dev-only.** Cross-crate fixtures live
  in `testkit` rather than being duplicated per crate or exported from
  production crates under a feature. It may depend on every crate
  (dev-only leaf, [architecture](../architecture.md) crate table);
  nothing production depends on it.

## Assumptions

- **A0** — The pre-handoff gate is `mise run check`, and it covers **both**
  language planes: the cargo gates — including the feature-union compile — plus
  the ops UI's
  typecheck, vitest run, and committed-bundle drift guard
  ([deployment](deployment.md) "Task interface"). It is the whole of CI's
  `check` and `ui` jobs. The other two are separate on purpose: `features`
  is `mise run features:check`, held out of the gate because the powerset is
  slow, and `container` needs a Docker daemon a developer machine cannot be
  assumed to have, so it exists only in CI. The frontend's own tests live with its source under
  `falcon-server/ui/src/**/*.test.ts` and run on Node, not through nextest,
  so A1 below scopes to the Rust suite.
- **A1** — Tests run under `cargo nextest` (`mise run test`), which gives
  **each test its own process**. Nothing may rely on shared process state,
  on `static`/`thread_local` residue from another test, or on test
  ordering; per-process isolation is what makes that guarantee real rather
  than aspirational, and a flake is never masked with a retry. `cargo test`
  still works and is the fallback when nextest is unavailable, but it
  shares one process per test binary, so it is a weaker gate — a test that
  passes only under `cargo test` is a bug in the test. No test assumes
  network access except through wiremock-served localhost endpoints.
- **A2** — Time-sensitive tests use paused Tokio time or a test clock —
  never real sleeps calibrated by wall-clock margins.

## Current deviations

None.
