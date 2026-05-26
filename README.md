# Falcon

A modern, state-of-the-art, open surveillance system with a high-performance
GraphQL API.

## Why another surveillance system?

Home surveillance software is nothing new. Falcon is built with a focus on
robustness, observability, and a clean GraphQL API that's pleasant to script
against and easy to integrate with custom UIs.

## Features

The status icons below reflect what ships in the binary today:
- ✅ implemented and exercised by the test suite,
- 🔌 trait + integration code wired but waiting on an external artefact
  (ONNX model file, real camera, OIDC provider) to demonstrate end-to-end,
- 🛠 placeholder shape — production implementation lands in a follow-up.

- ✅ **Pluggable architecture**: every external integration (camera ingest,
  ONNX runtime, storage backend, OIDC) sits behind a Rust trait with a
  `mockall`-generated mock. Swapping an implementation is a one-line change
  in `falcon-server/src/wiring.rs`.
- 🔌 **Modern video processing**: `OrtYoloDetector` + `OrtArcFaceEmbedder`
  load YOLOv8 / ArcFace ONNX models via [`ort` 2.0](https://docs.rs/ort)
  and run preprocessing + post-processing + cosine-similarity matching. The
  default wiring uses `StubObjectDetector` etc. until model files are
  provided under `[detection] model_path` / `[face] embedder_model_path`.
- ✅ **Camera ingest trait**: `CameraIngest` produces `MediaFrame`s from any
  source. `SyntheticCameraIngest` ships and the binary uses it by default.
  Real RTSP via [`retina`](https://docs.rs/retina) is the planned production
  implementation and slots in behind the same trait.
- ✅ **Redundant data streaming**: `RedundantStorage` writes each segment to
  the primary, falls back synchronously within a configurable wall-clock
  budget (default 10 s), and fans out asynchronously to extra replicas.
  Backends include filesystem, S3-compatible (via `opendal`), and in-memory.
- ✅ **Data encryption at rest**: per-segment XChaCha20-Poly1305 with
  HKDF-derived subkeys; master key loaded from an env var or file vault
  (`Zeroize`-on-drop). The storage key is bound as AAD so a rename breaks
  authentication.
- ✅ **Observability**: structured `tracing` with optional OTLP export
  (`opentelemetry-otlp`) and a Prometheus `/metrics` endpoint exposing
  `falcon_storage_put_total{backend,result}`, `falcon_recorder_segments_total`,
  `falcon_cv_keyframes_processed_total`, `falcon_camera_restarts_total`,
  and the storage put-latency histogram.
- ✅ **OIDC authentication**: `OidcVerifier` discovers the issuer's JWKS,
  caches it for the configured TTL, and verifies JWTs (RSA + EC keys)
  against the configured audience. `--features dev-noauth` injects a synthetic
  `dev` admin user for local development.
- 🛠 **HLS streaming**: per-camera assembler, media + master playlists,
  init + segment HTTP routes, segment-backed fallback for short
  backwards-seeking. The `SegmentMuxer` trait + `ConcatSegmentMuxer`
  produces concatenated Annex-B output today; a real fMP4 muxer (likely an
  ffmpeg subprocess) drops in behind the trait without touching the
  recorder, supervisor, or HLS code.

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

- Real `RetinaCameraIngest` implementation against the `retina` 0.4 API
- fMP4 `SegmentMuxer` (ffmpeg subprocess) so the HLS output is playable
  in browsers without post-processing
- WebRTC playback for sub-second latency
- Per-camera retention overrides
- Live partial-segment HLS (`#EXT-X-PRELOAD-HINT`)
- CI image build that vendors the YOLOv8 + ArcFace ONNX models so the
  ORT-backed detectors are exercised end-to-end

### Unplanned

- Load balancing across multiple processing nodes
- Distributed storage / snapshotting
- RTSP/RTMP **output** streaming (Falcon ingests RTSP; output is HLS-only)

## License

[AGPL-3.0](LICENSE).
