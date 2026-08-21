# Testing

**Owns:** `testkit/src/lib.rs`, `falcon-api/tests/*.rs`, `falcon-server/tests/*.rs`, `falcon-stream/src/test_helpers.rs` + workspace testing conventions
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
adds one out-of-process boot smoke test — see below.)

| File | Test | Covers |
|---|---|---|
| `schema.rs` | `me_returns_dev_user_under_noauth` | dev-admin injection surfaces through `me` (`falcon-api/tests/schema.rs:39-50`) |
| | `add_camera_and_query_it_back` | `addCamera` mutation → `cameras` query round-trip (`schema.rs:52-85`) |
| | `live_stream_returns_url_for_camera` | `liveStream` URL materialization from `public_origin` (`schema.rs:87-118`) |
| | `health_live_returns_200` | router-level probe via `tower::ServiceExt::oneshot` (`schema.rs:120-138`) |
| | `unknown_camera_returns_null` | nullable lookup, no error (`schema.rs:140-152`) |
| `end_to_end.rs` | `synthetic_camera_records_then_graphql_observes_segments` | the recording dataflow end-to-end: `SyntheticCameraIngest` → `Recorder` → memory storage + segment rows → GraphQL `cameras`/`recordings`/`segments`/`liveStream` observe them (`falcon-api/tests/end_to_end.rs:23-149`) |
| | `face_enrollment_via_graphql_persists_to_db` | `enrollFace` mutation → `CosineFaceMatcher.refresh()` sees the embedding and matches at similarity ≈ 1.0 (`end_to_end.rs:151-197`) |
| `oidc.rs` | discovery + RSA/EC round-trips, aud/iss/exp/skew/kid rejection, JWKS cache + refetch, discovery-failure, key rotation | `OidcVerifier` against a `wiremock`-served issuer (`testkit::MockIssuer` + a bespoke `wiremock` server for rotation) |

`schema.rs` / `end_to_end.rs` build the schema with `User::dev_admin()` as
schema-level data and `dev_noauth: true`; the authenticated JWT path is
exercised separately in `oidc.rs`.

### Boot smoke test (`falcon-server/tests/`)

`smoke.rs` spawns the compiled `falcon` binary (`CARGO_BIN_EXE_falcon`)
with a `testkit::ConfigBuilder`-generated TOML config (in-memory storage,
temp-file SQLite, auth on against a `testkit::MockIssuer`), polls
`/health/live` until it answers `200`, then sends SIGTERM and asserts a
clean exit. Reaching a binary crate's wiring this way — out of process
over its HTTP surface — needs no `pub`/lib-target changes to
`falcon-server`. Auth is on because the default (`dev-noauth`-less) build
refuses to start with auth disabled; `/health/live` is unauthenticated.

`example_config.rs` is a drift guard: it runs the binary's
`config-validate` against `deploy/falcon.example.toml` (the file the
compose stack mounts verbatim), so a key that drifts from `FalconConfig`
fails CI instead of an operator's boot.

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
| JWT/JWKS fixtures — RSA + EC (P-256) test keypairs, a JWKS document publishing both, RS256/ES256 signed-token builders, and a wiremock-based issuer serving discovery + JWKS (with a JWKS-fetch counter) | `OidcVerifier` tests in `falcon-api/tests/oidc.rs` and the `falcon-server` boot smoke test |

## Decisions

- **D1 — Mocks generated at the trait, gated by a feature.** `automock`
  at the definition site keeps mocks in lockstep with trait changes and
  costs production builds nothing; a `mocks` feature (not `cfg(test)`
  alone) lets *downstream* crates use them cross-crate. Rejected: a
  separate hand-written mocks crate (drift) and trait-object test doubles
  per test (boilerplate).
- **D2 — In-memory infrastructure over containers.** SQLite `:memory:` +
  opendal memory + the in-process bus make the full pipeline testable in
  a plain `cargo test` with no docker daemon, keeping CI trivial. The
  compose stack ([operations/deployment](deployment.md)) covers the
  cases that genuinely need real services (RTSP, OIDC, scraping).
  Rejected: testcontainers as the default substrate.
- **D3 — One shared fixture crate, dev-only.** Cross-crate fixtures live
  in `testkit` rather than being duplicated per crate or exported from
  production crates under a feature. It may depend on every crate
  (dev-only leaf, [architecture](../architecture.md) crate table);
  nothing production depends on it.

## Assumptions

- **A1** — Tests run single-process under `cargo test`; no test assumes
  network access except through wiremock-served localhost endpoints.
- **A2** — Time-sensitive tests use paused Tokio time or a test clock —
  never real sleeps calibrated by wall-clock margins.

## Current deviations

None.
