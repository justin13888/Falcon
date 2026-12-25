---
title: "Deployment and build"
status: draft
---

**Owns:** `deploy/Dockerfile`, `deploy/helm/falcon/*`, `deploy/compose.yaml`, `deploy/dev/*`, root `Cargo.toml` (workspace deps/lints/profiles), `rust-toolchain.toml`, `.cargo/config.toml`, `.github/workflows/{ci,pr-title,master,release-pr,release}.yml`, `.github/ci/*`, `mise.toml` (`deploy/Caddyfile` is owned by [reverse-proxy](reverse-proxy.md))
**Related:** [configuration](../configuration.md), [server/runtime](../server/runtime.md), [core/observability](../core/observability.md), [api/auth](../api/auth.md), [api/http](../api/http.md), [reverse-proxy](reverse-proxy.md), [host-setup](host-setup.md)

## Purpose

Everything between `git clone` and a running container: the workspace
build contract (toolchain, lints, profiles, shared dependency versions),
the container image, the compose deployment, and the development stack.

## Design

### Toolchain

The workspace builds on **the latest stable Rust**, edition 2024,
resolver 3. `rust-toolchain.toml` names `channel = "stable"`, so CI
and the Dockerfile (`cargo-chef:latest-rust-1-bookworm`) pick up a new release with
no bump anywhere, and a local checkout does at its next `rustup update`;
whatever a new release breaks is fixed in-repo when it lands. The
manifest's `rust-version` (currently `1.100`) is only a floor (D3).
`.cargo/config.toml` sets `net.git-fetch-with-cli = true`
(`.cargo/config.toml:1`) so cargo uses the system git (credentials,
proxies) for fetches.

### Task interface (`mise.toml`)

`mise.toml` at the root defines the developer task interface referenced by
CLAUDE.md — `test` (nextest, one process per test), `format[:check]`,
`lint` (clippy, mirroring CI's no-`-D warnings` stance), `coverage`
(cargo-llvm-cov), `all-features` (the feature-union compile),
`features:check` (cargo-hack powerset), `docs:check`
(rustdoc with `-D warnings`), the ops-UI
trio `ui:check` / `ui:test` / `ui:build` (all depending on `ui:install`),
and the aggregate `check`. Its `[tools]` section pins the auxiliary cargo
tooling (cargo-nextest, cargo-llvm-cov, cargo-hack) and Node 22 for the
frontend; the compiler itself is selected by `rust-toolchain.toml`.

The five one-shot gates (`lint`, `coverage`, `all-features`,
`features:check`, `docs:check`) set `CARGO_INCREMENTAL=0`. A gate pays for
the cache on every run and collects on it only when the same gate is re-run
against a small edit, which is not how these five are used; `incremental/`
was 32 GB of `target/` when measured (D8). `test` keeps incremental on
deliberately — it is the one developers do re-run against small edits.

CI's Rust and UI jobs run the raw cargo and npm commands rather than mise
so they have no extra bootstrap dependency; the jobs that do use mise run
with auto-install off and install only the tools they name. `CARGO_INCREMENTAL=0` is
deliberately *not* mirrored into the workflows despite the no-drift rule there:
`Swatinem/rust-cache` already sets it on every host cargo job. The
`container` job does run cargo, but inside `docker build`, where a host
environment variable does not reach it and where the `--release` builds are
non-incremental anyway. Mirroring it would restate a setting the cache
action owns.

`check` depends on the frontend tasks as well as the cargo ones, because
the ops UI is not an adjacent project: the images and release binaries embed
its build ([ops-ui](../server/ops-ui.md)), so a Svelte type error ships in
the release artifact exactly as a Rust error would. The build is not
committed (adr/0022): `all-features`, `test:embed-ui` and `features:check`
turn `embed-ui` on and need `ui:build` first, which `check` and
`features:check` see to. `ui:gen-api:check` looks for drift without taking
git's `index.lock`, unlike CI's `git add -N`, as `check` runs its tasks in
parallel.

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

### Profiles (`Cargo.toml:179-208`)

| Profile | Settings |
|---|---|
| `release` | `lto = "thin"`, `codegen-units = 1`, `panic = "unwind"`, `strip = "symbols"`, `opt-level = 3`, `debug = false` |
| `dev` | `opt-level = 0`, incremental, `debug = "line-tables-only"` |
| `dev.package."*"` | `debug = false` — dependencies only, the glob does not match workspace members; **inherited by `test`** |
| `test` | `opt-level = 1`, `debug = "line-tables-only"` |

`panic = "unwind"` is deliberate (adr/0030): a panic is caught at its
task's boundary and the task restarts, so one camera's codec bug never
stops the others ([core/shutdown](../core/shutdown.md)).
Note `tracing` is compiled with `release_max_level_debug`
(`Cargo.toml:45`): `trace!` sites vanish from release binaries.

The debug-info settings are a **disk budget**, not a preference. Full DWARF
put a debug integration-test binary at 486 MB — 459 MB of `.debug_*`
against 13 MB of `.text` — and `target/` at 112 GB (D8). Line tables keep
the `file:line` that a panic, a backtrace or a failing test reports;
dependency frames keep their *names*, which come from the symbol table
rather than DWARF. What is gone is variable inspection under a debugger.
A developer who needs it restores full DWARF for the workspace crates for
one command, without editing the manifest — **but the variable depends on
the command**, because `cargo test` builds every unit under `test` and this
manifest sets `test`'s `debug` explicitly, so the `dev` value is never
inherited:

```bash
CARGO_PROFILE_TEST_DEBUG=full cargo nextest run -p falcon-stream  # tests
CARGO_PROFILE_DEV_DEBUG=full  cargo run -p falcon-server          # binaries
```

Reaching for `CARGO_PROFILE_DEV_DEBUG` on a `cargo test` invocation is the
easy mistake: it is accepted, changes nothing, and looks like the setting
is stuck. Either variable reaches its profile's `debug` key only; the
`package."*"` override is separate, so dependencies stay stripped and the
rebuild stays proportional to the workspace rather than the whole graph.
Stepping into a dependency needs that override itself relaxed in
`Cargo.toml`. The same mechanism is how CI drives debug info *below* this
baseline — `CARGO_PROFILE_DEV_DEBUG=0` **and**
`CARGO_PROFILE_TEST_DEBUG=0` in `ci.yml`, both needed for the same reason,
see "Continuous integration".

The dependency override is written under `dev` and there is deliberately no
`[profile.test.package."*"]`: `test` inherits `dev`'s package overrides, so
one entry covers both. This is load-bearing rather than incidental — the
486 MB artifact that motivated the change was an integration-test binary,
built under `test`, and its dependency half — 69% of the `.debug_info` —
is stripped only through that inheritance (`[profile.test] debug` handles
the workspace half). Do not "clarify" it by duplicating the override under
`test`, and do not assume the `dev` glob is confined to `cargo build`.

Shrinking each artifact does not bound how many are kept — cargo never
collects the artifacts a rebuild supersedes, and 84% of `target/debug` was
superseded hashes when this was measured. No task reclaims them yet; D8
records why the obvious ones are wrong here and `cargo clean` remains the
blunt instrument.

### Key shared dependency versions (root `Cargo.toml`)

| Area | Pins |
|---|---|
| Runtime | `tokio 1` (full), `futures 0.3`, `jiff 1` (std, serde; no tz database) |
| HTTP/API | `axum 0.8`, `tower-http 0.7` (cors/timeout/trace/compression/fs), `async-graphql 7`, `jsonwebtoken 12` (aws_lc_rs) |
| Persistence | `sqlx 0.9` (runtime-tokio, sqlite), `opendal 0.59` (s3/fs/memory) |
| ML/video | `ort 2.0.0-rc.15` (load-dynamic, ndarray, api-22), `ndarray 0.17`, `retina 0.4`, `h264-reader 0.9`, `image 0.25` |
| ONVIF | `quick-xml 0.42`, `sha1 0.11` (WS-UsernameToken only), `reqwest 0.13` (no default features, rustls) — all previously in the graph transitively ([../stream/onvif.md](../stream/onvif.md) D1) |
| Crypto | `chacha20poly1305 0.11`, `hkdf 0.13`, `sha2 0.11`, `rand 0.10`, `zeroize 1` |
| Config/CLI | `figment 0.10`, `validator 0.21`, `toml 1`, `clap 4` |
| Observability | `tracing-opentelemetry 0.34`, `opentelemetry* 0.33`, `metrics-exporter-prometheus 0.18` |

### Container image (`deploy/Dockerfile`)

cargo-chef for dependency-layer caching. **Every Rust stage descends from
one `chef` base**, so the compiler that cooks the dependencies is the
compiler that builds against them:

| Stage | Base | Does |
|---|---|---|
| 1 `chef` | `lukemathwalker/cargo-chef:latest-rust-1-bookworm` | installs `nasm`, copies `rust-toolchain.toml`, installs the latest stable it names |
| 2 `planner` | `chef` | `cargo chef prepare` → `recipe.json` |
| 2a `cacher` | `chef` | `cargo chef cook --release` with the same features (deps only; cached while the recipe is stable) |
| 2c `ui` | `node:22-bookworm-slim` | `npm ci`, `npm run build` of the web app (adr/0022) |
| 3 `builder` | `cacher` | `cargo build --release --bin falcon --features falcon-server/embed-ui` |
| 4 `runtime` | `gcr.io/distroless/cc-debian12` | binary at `/usr/local/bin/falcon` |

The single lineage is load-bearing, not tidiness. The build stages
previously ran on a different image from the cook stage, with `target/` and
`CARGO_HOME` copied across and `rust-toolchain.toml` arriving only with the
source — so the builder installed a third toolchain *after* the dependencies
had been compiled by another and then could not see any of them
(`error[E0463]: can't find crate for sqlx`). Descending from `cacher` means
the cooked tree is inherited as a layer, never transplanted.

`nasm` is installed once in `chef` rather than per stage: the openh264
`source` build assembles its SIMD kernels with it, and `openh264-sys2`
treats a missing nasm as non-fatal — without it the image silently ships the
pure-C decoder, a decode-throughput regression that no build error would
surface. Putting it in the base means no descendant can compile openh264
without it.

The base tag names the Debian suite, and it is the runtime's
(`cc-debian12`, bookworm): a binary linked against a newer glibc than the
runtime carries does not start.

A `.dockerignore` excludes `target/` from the build context for the same
correctness reason: a host `target/` copied in by `COPY . .` would land on
top of the cooked dependency tree with artifacts from another toolchain.

Runtime stage contract: `WORKDIR /app`, `USER 65532:65532` (distroless
nonroot), `EXPOSE 3000`, `ENTRYPOINT ["/usr/local/bin/falcon"]`,
`CMD ["serve"]`, `ENV FALCON_CONFIG=/etc/falcon/config.toml`. The `cc`
distroless variant is required for the `libgcc` and `libstdc++` that `ort`,
ONNX Runtime itself, and the C++ in the dependency tree need (Dockerfile stage-4 comment).
Database migrations are embedded in the binary at compile time
(`sqlx::migrate!`, `falcon-db/src/pool.rs:53-54`) — the image copies no
migration files. The bundled models (adr/0055) are installed under
`/app/models` by the built binary's own `falcon models fetch` in the build
stage, so the image build needs network access to GitHub release assets and
fails when an upstream asset no longer matches its pin.

### ONNX Runtime provisioning

`ort` is built with `load-dynamic` (workspace manifest): the binary contains
no ONNX Runtime and resolves `libonnxruntime` with `dlopen` on first use.
That load path has **no error return** — `ort` panics, with no typed
error and no `SystemHealth` transition. The panic is contained to the task
that loaded the model, which restarts and panics again once a minute
(adr/0054). A runtime that is merely absent is therefore not a degraded
deployment; it is analysis that never runs the moment any model is
configured.

The image consequently ships the runtime:

| | Source | Installed at | `ORT_DYLIB_PATH` |
|---|---|---|---|
| `falcon:X.Y.Z` | NuGet `Microsoft.ML.OnnxRuntime` `<v>`, `runtimes/linux-x64/native/` (amd64) or `runtimes/linux-arm64/native/` (arm64), chosen by `TARGETARCH` | `/usr/local/lib/onnxruntime/` | `/usr/local/lib/onnxruntime/libonnxruntime.so` |

The image takes the NuGet package because one archive carries the native
library for both architectures under one checksum; an architecture with no
entry fails the build. `LD_LIBRARY_PATH` points at the same directory so
sibling provider libraries resolve by bare name.

The version is **pinned and checksum-verified** in the fetch stage, and the
pin is not a preference: the workspace builds `ort` with its `api-22`
feature, so it requires `ORT_API_VERSION = 22` and refuses an older ONNX
Runtime minor. Bump `ONNXRUNTIME_VERSION` only together with that feature,
and re-verify both digests.

**Running outside the image** (bare metal, or any base that is not one of
these) means providing the runtime yourself: install onnxruntime 1.23.x and
either place `libonnxruntime.so` on the loader path or point `ORT_DYLIB_PATH`
at it. Falcon preflights this before constructing any ORT-backed component
(`falcon-cv`'s `ensure_ort_runtime`), so a missing runtime is a startup
abort naming every directory searched rather than a panic inside a
dependency. The preflight is a presence check, not a load — a
present-but-unloadable library (wrong architecture, missing transitive
dependency) still reaches `ort`, and `unsafe`-free code cannot `dlopen` to
find out (philosophy.md T2).

### Model provisioning

ONNX models live on the local filesystem and are SHA-256-verified at
startup ([cv/models.md](../cv/models.md)). `falcon models fetch` installs the
pinned ones from `deploy/models.manifest.toml` (adr/0055):

- The image ships the bundled ones: the `yolo11n` detector (AGPL-3.0), so
  object detection works out of the box.
- The face models (`scrfd-500m`, `arcface-mbf`) are licensed for
  non-commercial research use only and are not in the image. Install them
  into a volume with `falcon models fetch --dir /app/models --model
  scrfd-500m --model arcface-mbf`. A volume mounted over `/app/models`
  hides the bundled detector, so fetch it into the volume too (no `--model`
  installs the bundled set).
- The licence-plate models (`plate-detector`, `plate-reader`) are left out
  because plates are off by default; install them the same way.
- So are the [event search](../cv/search.md) models (`clip-image`, `clip-text`,
  `clip-vocabulary`). While search is on they take up to 800 MB of memory.
- So are the [event description](../cv/descriptions.md) models
  (`smolvlm-vision`, `smolvlm-embeddings`, `smolvlm-decoder`,
  `smolvlm-vocabulary`). While descriptions are on they take up to 680 MB.
- `--manifest PATH` reads a manifest that points at a local mirror, for
  air-gapped sites.

For the audio model the licensing review is done and recorded in
[cv/audio.md](../cv/audio.md): YAMNet's weights are **Apache-2.0**, its
training data (Google's AudioSet) imposes no pass-through terms on the
weights, and an ONNX conversion remains Apache-2.0 — clear to download,
convert, mount, and (with the license text alongside) redistribute next to an
AGPL-3.0-only service. There is no Google-published ONNX artefact: operators
convert the canonical TF Hub / Model Garden release with `tf2onnx` and pin
`audio.model_sha256`, rather than trusting an unverified third-party
conversion. YAMNet is not in the manifest, since nothing upstream publishes
it as ONNX; if it is ever pinned and bundled, its license text
(Apache-2.0) ships in the image beside it.

### Container health checking

The image declares an OCI `HEALTHCHECK` and the compose service repeats it
so both `docker run` and orchestrators that read image metadata get the
same signal:

```dockerfile
HEALTHCHECK --interval=15s --timeout=3s --start-period=30s --retries=3 \
    CMD ["/usr/local/bin/falcon", "healthcheck"]
```

```yaml
    healthcheck:
      test: ["CMD", "/usr/local/bin/falcon", "healthcheck"]
      interval: 15s
      timeout: 3s
      start_period: 30s
      retries: 3
```

Three properties are load-bearing.

**It probes `/livez`, never `/readyz` (D5).** This is the correctness
point of the whole section and it must not be "fixed" later. Readiness
takes a replica out of rotation, it is not a kill switch
([api/http](../api/http.md) D5, adr/0076): an unreachable bucket fails
the `storage` check and degrades `/readyz` to 503 *while recording
continues best-effort*. A healthcheck pointed at readiness would mark the
container unhealthy and hand it to the restart policy exactly then —
converting an operator-actionable warning into a crash loop. A flapping
S3 endpoint, a slow database and a filling disk (which `/readyz` never
checks) are all conditions where the correct action is *keep the server
up and page a human*.
Liveness answers the only question a restart can fix: is this process
still able to serve HTTP at all.

**It must work without a shell or curl.** The runtime stage is
`gcr.io/distroless/cc-debian12` (D1) — no `/bin/sh`, no `curl`, no
`wget`. The exec-form `CMD` above therefore invokes the one executable in
the image, so the probe is a **`falcon healthcheck` subcommand**: it reads
the same config the server does, derives the local probe URL from
`server.ops_bind`, issues `GET /livez`, and exits `0` on 200 / non-zero
otherwise. It builds no Tokio multi-thread runtime and initializes no
observability ([server/runtime](../server/runtime.md) D2 class:
short-lived verb). Rejected alternatives: adding a shell or busybox to the
runtime stage (re-opens the attack surface D1 exists to close), and
shipping a static `curl` binary (a second executable, a second CVE feed,
for one HTTP GET the binary can already make).

**The orchestrator owns recovery.** `HEALTHCHECK` only reports; the
restart policy (`restart: unless-stopped`, A2) acts. Under Kubernetes the
same probe is a `livenessProbe` `exec` and the readiness surface maps to a
`readinessProbe` — where 503 removes the pod from the Service endpoints
without restarting it, which is the exact semantics
[api/http](../api/http.md) D5 asks for.

**Log filtering is config, not environment:** the filter comes solely from
`observability.log_filter` (default `"info,falcon=debug"`); `RUST_LOG` is
never read — `EnvFilter::try_new(config)` is used, not `from_env`
(`falcon-core/src/observability.rs:75`, `:122-127`;
[core/observability](../core/observability.md)). The image therefore sets
no `RUST_LOG`; verbosity is overridden per-environment via
`FALCON_OBSERVABILITY__LOG_FILTER`.

### Kubernetes (`deploy/helm/falcon`)

The first-class deployment (adr/0041). Releases publish the chart to
`oci://ghcr.io/justin13888/charts/falcon` at the release version, which
is also its default image tag.

```bash
kubectl create secret generic falcon-master-key \
  --from-literal=master-key="$(docker run --rm ghcr.io/justin13888/falcon generate-key)"
helm install falcon oci://ghcr.io/justin13888/charts/falcon \
  --set masterKey.existingSecret=falcon-master-key \
  --set publicOrigin=https://falcon.example.com --set ingress.enabled=true
```

| Value set | Replicas | Database | Storage | `/app/data` | Strategy | Extras |
|---|---|---|---|---|---|---|
| `values.yaml` (single node) | 1 | SQLite | filesystem | PVC, kept on uninstall | `Recreate` | — |
| `values-ha.yaml` | 2 | PostgreSQL (`database.existingSecret`) | S3 (`s3.existingSecret`) | `emptyDir` (spool only) | `RollingUpdate`, `maxUnavailable: 0` | PDB, NetworkPolicy, spread across nodes |

- **Configuration** is the `config` value: Falcon's TOML file verbatim,
  mounted from a ConfigMap at `/etc/falcon/config.toml`; a change rolls
  the pods (`checksum/config`). The chart sets only what it must agree
  with, as `FALCON_*` variables that override the file: `server.bind` and
  `server.ops_bind` (from `service.port`, `service.opsPort`),
  `server.public_origin` (`publicOrigin`), `server.trusted_proxies`
  (`trustedProxies`), `cluster.replicas` (`replicaCount`),
  `cluster.advertise_host` (the pod's IP), `database.url` (from
  `database.existingSecret`) and `FALCON_MASTER_KEY`; the S3 secret goes in `S3_SECRET_KEY`, which
  the s3 block's `secret_key_env` names. No other variable may start with
  `FALCON_`: Falcon reads each as a config key and refuses unknown ones.
- **The master key** comes from `masterKey.existingSecret`, or
  `masterKey.value`, which renders a Secret that `helm uninstall` keeps.
  The chart never generates one: a key deleted with a release makes every
  recording unreadable.
- **Probes** are all on the ops port: `startupProbe` `/startupz` (5 s ×
  120, so a long migration is not killed), `readinessProbe` `/readyz`,
  `livenessProbe` `/livez` (adr/0076). The Service exposes `http` and
  `ops`; the Ingress or `HTTPRoute` routes only `http`, and the optional
  `ServiceMonitor` scrapes `ops` at `/metrics`.
- **The pod** runs as 65532 with a read-only root filesystem, all
  capabilities dropped, `RuntimeDefault` seccomp and no service-account
  token; `/tmp` is an `emptyDir`. Models mount through `extraVolumes` and
  `extraVolumeMounts` at `/app/models`.
- **Refusals.** Rendering fails for more than one replica without
  `database.existingSecret` (SQLite serves one replica, adr/0075) or with
  a `ReadWriteOnce` data volume, for no master key while
  `masterKey.enabled`, for both `ingress` and `httpRoute`, for an
  `httpRoute` without `parentRefs`, and for equal main and ops ports.
- **The NetworkPolicy** (on in HA) admits the main port from
  `networkPolicy.apiFrom` (default anywhere) and the release's own pods,
  and the ops port from `networkPolicy.opsFrom` (default the release's
  namespace); egress is left open for cameras, the database, storage and
  an OIDC issuer.
- **HA** (adr/0075). Each camera is recorded by one replica, and they
  divide them evenly.
  - A replica that dies is replaced within `cluster.lease_ttl` (15 s) and
    the time a camera takes to connect; its cameras go unrecorded until
    then. The chunk it was writing, up to `storage.chunk_duration`, is in
    its spool: back when the container restarts in its pod, lost with the
    pod. A replica that is stopped stores its chunks first.
  - PostgreSQL must be highly available itself. When it is out of reach
    for longer than a lease, no replica records.
  - Replicas pass requests to each other over plain HTTP on the main
    port, credentials included: keep the pod network trusted. List the
    pod CIDR in `trustedProxies`, or the logs show a replica as the
    client of what it passed on.
  - Alert on `falcon_cluster_cameras_unowned` staying above 0.

`mise run helm:lint` lints both value sets strictly and runs
`deploy/helm/falcon/tests/render_test.sh`, which asserts what each value
set renders and every refusal above with `helm template` alone.
`mise run e2e:kind` (`deploy/helm/falcon/e2e/kind.sh`, needs Docker)
installs both value sets on a kind cluster against the image of the
checkout: single node with a synthetic camera (Recreate on a bound PVC,
probes on the ops port and `/metrics` nowhere else, frames recorded, and
after the pod is deleted the replacement is ready, recording, and still
has the account created before), then HA on in-cluster PostgreSQL and
the Versity S3 Gateway (`e2e/backing.yaml`: two ready replicas with the
database and storage checks ok, a PDB allowing one disruption, two
cameras recorded by one replica each, a killed replica's camera taken
over within the lease, and the Service answering `/readyz` throughout the
deletion of a replica). It runs on the master tier as `master.yml`'s
`e2e-kind` job, which waits for `container` so its image build reuses
that job's layer cache; the lint is the `helm` job.

### Compose (`deploy/compose.yaml`)

The single-host alternative to the Helm chart (adr/0041): Falcon behind
Caddy, which terminates TLS with automatic HTTPS
([reverse-proxy](reverse-proxy.md)). Settings come from the environment or
a `.env` beside the file:

```bash
cd deploy
echo "FALCON_MASTER_KEY=$(docker run --rm ghcr.io/justin13888/falcon generate-key)" >> .env
echo "FALCON_DOMAIN=falcon.example.com" >> .env   # default localhost
docker compose up -d
```

| Service | Image | Purpose |
|---|---|---|
| `falcon` | `${FALCON_IMAGE:-ghcr.io/justin13888/falcon:latest}` | the server; `${FALCON_CONFIG_FILE:-./falcon.example.toml}` mounted read-only at `/etc/falcon/config.toml`, data on the `falcon-data` volume at `/app/data`; the ops listener published on `127.0.0.1:9464` only |
| `caddy` | `caddy:2.10-alpine` | the edge on 80, 443 and 443/udp; certificates on the `caddy-data` volume |
| `postgres` (profile `postgres`) | `postgres:17-alpine` | the database; enable with `--profile postgres`, `POSTGRES_PASSWORD`, and `FALCON_DATABASE_URL=postgres://falcon:PASSWORD@postgres/falcon` |
| `s3` (profile `s3`) | `versity/versitygw:v1.9.0` | S3-compatible object storage on the `s3-data` volume, bucket `falcon` created at start; enable with `--profile s3`, `S3_SECRET_KEY`, and the example config's commented s3 `[storage.primary]` block |

Compose owns four settings as variables, which override the config
file: `server.public_origin` (`https://${FALCON_DOMAIN}`),
`server.trusted_proxies` (the pinned `172.29.0.0/16` network Caddy
connects from), `database.url` (`FALCON_DATABASE_URL`, default SQLite on
the data volume) and the S3 secret (`S3_SECRET_KEY`, named by the s3
block's `secret_key_env`; not `FALCON_`-prefixed, because Falcon reads
every `FALCON_` variable as a config key). `FALCON_MASTER_KEY` is **required**: compose
refuses to start without it. A profile's service is waited for only when
the profile is enabled (`depends_on` with `required: false`, Compose
2.20 or later). The profiles' passwords use `:-`, not `:?`, because
compose interpolates every service whether or not its profile is on; the
services refuse an empty one themselves. MinIO is not offered: it no
longer publishes container images (adr/0041).

The image creates `/app/data` owned by the server's user (65532), so a
named volume mounted there is writable on first use.

### Development stack (`deploy/dev/compose.yaml`)

A development stack, not a deployment (D2), started from the repository
root with `docker compose -f deploy/dev/compose.yaml up --build`:

| Service | Image | Ports | Purpose |
|---|---|---|---|
| `falcon` | built from `deploy/Dockerfile` | 3000 (plain HTTP, no proxy), 127.0.0.1:9464 (ops) | the server; config bind-mounted from `deploy/falcon.example.toml` to `/etc/falcon/config.toml` (ro), data on the `falcon-data` volume; auth pointed at dex via `FALCON_AUTH__ISSUER`/`FALCON_AUTH__AUDIENCE` env overrides (the release image has no `dev-noauth`, so auth must be on); `FALCON_SERVER__PUBLIC_ORIGIN=http://localhost:3000`; `restart: unless-stopped` because OIDC discovery runs eagerly at boot and may race dex's startup |
| `mediamtx` | `bluenviron/mediamtx:latest` | 8554 (RTSP), 1935 (RTMP), 8888 (HLS) | RTSP source to point cameras/ffmpeg at |
| `dex` | `dexidp/dex:v2.40.0` | 5556 | OIDC provider |
| `prometheus` | `prom/prometheus:latest` | 9090 | scrapes falcon `/metrics`; loads the worked alerting rules |
| `otel-collector` | `otel/opentelemetry-collector-contrib:latest` | 4317 (gRPC), 4318 (HTTP) | OTLP sink |

`FALCON_MASTER_KEY` is **required** here too; generate one with
`falcon generate-key` ([server/runtime](../server/runtime.md)).

### Development stack configs (`deploy/dev/`)

- **dex** (`deploy/dev/dex.yaml`): issuer `http://dex:5556/dex`, in-memory
  storage, static password `admin@falcon.local` / `admin`
  (`enablePasswordDB: true` — dex refuses to start with `staticPasswords`
  but without the flag). Client setup: Falcon is a pure resource server
  ([api/auth](../api/auth.md) D1/D5), so the public client `falcon-web`
  serves the frontend's **browser PKCE flow** (redirect URIs
  `http://localhost:3000/ui/auth/callback` — the SPA-fallback-served
  static route, never a Rust handler) and the **device flow** for
  CLIs/scripts; `web.allowedOrigins` allows the browser's cross-origin
  token exchange. For browser login from the host, `dex` must resolve to
  `127.0.0.1` (hosts-file entry; port 5556 is published) because the
  issuer URL is `http://dex:5556/dex` inside and outside the token.
- **prometheus** (`deploy/dev/prometheus.yaml`): global `scrape_interval:
  15s`, one job `falcon`, target `falcon:9464` (the ops listener,
  `server.ops_bind`), `metrics_path: /metrics`
  (unauthenticated by design, [api/http](../api/http.md) A2), and
  `rule_files` loading `deploy/dev/prometheus-rules.yaml` — the worked
  alerting rules for a disk running low and for evicted event footage that
  [host-setup](host-setup.md) tells operators to copy. Prometheus takes
  rules only from separate files, hence the second YAML; the stack runs
  no Alertmanager, so firing rules surface on the Prometheus `/alerts`
  page.
- **otel-collector** (`deploy/dev/otel-collector.yaml`): OTLP gRPC + HTTP
  receivers, `debug` exporter (verbosity detailed), traces and metrics
  pipelines. Falcon only exports traces over OTLP (metrics go out via the
  Prometheus endpoint), so the metrics pipeline is headroom, not load.

### Continuous integration (`.github/workflows/`)

CI runs in four nested tiers ([ADR 0026](/developer/decisions/0026-ci-tiers/)),
each ending in one aggregate job that is the check to require:

| Tier | Workflow | Runs on | Adds | Aggregate |
|---|---|---|---|---|
| PR | `ci.yml`, `pr-title.yml` | pull requests | `mise run check`'s gates, path-filtered; PR-title lint; OpenAPI drift slot | `pr-tier` |
| Master | `master.yml` | pushes to `master` | the PR tier unfiltered, plus `features`, `coverage`, `container`, `deny`, `helm` (`helm:lint`), `e2e-kind` (`e2e:kind`, after `container`) | `master-tier` |
| Release PR | `release-pr.yml` | same-repository `release-plz-*` pull requests | the master tier, plus amd64/arm64 image builds, CPU-budget and mediamtx e2e slots | `release-pr-tier` |
| Nightly | `nightly.yml` | schedule, `workflow_dispatch` | the benchmarks ([benchmarks](benchmarks.md)) | none |

**`mise.toml` is the contract and the workflows are its CI enactment**; the
two must not drift, and a gate that exists only in one of them is a bug.
On a pull request, `.github/ci/changes.sh` maps the changed paths to the
gate groups they reach and the `changes` job skips the rest; a path it does
not classify runs the Rust gates. A *slot* is a job keyed on a mise task
whose subject has not landed: it passes with a notice until `mise.toml`
defines the task, then runs it, installing only the tools that task names
(`.github/ci/slot.sh`). `mise run ci:test` lints every workflow with
actionlint and asserts the path-filter and slot cases, and that `mise run
check` compiles nothing while an ops UI task rewrites what cargo reads.

`check` (PR tier; part of `mise run check`): `cargo fmt
--all --check`, `cargo clippy --workspace --all-targets` (**without** `-D
warnings` — the workspace deliberately keeps hygiene lints at `warn`, root
`Cargo.toml [workspace.lints]`; clippy's deny-by-default correctness lints
still fail the build), then `cargo check --workspace --all-features`,
then **`cargo nextest run
--workspace`** and `cargo doc --workspace --no-deps` under `RUSTDOCFLAGS=-D
warnings`.

nextest rather than `cargo test` is load-bearing, not a preference: the
workspace's testing contract is process-per-test isolation
([testing](testing.md) A1), and `cargo test` shares one process per test
binary. A test that leaks `static` or thread-local state passes under
`cargo test` and violates the contract the repository claims to hold.

`features` (master tier; `mise run features:check`): `cargo hack check --workspace
--feature-powerset --no-dev-deps`. The `check` job's single `--all-features`
pass proves the *union* compiles and says nothing about the combinations
between, which is exactly where an unguarded `cfg` or a feature-gated
import breaks. Kept a separate job because the powerset is slow and its
failures are unrelated to the fast gates.

`container` (master tier; no mise task, it needs a Docker daemon): builds
`deploy/Dockerfile`'s `runtime` target and smoke-tests
the binary inside the image — `healthcheck` must exit nonzero and cleanly
with nothing listening, `config-validate` must accept the example config,
and `libonnxruntime` must exist at the path `ORT_DYLIB_PATH` names (the
regression guard for "ONNX Runtime provisioning" above).

The toolchain comes from `rust-toolchain.toml` (latest stable; it also lists the
`rustfmt`/`clippy` components — rustup's minimal CI profile omits them
otherwise); `nasm` is installed for the openh264 source build;
`Swatinem/rust-cache` caches the target dir. Two disk measures keep the
Rust jobs inside the hosted runner's ~14 GB free space: a free-disk step
deletes preinstalled toolchains the job never uses, and
`CARGO_PROFILE_DEV_DEBUG=0` / `CARGO_PROFILE_TEST_DEBUG=0` strip debug info
from CI builds (a full workspace build with debug info exceeds the runner's
disk and kills the job mid-step). These are kept even though the profiles
now default to line tables (D8): CI needs green tests, not `file:line`, so
it takes the one step further that the local baseline deliberately does
not. They also stay correct as written — the variables reach
`profile.dev.debug` and `profile.test.debug`, which is strictly below the
manifest baseline, and the `package."*"` override that strips dependencies
is a separate key they do not touch. `ui`: Node 22, `npm ci` /
`npm run check` / `npm test` / `npm run build` in `falcon-server/ui`, then
the screen tests in Chromium and the drift guard of the generated API types
([server/ops-ui](../server/ops-ui.md) Tests).

### Releases (`.github/workflows/release.yml`)

The release model is [ADR 0027](/developer/decisions/0027-release-model/):
release-plz (`release-plz.toml`, `.github/workflows/release-plz.yml`) keeps
a release PR open, and merging it pushes the `vX.Y.Z` tag that drives
`release.yml`. Never triggered by a push to `master`. `workflow_dispatch`
can rebuild an existing tag, and re-running over an already-published
release edits it rather than failing. `CHANGELOG.md` is generated by
git-cliff (`cliff.toml`), never edited by hand.

**Required repository settings.** release-plz uses the `RELEASE_PLZ_TOKEN`
secret (a GitHub App token or fine-grained PAT with contents and
pull-requests write) when it exists, else `GITHUB_TOKEN`. The fallback
needs *Settings → Actions → General → Workflow permissions → "Allow GitHub
Actions to create and approve pull requests"* enabled
(`can_approve_pull_request_reviews` in the API); without it the release PR
is never opened. Under the fallback the release PR runs no CI, because
GitHub starts no workflow for a PR opened with `GITHUB_TOKEN`.

The first step asserts the **tag matches the workspace version** in
`Cargo.toml`. This is not bookkeeping: `GET /version` is an AGPL section 13
source offer ([api/http](../api/http.md)), so an image that reports a
different version than its tag points a user at source that is not what
they are running.

It publishes to `ghcr.io` the CPU image `:X.Y.Z` for linux/amd64 and
linux/arm64 (each built natively, joined by digest); static musl `falcon`
binaries for x86_64 and aarch64; the Helm chart, versioned as the release,
to `oci://ghcr.io/OWNER/charts/falcon`; a per-minor docs deploy once its
secrets exist; and a GitHub release with git-cliff notes, the
binaries and `SHA256SUMS`.

`:latest` moves **only for a plain `vX.Y.Z` tag**. A prerelease
(`v0.2.0-rc1`) publishes its version tag and a GitHub *prerelease*, but
never becomes what `docker pull` resolves to by default — moving `latest`
onto a release candidate silently upgrades every deployment tracking it.

Every job takes the tag into its shell steps through `env:` rather than
`${{ }}` interpolation, after the `meta` job has validated it as
`vX.Y.Z[-PRERELEASE]`. A tag name is attacker-chosen text and these steps
hold `packages: write` and `contents: write`; as an environment variable it
is data the shell quotes, never script it splices.

Images are built with `--build-arg FALCON_GIT_SHA=<tagged commit>`, and
each architecture's image is smoke-tested to serve that revision from
`GET /version` before it is pushed. The same smoke test enables object
detection with a one-node ONNX model, so the image's own ONNX Runtime is
loaded and commits a session on that architecture. A build without the arg reports the
revision as unknown; one with a value that is not a 40-hex commit id fails.
The musl binaries cannot load ONNX Runtime (static musl cannot `dlopen` the
glibc library), so they serve the command-line uses; analysis needs the
image.

## Decisions

- **D1 — cargo-chef + distroless.** Dependency compilation is the
  dominant build cost; chef isolates it into a layer that survives source
  changes. Distroless `cc` gives a shell-less, package-manager-less
  runtime with the one C library the binary needs, running nonroot.
  Rejected: alpine/musl (ONNX Runtime and `ort` load-dynamic are
  glibc-oriented), full debian runtime (attack surface).
- **D2 — The development stack is not a deployment.** In-memory dex,
  static passwords, debug OTLP exporter, `latest` tags for infra images:
  all acceptable in `deploy/dev/` because it exists to exercise
  integration paths locally. The deployments are `deploy/compose.yaml`
  and the Helm chart (adr/0041), which pin their infrastructure images to
  a release line and ship no development services.
- **D3 — Latest stable toolchain, no pin** (adr/0056).
  `rust-toolchain.toml` names `stable` and the Dockerfile builds on
  `cargo-chef:latest-rust-1-bookworm`; `rust-version` in the manifest is only the
  floor. A new lint or diagnostic that breaks the build is fixed in-repo
  when the release lands. No nightly features are used anywhere in the
  workspace.
- **D4 — Strict lint wall at the workspace root.** Every crate inherits
  `[workspace.lints]` via `[lints] workspace = true`; `unsafe_code` is
  forbidden outright, panicking constructs warn so they surface in review.
- **D5 — The container healthcheck probes `/livez`, and this is not
  negotiable.** Readiness is not a kill switch
  ([api/http](../api/http.md) D5, adr/0076). Wiring the healthcheck to
  `/readyz` would make a briefly unreachable S3 endpoint or a slow
  database restart the container — a restart that
  fixes none of those conditions, loses the in-flight recording buffers,
  and repeats forever while an operator is trying to triage. Availability
  during degradation is the entire point of a surveillance recorder.
  Rejected: `/readyz` as the probe target (crash loop on degraded
  dependencies), and no healthcheck at all (a wedged process that still
  holds its listener is then invisible to the orchestrator).
- **D6 — Liveness probe + orchestrator restart policy is the whole
  recovery story; no in-container watchdog.** Rejected: a second
  supervisor process inside the container monitoring the server. It
  doubles the failure surface (the watchdog itself can hang, leak, or die
  and take PID 1 semantics with it), it duplicates what the OCI runtime
  and the orchestrator already implement correctly and are already
  responsible for, and it buys no recovery capability the runtime lacks —
  a wedged process is killed and restarted identically either way, and a
  watchdog that lives in the same container shares the same cgroup,
  namespace, and disk, so every failure that would wedge the server can
  wedge its watchdog. This also keeps the image single-binary, which is
  what makes the distroless runtime possible at all (D1).
- **D7 — One CPU-only image.** The CUDA variant is deleted with hardware
  decode (adr/0013); `falcon:X.Y.Z` (distroless, CPU) is the only image.

- **D8 — Debug builds carry line tables; dependencies carry no debug info
  at all.** Measured on this workspace: a debug integration-test binary was
  485.7 MB, of which 459.3 MB (94.6%) was `.debug_*` against 13.0 MB of
  `.text`, and attributing `.debug_info` by originating crate put 69% in
  dependencies against 31% in workspace crates. Across ~30 test and example
  targets, each linking its own copy of that DWARF, `target/` reached
  112 GB and filled the disk, 32 GB of it `incremental/`. Percentages in
  this paragraph are of that 112 GB measurement; later figures taken after
  the change say so.

  `debug = "line-tables-only"` on `dev`/`test` keeps the `file:line` a
  panic, a backtrace or a failing test reports, and
  `[profile.dev.package."*"] debug = false` drops dependency DWARF outright
  — the glob matches dependencies only, so workspace crates keep their line
  tables. The cost is variable inspection under a debugger, recoverable
  per-command **for workspace crates only**, via `CARGO_PROFILE_TEST_DEBUG`
  for tests and `CARGO_PROFILE_DEV_DEBUG` for binaries (see "Profiles" —
  the two are not interchangeable, and reaching for the wrong one silently
  does nothing). No environment variable reaches a `package."*"` override,
  so stepping into a dependency means relaxing that entry in `Cargo.toml`
  and rebuilding the graph.

  Cargo has no target-dir GC — 84% of `target/debug` was superseded hashes
  it will never collect, in that same 112 GB measurement — so the directory
  is bounded here only through the size of each artifact. **Reclaiming the
  stale ones is deliberately left unsolved**, because both obvious
  mechanisms are wrong for this repository, and a wrong one is worse than
  none: it silently destroys the warm dependency tree (openh264 compiled
  from source through nasm, `ort`, `sqlx`) and turns every run into the
  cold rebuild this decision rejects `cargo clean` for. `cargo clean` stays
  the blunt, honest instrument until something better is measured.

  The four one-shot gates do set `CARGO_INCREMENTAL=0`, independently of
  all that: they pay for the cache every run and collect on it only when
  re-run against a small edit. `lint` is the weak case — `check` depends on
  it, so clippy is re-run often — so the trade is deliberate rather than
  free: 32 GB of `incremental/` against re-running those four gates cold.

  Rejected for reclamation, both measured against cargo-sweep 0.8.0.
  `cargo sweep --time N` reads *access* time, and the build volume it was
  measured on is mounted `noatime`, where atime never advances on read, so
  "older than 7 days" silently becomes "not recompiled in 7 days" — the
  warm tree. With atime backdated and mtime current, `--time 7` flipped
  from reporting nothing to reporting it would delete the in-use
  artifacts. Nothing in this repository requires `noatime` and Linux
  defaults to `relatime`, so that rejection is conditional on the host;
  a future task must not silently assume either mount.

  `cargo sweep --maxsize N` fails unconditionally instead. Its budget is
  measured against the whole `target/`, but removal only ever touches
  hashed artifacts, so `incremental/`, `doc/` and the top-level hardlinked
  binaries are counted and unreclaimable. Against a post-change `target/`
  of 4.98 GiB, `--maxsize 1` (the unit is MB — reclaim everything
  possible) reclaims 3.14 GiB and stops, 60% of the tree. Once the
  unreclaimable share alone exceeds the budget, the task deletes every
  artifact on every run and still never reaches it. Its victim ordering is
  the same `accessed()` call, so it inherits the atime defect as well.

  Rejected as a substitute for shrinking the artifacts: leaving the
  profiles alone and reaching for `cargo clean` whenever the disk fills (it
  refills within a week of ordinary development, and CI had already needed
  `CARGO_PROFILE_DEV_DEBUG=0` to fit the runner's ~14 GB — the workaround
  existed because the default was wrong); `split-debuginfo = "unpacked"`
  (once dependency DWARF is gone its only remaining job is deduplicating
  the workspace line tables across binaries, single-digit GB at most,
  bought with loose `.o` files that the binaries then depend on and that
  break when a binary is moved or the directory is swept); and `debug = 0`
  workspace-wide as CI uses (a test failure that cannot name the line it
  failed on costs a developer more than the line tables cost the disk —
  CI can afford it because nobody debugs on the runner).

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

- **Some state is one replica's.** A camera's live measurements, export
  jobs and the first-run setup token are known only to the replica that
  holds them, so another one's API does not show them (issue #135). Create
  the first account with `falcon admin create`. An export job asked of a
  replica that does not record the camera fails, and says so, when its
  range reaches the chunk still being written: ask again a
  `storage.chunk_duration` later. Clips have no such limit.
