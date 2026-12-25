# Falcon

A modern, open surveillance server: it ingests camera video over RTSP,
records it as encrypted, redundantly stored fMP4 segments, detects motion,
objects and faces in it on the CPU, and exposes everything — live HLS,
recordings, detection events, face identities — through an HTTP API in a
single binary.

Falcon ships with a first-party web NVR frontend (embedded in the same
binary at `/ui`) and is built for robustness, observability, and an API
described by OpenAPI that is easy to script against. Every external
integration (camera, storage backend, ONNX runtime, OIDC verifier) sits
behind a Rust trait, so implementations can be swapped.

## Quickstart

Build the container image:

```bash
docker build -t falcon:dev -f deploy/Dockerfile .
```

Or run from source (latest stable toolchain, selected by `rust-toolchain.toml`):

```bash
mkdir -p data   # the database and the footage
export FALCON_SERVER__PUBLIC_ORIGIN=http://localhost:3000
# generate the at-rest encryption master key once, and keep it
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
S3-compatible storage ([Compose](docs/getting-started/compose.md),
[Helm](docs/getting-started/helm.md)).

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
- Probes: `curl localhost:9464/livez`, `/readyz`, `/startupz` (adr/0076)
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

- **Getting started**: [Compose](docs/getting-started/compose.md),
  [Helm](docs/getting-started/helm.md),
  [your first camera](docs/getting-started/first-camera.md)
- **Concepts**: start with the [architecture](docs/concepts/architecture.md)
- **Operations**: [sizing](docs/operations/sizing.md),
  [backup](docs/operations/backup.md),
  [reverse proxy](docs/operations/reverse-proxy.md),
  [upgrades](docs/operations/upgrades.md)
- **Reference**: [configuration](docs/reference/configuration.md),
  [CLI](docs/reference/cli.md), [HTTP](docs/reference/http.md)
- **Contributing**: [development](docs/contributing/development.md)

Decisions and their reasons are the records in [`adr/`](adr/).

## Development

mise is the task interface; `mise run check` is the pre-handoff gate
(format, lint, tests, docs, the web app). The main commands beneath it:

```bash
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets   # hygiene lints stay at warn; correctness lints deny (workspace policy)
cargo nextest run --workspace            # needs Docker or Podman for the PostgreSQL tests
```

See [CONTRIBUTING.md](CONTRIBUTING.md) and
[testing](docs/contributing/testing.md).

## License

[AGPL-3.0](LICENSE).
