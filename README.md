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

Or run from source (latest stable toolchain, selected by `rust-toolchain.toml`):

```bash
# generate the at-rest encryption master key once
export FALCON_MASTER_KEY=$(cargo run -p falcon-server --bin falcon -- generate-key)
cargo run -p falcon-server --bin falcon --features dev-noauth -- serve
```

### Deploy with compose (Falcon behind Caddy)

```bash
cd deploy
echo "FALCON_MASTER_KEY=$(docker run --rm ghcr.io/justin13888/falcon generate-key)" >> .env
docker compose up -d   # https://localhost; set FALCON_DOMAIN for a real name
```

Optional `--profile postgres` and `--profile s3` add PostgreSQL and
S3-compatible storage (docs/operations/deployment.md).

### Local development stack (Falcon + RTSP + OIDC + Prometheus + OTel)

```bash
# compose mounts deploy/falcon.example.toml as the bootstrap config —
# edit it in place (storage, auth), or point the volume in
# deploy/dev/compose.yaml at your own file. Cameras and detection
# settings live in the database: add them in the UI or the API, or
# `falcon config import` a file like deploy/cameras.example.toml
export FALCON_MASTER_KEY=$(cargo run -p falcon-server --bin falcon -- generate-key)
docker compose -f deploy/dev/compose.yaml up --build
```

Then:

- Web UI (the embedded first-party frontend, OIDC PKCE login against the
  bundled dex): `http://localhost:3000/ui`
- Probes: `curl localhost:9464/livez`, `/readyz`, `/startupz` (adr/0017)
- Metrics, on the ops listener only: `curl localhost:9464/metrics`
- Live view (per camera): `GET /api/cameras/<camera_id>/live` answers a signed
  `master_url` for `ffplay` or any HLS player

Object and face detection use the ORT-backed detectors when the ONNX model
files named in the `detection` / `face` settings are present; absent a
model, that detector is off and a warning is logged.

Validate a bootstrap config without booting:
`falcon config-validate --config <path>`. See
[`deploy/falcon.example.toml`](deploy/falcon.example.toml) for its shape,
and [`deploy/cameras.example.toml`](deploy/cameras.example.toml) for the
cameras and runtime settings `falcon config import` reads.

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

Testing conventions and fixtures live in
[`docs/operations/testing.md`](docs/operations/testing.md); deployment
details in [`docs/operations/deployment.md`](docs/operations/deployment.md).

## License

[AGPL-3.0](LICENSE).
