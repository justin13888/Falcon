# Falcon

A modern, state-of-the-art, open surveillance system with a high-performance
GraphQL API.

## Why another surveillance system?

Home surveillance software is nothing new. Falcon is built with a focus on
robustness, observability, and a clean GraphQL API that's pleasant to script
against and easy to integrate with custom UIs.

## Features

- [x] **Pluggable architecture**: every external integration (RTSP, ONNX,
  storage backend, OIDC) sits behind a Rust trait. Swapping an
  implementation is a one-line change in `falcon-server/src/wiring.rs`.
- [x] **Modern video processing**: ONNX Runtime-backed pipelines for YOLOv8
  object detection and ArcFace face recognition; both are mockable for tests.
- [x] **Protocol support**: RTSP and HTTP camera streams. The `CameraIngest`
  trait covers both; the production implementation uses
  [`retina`](https://docs.rs/retina).
- [x] **Redundant data streaming**: `RedundantStorage` writes each segment to
  the primary, falls back synchronously within a configurable wall-clock
  budget (default 10 s), and fans out asynchronously to extra replicas.
- [x] **Data encryption at rest**: per-segment XChaCha20-Poly1305 with
  HKDF-derived subkeys; master key loaded from an env var or file vault.
- [x] **Observability**: structured `tracing` with OTLP export
  (`opentelemetry-otlp`) and a Prometheus `/metrics` endpoint exposing
  `falcon_storage_put_total`, `falcon_recorder_segments_total`,
  `falcon_cv_keyframes_processed_total`, and more.
- [x] **OIDC authentication**: JWT verification with JWKS caching against any
  OpenID Connect issuer. `--features dev-noauth` skips it for local work.
- [x] **HLS streaming**: per-camera fMP4 segments + media playlists served
  out of memory + a `SegmentRepo` fallback for short backwards-seeking.

## Architecture

```
RTSP/HTTP camera ──▶ CameraIngest ──▶ Recorder ──▶ Storage (redundant + encrypted)
                          │           │             │
                          ▼           ▼             ▼
                  Keyframe bus    SegmentRepo   HlsAssembler
                          │                         │
                          ▼                         ▼
                  DetectionScheduler         /streams/<cam>/playlist.m3u8
                  (ObjectDetector,
                   FaceDetector,
                   FaceEmbedder,                 ┌─ /graphql ───┐
                   FaceMatcher)  ──▶ EventBus ───┤  axum + GQL  │
                                                 └─ subscriptions ◄┘
```

Workspace crates:

| Crate              | Purpose                                          |
|--------------------|--------------------------------------------------|
| `falcon-core`      | Errors, IDs, Clock, config, observability, event bus, shutdown |
| `falcon-storage`   | Storage trait, fs/S3 backends, redundant fan-out, AEAD encryption |
| `falcon-db`        | SQLite pool, migrations, per-aggregate repos     |
| `falcon-stream`    | CameraIngest, Recorder, RetentionSweeper, CameraSupervisor, HLS |
| `falcon-cv`        | ObjectDetector / FaceDetector / FaceEmbedder / FaceMatcher + ORT |
| `falcon-api`       | GraphQL schema, OIDC, axum routes                |
| `falcon-server`    | Single binary that wires everything together     |
| `testkit`          | Shared test fixtures                             |

## Installation

The server is distributed as a container image. Build it locally with:

```bash
docker build -t falcon:dev -f deploy/Dockerfile .
```

Or run from source:

```bash
# generate the at-rest encryption master key once
export FALCON_MASTER_KEY=$(cargo run -p falcon-server --bin falcon -- generate-key)
cargo run -p falcon-server --bin falcon --features dev-noauth -- serve
```

## Running the local stack

```bash
cp deploy/falcon.example.toml ./falcon.toml
# edit ./falcon.toml: cameras, storage backends, auth, etc.
export FALCON_MASTER_KEY=$(cargo run -p falcon-server --bin falcon -- generate-key)
docker compose -f deploy/compose.yaml up --build
```

The compose stack brings up Falcon + a `mediamtx` RTSP server + `dex` OIDC
provider + Prometheus + an OTel collector. Then:

- Health: `curl localhost:3000/health/ready`
- Metrics: `curl localhost:3000/metrics`
- GraphQL Playground: open `http://localhost:3000/playground`
- HLS (per camera): `ffplay http://localhost:3000/streams/<camera_id>/master.m3u8`

## Development

Hardware:
- CPU: x86_64 or ARM64
- RAM: 4 GB minimum
- Storage: as much as you want for recordings
- GPU/NPU: optional; enable with `--features cuda` to opt the `ort`-backed
  detectors into CUDA execution provider.

Toolchain:
- `rustup` with the nightly toolchain pinned by `rust-toolchain.toml`
- `cargo install cargo-watch systemfd cargo-chef` (the first two for live
  reload; the third for the multi-stage Dockerfile)

Building, testing, linting:

```bash
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Listen-fd autoreload (mirrors the original `falcon-api` README's pattern):

```bash
systemfd --no-pid -s http::3000 -- \
  cargo watch -x 'run -p falcon-server --bin falcon --features dev-noauth -- serve'
```

## Configuration

Configuration is loaded by `falcon-core::FalconConfig` from three sources, in
ascending precedence:

1. Built-in defaults
2. The TOML file passed as `--config <path>` (or `FALCON_CONFIG`)
3. Environment variables with the `FALCON_` prefix; nested keys are joined
   with `__`, e.g. `FALCON_SERVER__BIND=0.0.0.0:9090`

See [`deploy/falcon.example.toml`](deploy/falcon.example.toml) for the full
shape; `falcon config-validate --config <path>` checks it.

### Roadmap

- WebRTC playback for sub-second latency
- Per-camera retention overrides
- Live partial-segment HLS (`#EXT-X-PRELOAD-HINT`)

### Unplanned

- Load balancing across multiple processing nodes
- Distributed storage / snapshotting
- RTSP/RTMP **output** streaming (Falcon ingests RTSP; output is HLS-only)

## License

[AGPL-3.0](LICENSE).
