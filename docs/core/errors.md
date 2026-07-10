# Errors

**Owns:** `falcon-core/src/error.rs` + workspace error-taxonomy conventions
**Related:** [configuration](../configuration.md), [core/observability](observability.md), [core/shutdown](shutdown.md), [storage/interface](../storage/interface.md), [db/repositories](../db/repositories.md), [stream/ingest](../stream/ingest.md), [cv/pipeline](../cv/pipeline.md), [api/http](../api/http.md)

## Purpose

Two things: the error types `falcon-core` itself raises (config loading,
observability init), and the workspace-wide conventions every crate's
error taxonomy follows. Per-crate error enums are specified in their owning
docs; this document fixes the shape they all share.

## Design

### `falcon-core` error types

`falcon-core/src/error.rs` defines exactly two enums, both `thiserror`:

**`ConfigError`** (`falcon-core/src/error.rs:10-27`) — raised by
`FalconConfig::load`:

| Variant | Message | Raised when |
|---|---|---|
| `Read { path, source: io::Error }` | `failed to read configuration file {path}: {source}` | `--config` path does not exist (`falcon-core/src/config.rs:58`) |
| `Parse(figment::Error)` | `failed to parse configuration: {0}` | figment extraction fails (bad TOML, unknown key, bad duration) |
| `Validation(validator::ValidationErrors)` | `configuration validation failed: {0}` | a `validator` rule fails, including per-camera checks (`falcon-core/src/config.rs:79`) |

**`ObservabilityError`** (`falcon-core/src/error.rs:31-44`) — raised by
`init` / `init_minimal`:

| Variant | Message |
|---|---|
| `InvalidFilter { filter, source }` | `invalid log/trace filter {filter:?}: {source}` |
| `Otlp(String)` | `failed to install otlp exporter: {0}` |
| `Prometheus(String)` | `failed to install prometheus exporter: {0}` |
| `Subscriber(String)` | `failed to install global subscriber: {0}` |

Shutdown coordination has **no** error type: it reports via logs and the
pending-task count ([core/shutdown](shutdown.md) D4).

### Workspace error-taxonomy conventions

- **C1 — `thiserror` in every library crate.** Errors are enums with
  `#[derive(thiserror::Error)]`, structured fields, and `#[source]`
  chaining. No `anyhow`/`eyre` in library crates' public signatures; the
  binary crate (`falcon-server`) aggregates with `eyre` at the top level
  (e.g. `falcon-server/src/wiring.rs:38`), where errors terminate in a log
  line and an exit code.
- **C2 — One error enum per crate, named after the crate.** Cross-crate
  propagation uses `#[from]` on the downstream enum (e.g. `StreamError::
  Storage(#[from] StorageError)`, `falcon-stream/src/error.rs:14-18`).
  The roster — each specified in full by its owning doc:

| Enum | Crate | Role (one line) |
|---|---|---|
| `ConfigError`, `ObservabilityError` | `falcon-core` | this document, above |
| `StorageError` | `falcon-storage` | object put/get/delete failures, key validation, budget exhaustion, encryption failures — [storage/interface](../storage/interface.md) |
| `DbError` | `falcon-db` | connect/migrate/query failures, typed not-found/conflict, row-decode errors — [db/repositories](../db/repositories.md) |
| `StreamError` | `falcon-stream` | ingest/mux/record failures, wrapping storage + db errors — [stream/ingest](../stream/ingest.md) |
| `CvError` | `falcon-cv` | model load/integrity, decode, inference failures, wrapping db errors — [cv/pipeline](../cv/pipeline.md) |
| `ApiError` | `falcon-api` | request-scoped errors mapped to HTTP/GraphQL responses (unauthorized/forbidden/not-found/bad-request/internal) — [api/http](../api/http.md) |

- **C3 — Messages are lowercase, contextual, `{source}`-chained.** Every
  variant message names the failing thing (path, key, backend, entity) so
  a log line is actionable without a debugger.
- **C4 — Every variant is constructed.** A variant nothing constructs is
  dead API surface and is deleted (this is why `ShutdownError` and
  `ConfigError::InvalidUrl` were removed).
- **C5 — Lint posture** (root `Cargo.toml:114-137`,
  `[workspace.lints]`): `unsafe_code = "forbid"`; `unwrap_used`,
  `expect_used`, `panic`, `todo`, `unimplemented`, `indexing_slicing` are
  `"warn"` (allowed in `#[cfg(test)]` modules via explicit
  `#[allow]`); `unused_must_use = "deny"` so no `Result` is silently
  dropped; `result_large_err = "allow"` — deliberate, because
  `figment::Error` is intrinsically large and boxing throughout isn't
  worth it (`Cargo.toml:137`).

## Decisions

- **D1 — Structured enums over string errors.** Callers branch on variants
  (retention retries `StorageError::NotFound` differently from backend
  failures); strings can't be matched and drift silently.
- **D2 — Libraries `thiserror`, binary `eyre`.** Library errors are API;
  binary errors are diagnostics. This keeps conversion boilerplate at
  exactly one layer (the composition root) instead of every call site.
- **D3 — No workspace-wide mega-enum.** A shared `FalconError` would make
  `falcon-core` depend on every domain's failure vocabulary, inverting the
  layering ([architecture](../architecture.md) D6). Crates compose errors
  pairwise along real dependency edges only.

## Assumptions

- **A1** — Panics are reserved for programmer errors; release builds abort
  on panic (root `Cargo.toml:142`) and supervision turns unexpected exits
  into process shutdown ([core/shutdown](shutdown.md) D1), so error enums
  never model "impossible" states.
- **A2** — Error messages may reach API clients only through `ApiError`'s
  deliberate mapping; other enums' messages are for logs and may name
  paths/keys freely.

## Current deviations

- **V3** — `falcon-server` previously fabricated `ConfigError::Read` with a
  fake path (`"storage.primary"`) to wrap storage-backend construction
  failures, misusing a file-read variant for a non-file failure. Slice S1
  introduced a wiring-local `WiringError` (`falcon-server/src/wiring.rs`,
  variants `Storage(#[from] StorageError)` and `Database(#[from] DbError)`)
  and storage/db build failures now map into it honestly, so the
  fabrication is gone. Formal discharge of this entry is owned by slice S9;
  authoritative entry in [server/wiring](../server/wiring.md).
