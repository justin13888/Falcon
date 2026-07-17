# Deployment and build

**Owns:** `deploy/Dockerfile`, `deploy/compose.yaml`, `deploy/dex.yaml`, `deploy/prometheus.yaml`, `deploy/otel-collector.yaml`, root `Cargo.toml` (workspace deps/lints/profiles), `rust-toolchain.toml`, `.cargo/config.toml`, `.github/workflows/ci.yml`
**Related:** [configuration](../configuration.md), [server/runtime](../server/runtime.md), [core/observability](../core/observability.md), [api/auth](../api/auth.md), [api/http](../api/http.md)

## Purpose

Everything between `git clone` and a running container: the workspace
build contract (toolchain, lints, profiles, shared dependency versions),
the container image, and the local compose stack used for development and
integration testing.

## Design

### Toolchain

The workspace builds on **stable Rust, pinned to the `rust-version` in
the manifest** — currently `1.90` (`Cargo.toml:17`), edition 2024
(`Cargo.toml:16`), resolver 3 (`Cargo.toml:12`). `rust-toolchain.toml`
pins the same stable version so local builds, CI, and the Dockerfile
(`ARG RUST_VERSION=1.90`, `deploy/Dockerfile:4`) compile with one
compiler. The pin is `1.90`, not the historical `1.85`: edition-2024
let-chains (e.g. `falcon-server/src/wiring.rs` `resolve_public_origin`)
stabilized in 1.88, and a transitive dependency (`wide` / `safe_arch`)
requires rustc ≥ 1.89, so 1.90 is the lowest current stable that
compiles the workspace — bump all three pins together (D3).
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
| 1 `planner` | `lukemathwalker/cargo-chef:latest-rust-1.90` | `cargo chef prepare` → `recipe.json` |
| 2 `cacher` | same | `cargo chef cook --release` (deps only; cached while the recipe is stable) |
| 3 `builder` | `rust:1.90-bookworm-slim` | copies target + cargo home from cacher, `cargo build --release --bin falcon` |
| 4 `runtime` | `gcr.io/distroless/cc-debian12` | binary at `/usr/local/bin/falcon` |

Runtime stage contract: `WORKDIR /app`, `USER 65532:65532` (distroless
nonroot), `EXPOSE 3000`, `ENTRYPOINT ["/usr/local/bin/falcon"]`,
`CMD ["serve"]`, `ENV FALCON_CONFIG=/etc/falcon/config.toml`. The `cc`
distroless variant is required for the `libgcc` that `ort` and `chrono`
need (Dockerfile stage-4 comment). Database migrations are embedded in
the binary at compile time (`sqlx::migrate!`,
`falcon-db/src/pool.rs:53-54`) — the image copies no migration files — and
models are vendored under `/app/models` when CI produces them (commented
`COPY`).

**Log filtering is config, not environment:** the filter comes solely from
`observability.log_filter` (default `"info,falcon=debug"`); `RUST_LOG` is
never read — `EnvFilter::try_new(config)` is used, not `from_env`
(`falcon-core/src/observability.rs:66`, `:111-116`;
[core/observability](../core/observability.md)). The image therefore sets
no `RUST_LOG`; verbosity is overridden per-environment via
`FALCON_OBSERVABILITY__LOG_FILTER`.

### Compose stack (`deploy/compose.yaml`)

A dev/integration stack, not a production reference (D2):

| Service | Image | Ports | Purpose |
|---|---|---|---|
| `falcon` | built from `deploy/Dockerfile` | 3000 | the server; config bind-mounted from `deploy/falcon.example.toml` to `/etc/falcon/config.toml` (ro), data on the `falcon-data` volume; auth pointed at dex via `FALCON_AUTH__ISSUER`/`FALCON_AUTH__AUDIENCE` env overrides (the release image has no `dev-noauth`, so auth must be on); `restart: unless-stopped` because OIDC discovery runs eagerly at boot and may race dex's startup |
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
  that.
- **prometheus** (`deploy/prometheus.yaml`): global `scrape_interval:
  15s`, one job `falcon`, target `falcon:3000`, `metrics_path: /metrics`
  (unauthenticated by design, [api/http](../api/http.md) A2).
- **otel-collector** (`deploy/otel-collector.yaml`): OTLP gRPC + HTTP
  receivers, `debug` exporter (verbosity detailed), traces and metrics
  pipelines. Falcon only exports traces over OTLP (metrics go out via the
  Prometheus endpoint), so the metrics pipeline is headroom, not load.
- **mosquitto** (compose profile `mqtt`, port 1883, anonymous — dev only):
  broker for manually verifying the MQTT publisher and Home Assistant
  discovery ([../server/mqtt.md](../server/mqtt.md) D4). Start with
  `docker compose --profile mqtt up`.

### Continuous integration (`.github/workflows/ci.yml`)

One job on `ubuntu-latest` for pushes to `master` and pull requests:
`cargo fmt --all --check`, `cargo clippy --workspace --all-targets`
(**without** `-D warnings` — the workspace deliberately keeps hygiene lints
at `warn`, root `Cargo.toml [workspace.lints]`; clippy's deny-by-default
correctness lints still fail the build), then `cargo test --workspace`.
The toolchain comes from `rust-toolchain.toml`; `nasm` is installed for the
openh264 source build; `Swatinem/rust-cache` caches the target dir.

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

None.
