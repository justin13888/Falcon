# Testing

**Owns:** `testkit/src/lib.rs`, `falcon-api/tests/*.rs`, `falcon-stream/src/test_helpers.rs` + workspace testing conventions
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
  (`falcon-db/src/pool.rs:70`) returns a migrated in-memory database;
  every repository/integration test uses it — no test touches disk unless
  it is specifically a filesystem-backend test.
- **In-memory object storage.** `OpendalStorage::memory()`
  (`falcon-storage/src/backend.rs:46`) is the storage backend for tests;
  combined with the in-memory pool, a full record-to-query pipeline runs
  in milliseconds with zero external services.
- **Config tests under `figment::Jail`** so `FALCON_*` env vars never
  leak between tests (`falcon-core/src/config.rs:527-530`).
- **Deterministic time** via `#[tokio::test(start_paused = true)]` for
  sleep-driven logic (`falcon-core/src/clock.rs:59-66`) and the `Clock`
  trait for injecting test clocks
  ([core/ids-and-time](../core/ids-and-time.md)).
- **Workspace test dependencies** (`Cargo.toml:97-103`): `mockall 0.13`,
  `proptest 1`, `tempfile 3`, `wiremock 0.6`, `assert_matches 1`,
  `tokio-test 0.4`.

### Integration tests (`falcon-api/tests/`)

The only `tests/` directory in the workspace; it exercises the API crate
against real (in-memory) infrastructure rather than mocks.

| File | Test | Covers |
|---|---|---|
| `schema.rs` | `me_returns_dev_user_under_noauth` | dev-admin injection surfaces through `me` (`falcon-api/tests/schema.rs:39-50`) |
| | `add_camera_and_query_it_back` | `addCamera` mutation → `cameras` query round-trip (`schema.rs:52-85`) |
| | `live_stream_returns_url_for_camera` | `liveStream` URL materialization from `public_origin` (`schema.rs:87-118`) |
| | `health_live_returns_200` | router-level probe via `tower::ServiceExt::oneshot` (`schema.rs:120-138`) |
| | `unknown_camera_returns_null` | nullable lookup, no error (`schema.rs:140-152`) |
| `end_to_end.rs` | `synthetic_camera_records_then_graphql_observes_segments` | the recording dataflow end-to-end: `SyntheticCameraIngest` → `Recorder` → memory storage + segment rows → GraphQL `cameras`/`recordings`/`segments`/`liveStream` observe them (`falcon-api/tests/end_to_end.rs:23-149`) |
| | `face_enrollment_via_graphql_persists_to_db` | `enrollFace` mutation → `CosineFaceMatcher.refresh()` sees the embedding and matches at similarity ≈ 1.0 (`end_to_end.rs:151-197`) |

Both files build the schema with `User::dev_admin()` as schema-level data
and `dev_noauth: true` — the authenticated path is never exercised (V4).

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
| JWT/JWKS fixtures — an RSA test keypair, a JWKS document, signed-token builders, a wiremock-based issuer serving discovery + JWKS | `OidcVerifier` tests, which today don't exist (V3/V4) |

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

- **V1** — `testkit` is an empty crate: `src/lib.rs` is a 4-line doc
  comment (`testkit/src/lib.rs:1-4`) despite a fully-populated dependency
  manifest (`testkit/Cargo.toml:13-30`), and **no crate consumes it** —
  the workspace declares the path dep (`Cargo.toml:112`) but no member
  lists it in dev-dependencies. Target: populate per the fixture table
  ([architecture](../architecture.md) V3).
- **V2** — `falcon-core/src/clock.rs:4` documents "Tests use
  `testkit::TestClock`", which does not exist; nothing in the workspace
  provides a deterministic `Clock` beyond `MockClock`. Discharged by V1's
  `TestClock`.
- **V3** — `falcon-server` has no tests at all (no `tests/` directory, no
  inline tests), yet declares dev-dependencies `reqwest`, `wiremock`,
  `tempfile`, `assert_matches` (`falcon-server/Cargo.toml`
  dev-dependencies) — all unused. Target: wiring smoke tests (boot
  against in-memory config, probe `/health/live`, shut down) using the
  testkit bundle.
- **V4** — Auth is untested: `wiremock` is also an unused dev-dependency
  in `falcon-api` (`falcon-api/Cargo.toml`; no `.rs` file references it),
  so `OidcVerifier` — discovery, JWKS caching, kid/audience/issuer
  rejection — has zero coverage and every integration test runs
  `dev_noauth`. Target: JWT/JWKS fixtures per the testkit table.
- **V5** — `proptest` is an unused dev-dependency of `falcon-storage`
  (`falcon-storage/Cargo.toml:43`; no property tests exist). Target: use
  it (key/roundtrip properties) or drop it.
