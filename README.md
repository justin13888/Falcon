# Falcon

A modern, open surveillance server: it ingests camera video over RTSP,
records it as encrypted, redundantly stored fMP4 segments, runs
object/face detection on keyframes, and exposes everything — live HLS,
recordings, detection events, face identities — through a GraphQL API in a
single binary.

Falcon ships with a first-party web NVR frontend (embedded in the same
binary at `/ui`) and is built for robustness, observability, and a clean
GraphQL surface that is pleasant to script against and easy to wire into
custom UIs. Every
external integration (camera, muxer, storage backend, ONNX runtime, OIDC
verifier) sits behind a Rust trait, so implementations swap with a one-line
change in the composition root.

## Quickstart

Build the container image:

```bash
docker build -t falcon:dev -f deploy/Dockerfile .
```

The server binds loopback by default, so run the image with
`-e FALCON_SERVER__BIND=0.0.0.0:3000 -p 127.0.0.1:3000:3000` (or set
`server.bind` in the mounted config), and set `server.public_origin` (or
`FALCON_SERVER__PUBLIC_ORIGIN`), which startup requires with a wildcard
bind. Without the bind it listens only inside the container while its
HEALTHCHECK still passes.

Or run from source (stable toolchain, pinned by `rust-toolchain.toml`):

```bash
# generate the at-rest encryption master key once
export FALCON_MASTER_KEY=$(cargo run -p falcon-server --bin falcon -- generate-key)
cargo run -p falcon-server --bin falcon --features dev-noauth -- serve
```

### Local stack (Falcon + RTSP + OIDC + Prometheus + OTel)

```bash
# compose mounts deploy/falcon.example.toml as the config —
# edit it in place (cameras, storage, auth), or point the
# volume in deploy/compose.yaml at your own file
export FALCON_MASTER_KEY=$(cargo run -p falcon-server --bin falcon -- generate-key)
docker compose -f deploy/compose.yaml up --build
```

Then:

- Proxied entry point (rate-limited nginx, the fronted path):
  `http://localhost:8080` — port 3000 below is the direct dev bypass
  (docs/operations/reverse-proxy.md). Compose publishes every port on this
  host's loopback only.
- Web UI (the embedded first-party frontend, OIDC PKCE login against the
  bundled dex): `http://localhost:8080/ui` — direct at
  `http://localhost:3000/ui`
- Readiness: `curl localhost:3000/health/ready`
- Metrics: `curl localhost:3000/metrics`
- GraphQL Playground: open `http://localhost:3000/playground`
- HLS (per camera): `ffplay http://localhost:3000/streams/<camera_id>/master.m3u8`

Object and face detection use the ORT-backed detectors when the ONNX model
files named in `[detection]` / `[face]` are present; absent a model, that
detector falls back to a synthetic stub and logs a warning at startup.

Validate a config without booting: `falcon config-validate --config <path>`.
See [`deploy/falcon.example.toml`](deploy/falcon.example.toml) for the full
config shape.

## Documentation

[`docs/`](docs/) is the single source of truth for Falcon's design and
architecture. Start with [`docs/architecture.md`](docs/architecture.md) for
the system-level picture — crate layering, the recording and analysis
dataflows, the process/supervision model — then
[`docs/configuration.md`](docs/configuration.md) for the config surface.
Each subsequent document exclusively owns a slice of the codebase;
[`docs/README.md`](docs/README.md) explains the ownership model and indexes
every document.

## Development

mise is the task interface; `mise run check` is the pre-handoff gate
(format, lint, tests, docs). The underlying commands:

```bash
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets   # hygiene lints stay at warn; correctness lints deny (workspace policy)
cargo test --workspace
```

Enable the CUDA execution provider for the ORT-backed detectors with
`--features cuda`. Testing conventions and fixtures live in
[`docs/operations/testing.md`](docs/operations/testing.md); deployment
details in [`docs/operations/deployment.md`](docs/operations/deployment.md).

## License

[AGPL-3.0](LICENSE).
