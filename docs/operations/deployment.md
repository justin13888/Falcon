# Deployment and build

**Owns:** `deploy/Dockerfile`, `deploy/compose.yaml`, `deploy/dex.yaml`, `deploy/prometheus.yaml`, `deploy/otel-collector.yaml`, root `Cargo.toml` (workspace deps/lints/profiles), `rust-toolchain.toml`, `.cargo/config.toml`
**Related:** [configuration](../configuration.md), [server/runtime](../server/runtime.md), [core/observability](../core/observability.md), [api/auth](../api/auth.md), [api/http](../api/http.md)

## Purpose

Everything between `git clone` and a running container: the workspace
build contract (toolchain, lints, profiles, shared dependency versions),
the container image, and the local compose stack used for development and
integration testing.

## Design

### Toolchain

The workspace builds on **stable Rust, pinned to the `rust-version` in
the manifest** — currently `1.85` (`Cargo.toml:17`), edition 2024
(`Cargo.toml:16`), resolver 3 (`Cargo.toml:12`). `rust-toolchain.toml`
pins the same stable version so local builds, CI, and the Dockerfile
(`ARG RUST_VERSION=1.85`, `deploy/Dockerfile:4`) compile with one
compiler. See V1 — today the toolchain file says `nightly`.
`.cargo/config.toml` sets `net.git-fetch-with-cli = true`
(`.cargo/config.toml:1`) so cargo uses the system git (credentials,
proxies) for fetches.

### Workspace lints (`Cargo.toml:114-137`)

| Lint | Level |
|---|---|
| `unsafe_code` | **forbid** |
| `unused_must_use` | deny |
| `missing_debug_implementations`, `unreachable_pub` | warn |
| clippy `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `dbg_macro`, `print_stdout`, `print_stderr`, `mem_forget`, `mod_module_files`, `empty_loop`, `indexing_slicing` | warn |
| clippy `result_large_err` | allow (figment errors are intrinsically large, `Cargo.toml:137`) |

Pedantic/nursery groups are deliberately excluded (`Cargo.toml:121-124`).
Test modules opt out locally with `#![allow(clippy::unwrap_used, …)]`
([operations/testing](testing.md)).

### Profiles (`Cargo.toml:139-155`)

| Profile | Settings |
|---|---|
| `release` | `lto = "thin"`, `codegen-units = 1`, `panic = "abort"`, `strip = "symbols"`, `opt-level = 3` |
| `dev` | `opt-level = 0`, incremental |
| `test` | `opt-level = 1` |

`panic = "abort"` is deliberate: it pairs with the fail-fast/restart-whole
philosophy ([architecture](../architecture.md) D5) and shrinks the binary.
Note `tracing` is compiled with `release_max_level_debug`
(`Cargo.toml:47`): `trace!` sites vanish from release binaries.

### Key shared dependency versions (`Cargo.toml:22-103`)

| Area | Pins |
|---|---|
| Runtime | `tokio 1` (full), `futures 0.3` |
| HTTP/API | `axum 0.8`, `tower-http 0.6` (cors/timeout/trace/compression/fs), `async-graphql 7`, `jsonwebtoken 9`, `openidconnect 4` |
| Persistence | `sqlx 0.8` (runtime-tokio, sqlite), `opendal 0.50` (s3/fs/memory) |
| ML/video | `ort 2.0.0-rc.10` (load-dynamic, ndarray), `retina 0.4`, `h264-reader 0.7`, `image 0.25` |
| Crypto | `chacha20poly1305 0.10`, `hkdf 0.12`, `sha2 0.10`, `zeroize 1` |
| Config/CLI | `figment 0.10`, `validator 0.18`, `clap 4` |
| Observability | `tracing-opentelemetry 0.27`, `opentelemetry* 0.26`, `metrics-exporter-prometheus 0.16` |

### Container image (`deploy/Dockerfile`)

Four stages, cargo-chef for dependency-layer caching:

| Stage | Base | Does |
|---|---|---|
| 1 `planner` | `lukemathwalker/cargo-chef:latest-rust-1.85` | `cargo chef prepare` → `recipe.json` |
| 2 `cacher` | same | `cargo chef cook --release` (deps only; cached while the recipe is stable) |
| 3 `builder` | `rust:1.85-bookworm-slim` | copies target + cargo home from cacher, `cargo build --release --bin falcon` |
| 4 `runtime` | `gcr.io/distroless/cc-debian12` | binary at `/usr/local/bin/falcon` |

Runtime stage contract: `WORKDIR /app`, `USER 65532:65532` (distroless
nonroot), `EXPOSE 3000`, `ENTRYPOINT ["/usr/local/bin/falcon"]`,
`CMD ["serve"]`, `ENV FALCON_CONFIG=/etc/falcon/config.toml`. The `cc`
distroless variant is required for the `libgcc` that `ort` and `chrono`
need (Dockerfile stage-4 comment). Database migrations are embedded in
the binary at compile time (`sqlx::migrate!`,
`falcon-db/src/pool.rs:53-54`) — the image needs no migration files (V4)
— and models are vendored under `/app/models` when CI produces them
(commented `COPY`).

**Log filtering is config, not environment:** the filter comes solely from
`observability.log_filter` (default `"info,falcon=debug"`); `RUST_LOG` is
never read — `EnvFilter::try_new(config)` is used, not `from_env`
(`falcon-core/src/observability.rs:66`, `:111-116`;
[core/observability](../core/observability.md)). The image therefore sets
no `RUST_LOG` (V3).

### Compose stack (`deploy/compose.yaml`)

A dev/integration stack, not a production reference (D2):

| Service | Image | Ports | Purpose |
|---|---|---|---|
| `falcon` | built from `deploy/Dockerfile` | 3000 | the server; config bind-mounted from `deploy/falcon.example.toml` to `/etc/falcon/config.toml` (ro), data on the `falcon-data` volume |
| `mediamtx` | `bluenviron/mediamtx:latest` | 8554 (RTSP), 1935 (RTMP), 8888 (HLS) | RTSP source to point cameras/ffmpeg at |
| `dex` | `dexidp/dex:v2.40.0` | 5556 | OIDC provider |
| `prometheus` | `prom/prometheus:latest` | 9090 | scrapes falcon `/metrics` |
| `otel-collector` | `otel/opentelemetry-collector-contrib:latest` | 4317 (gRPC), 4318 (HTTP) | OTLP sink |

`FALCON_MASTER_KEY` is **required** — compose refuses to start without it
(`${FALCON_MASTER_KEY:?…}`, `deploy/compose.yaml:22`); generate one with
`falcon generate-key` ([server/runtime](../server/runtime.md)).

### Auxiliary configs

- **dex** (`deploy/dex.yaml`): issuer `http://dex:5556/dex`, in-memory
  storage, static password `admin@falcon.local` / `admin`. Target client
  setup: Falcon is a pure resource server ([api/auth](../api/auth.md) D1),
  so the example static client `falcon-web` (public) is configured for
  **device flow or an SPA redirect to a documented client app** — never a
  redirect into Falcon itself — with a comment in the file saying exactly
  that. See V2.
- **prometheus** (`deploy/prometheus.yaml`): global `scrape_interval:
  15s`, one job `falcon`, target `falcon:3000`, `metrics_path: /metrics`
  (unauthenticated by design, [api/http](../api/http.md) A2).
- **otel-collector** (`deploy/otel-collector.yaml`): OTLP gRPC + HTTP
  receivers, `debug` exporter (verbosity detailed), traces and metrics
  pipelines. Falcon only exports traces over OTLP (metrics go out via the
  Prometheus endpoint), so the metrics pipeline is headroom, not load.

## Decisions

- **D1 — cargo-chef + distroless.** Dependency compilation is the
  dominant build cost; chef isolates it into a layer that survives source
  changes. Distroless `cc` gives a shell-less, package-manager-less
  runtime with the one C library the binary needs, running nonroot.
  Rejected: alpine/musl (ONNX Runtime and `ort` load-dynamic are
  glibc-oriented), full debian runtime (attack surface).
- **D2 — Compose is a dev stack.** In-memory dex, static passwords, debug
  OTLP exporter, `latest` tags for infra images: all acceptable because
  this stack exists to exercise integration paths locally, not to be
  copied to production. Production guidance is config + orchestrator
  restart policy ([configuration](../configuration.md) A3).
- **D3 — Stable toolchain, single pin.** `rust-version` (manifest),
  `rust-toolchain.toml`, and the Dockerfile `RUST_VERSION` must name the
  same stable release, bumped together in one PR. No nightly features are
  used anywhere in the workspace. Rejected: nightly channel (unpinned
  nightly makes builds time-dependent and contradicts the Dockerfile).
- **D4 — Strict lint wall at the workspace root.** Every crate inherits
  `[workspace.lints]` via `[lints] workspace = true`; `unsafe_code` is
  forbidden outright, panicking constructs warn so they surface in review.

## Assumptions

- **A1** — Deployment target is linux/amd64 glibc; a persistent volume
  backs `/app/data` (SQLite + filesystem segments).
- **A2** — The orchestrator restarts exited containers
  ([architecture](../architecture.md) D5) and delivers SIGTERM on stop
  ([server/runtime](../server/runtime.md)).
- **A3** — Secrets (`FALCON_MASTER_KEY`, S3 keys, camera passwords) enter
  via container environment, never baked into image or config file
  ([configuration](../configuration.md) D5).

## Current deviations

- **V1** — `rust-toolchain.toml` pins bare, undated **`nightly`**
  (`rust-toolchain.toml:2`) while the Dockerfile builds stable 1.85
  (`deploy/Dockerfile:4`) and the manifest declares `rust-version = "1.85"`
  (`Cargo.toml:17`): local and container builds use different compilers
  and drift daily. Target: `channel = "1.85"` per D3.
- **V2** — `deploy/dex.yaml` registers redirect URI
  `http://localhost:3000/oidc/callback` (`deploy/dex.yaml:18`) — a route
  that does not exist and never will ([api/auth](../api/auth.md) D1; the
  route table in [api/http](../api/http.md) has no `/oidc/*`). Target per
  the design above: device-flow/SPA client example plus an explanatory
  comment.
- **V3** — Dead `RUST_LOG`: set in the image (`deploy/Dockerfile`
  runtime-stage `ENV`) and in compose (`deploy/compose.yaml:20`) but the
  application never reads it (verified:
  `falcon-core/src/observability.rs:111-116` builds the filter from
  config only). Misleads operators debugging log verbosity. Target:
  remove both and document `observability.log_filter` /
  `FALCON_OBSERVABILITY__LOG_FILTER` instead.
- **V4** — The image copies `falcon-db/migrations` to `/app/migrations`
  (`deploy/Dockerfile` runtime stage) but migrations are compile-time
  embedded (`falcon-db/src/pool.rs:53-54`); the directory is dead weight.
  Target: drop the `COPY`.
