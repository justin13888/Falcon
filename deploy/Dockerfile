## Falcon container image. Multi-stage build: cargo-chef for dependency
## caching, a node stage for the web app, then a build stage, then a
## distroless runtime image.
##
## One published image, CPU only (adr/0013):
##   docker build -f deploy/Dockerfile . -> falcon:X.Y.Z (distroless)
##
## It builds for linux/amd64 and linux/arm64 (each natively, on a runner of
## that architecture).
##
## Pass `--build-arg FALCON_GIT_SHA=$(git rev-parse HEAD)` so `GET /version`
## names the exact commit (falcon-core build_info); without it the revision
## is reported as unknown, never guessed.

# Debian suite of the Rust stages and the ONNX Runtime fetch stages. It must
# be the suite of the distroless runtime (stage 4, debian12 = bookworm): a
# binary linked against a newer glibc than the runtime's does not start.
# WITHOUT a variant suffix: `debian` tags slim as `<suite>-slim`. It was previously spelled
# `bookworm-slim` and interpolated into `rust:<version>-<suffix>` as well,
# producing `rust:1.90-bookworm-slim` -- a tag that has never existed on
# Docker Hub, so the image could not build at all.
ARG DEBIAN_SUITE=bookworm
# ONNX Runtime for the `ort` crate. `ort` is built `load-dynamic`
# (workspace manifest), so it dlopens libonnxruntime at *runtime* -- the
# binary carries no copy and the runtime images must supply one, or every
# ORT-backed component (object detection, face recognition, sound-event
# classification) aborts the process on first use.
#
# The workspace builds `ort` with its `api-22` feature, so it requires
# ORT_API_VERSION 22 and refuses an older minor. 1.22 itself is too old in
# practice: `ort` sets an automatic EP selection policy on every session,
# and 1.22 lists no EP devices to select from, so building any session
# aborts the process. 1.23 lists the CPU device. The ignored test
# `a_tuned_session_builds_on_the_shipped_runtime` (falcon-vision) checks a
# candidate before a bump.
ARG ONNXRUNTIME_VERSION=1.23.2
# The image takes the library from Microsoft's NuGet package
# (Microsoft.ML.OnnxRuntime), because that one immutable artefact carries
# both the linux-x64 and the linux-arm64 builds under one digest, which is
# what a multi-arch image needs. The digest is of that artefact, verified by
# download.
ARG ONNXRUNTIME_NUPKG_SHA256=25fe172f7fcdf34f2b5b02c8b997f6b88abc282956849d4af4335af23d0c4e4a

# -----------------------------------------------------------------------------
# 1) Chef base: ONE image for every Rust stage.
#
#    `cargo chef cook` compiles the dependencies and `cargo build` links
#    against them, so the two must agree on the compiler down to the patch
#    release. They previously did not: cooking ran in
#    `lukemathwalker/cargo-chef` (Debian trixie) and building in
#    `rust:<v>-bookworm`, with `target/` and `CARGO_HOME` copied between
#    them, while `rust-toolchain.toml` arrived only with the source -- so the
#    build stage installed a *third* toolchain after the dependencies had
#    already been compiled by another, then found none of them:
#
#        error[E0463]: can't find crate for `sqlx`
#
#    Deriving every Rust stage from this one base removes the cross-image
#    copy entirely: the cooked `target/` is inherited as a layer rather than
#    transplanted, and a single toolchain compiles everything.
#
#    The tag names the Debian suite because the bare `latest-rust-1` follows
#    whichever suite is newest: on trixie the binary needed GLIBC_2.38, which
#    the debian12 runtime lacks, and the image could not run at all.
# -----------------------------------------------------------------------------
FROM lukemathwalker/cargo-chef:latest-rust-1-${DEBIAN_SUITE} AS chef
WORKDIR /build
# nasm: the openh264 `source` build assembles its SIMD kernels with nasm, and
# openh264-sys2 treats a missing nasm as non-fatal -- silently falling back to
# the pure-C decoder, a decode-throughput regression against CI and bench,
# which both install it (.github/workflows/*.yml). It lives in the base so no
# descendant can compile openh264 without it.
RUN apt-get update \
    && apt-get install -y --no-install-recommends nasm \
    && rm -rf /var/lib/apt/lists/*
# The toolchain file lands BEFORE any cargo invocation: it selects the
# channel, so a stage that first meets it in `COPY . .` would change compiler
# between cooking the dependencies and building against them. A bare
# `rustup toolchain install` installs (or updates to) the latest stable it
# names, plus its components.
COPY rust-toolchain.toml ./
RUN rustup toolchain install

# -----------------------------------------------------------------------------
# 2) Plan stage: produce a recipe.json listing all dependencies. This layer is
#    cached as long as Cargo.toml / Cargo.lock don't change.
# -----------------------------------------------------------------------------
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# -----------------------------------------------------------------------------
# 2a) Cook stage: build only the dependencies. Cached while recipe.json is
#     unchanged. The build stage descends from this, so it inherits the
#     compiled dependency tree without copying it anywhere.
# -----------------------------------------------------------------------------
FROM chef AS cacher
COPY --from=planner /build/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json --features falcon-server/embed-ui

# -----------------------------------------------------------------------------
# 2b) ONNX Runtime fetch stages. Kept separate from the build so the download
#     is cached independently of the Rust compile, and so the checksum gate
#     lives in one obvious place. `--fail` matters: without it curl writes an
#     HTML error page to the tarball and the sha256 check reports a confusing
#     mismatch instead of a 404.
# -----------------------------------------------------------------------------
#     The CPU stage picks the NuGet runtime directory for the platform being
#     built (TARGETARCH, set by BuildKit), so one Dockerfile serves amd64 and
#     arm64. An architecture with no entry below fails the build rather than
#     shipping an image whose detection aborts the process on first use.
FROM debian:${DEBIAN_SUITE}-slim AS onnxruntime-cpu
ARG ONNXRUNTIME_VERSION
ARG ONNXRUNTIME_NUPKG_SHA256
ARG TARGETARCH
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl unzip \
    && rm -rf /var/lib/apt/lists/*
RUN set -eux; \
    case "${TARGETARCH:-amd64}" in \
      amd64) rid=linux-x64 ;; \
      arm64) rid=linux-arm64 ;; \
      *) echo "no ONNX Runtime build for ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    curl -fsSL --retry 3 -o /tmp/ort.nupkg \
      "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/${ONNXRUNTIME_VERSION}/microsoft.ml.onnxruntime.${ONNXRUNTIME_VERSION}.nupkg"; \
    echo "${ONNXRUNTIME_NUPKG_SHA256}  /tmp/ort.nupkg" | sha256sum -c -; \
    mkdir -p /opt/onnxruntime/lib; \
    unzip -j /tmp/ort.nupkg "runtimes/${rid}/native/*" -d /opt/onnxruntime/lib; \
    test -s /opt/onnxruntime/lib/libonnxruntime.so; \
    test -s /opt/onnxruntime/lib/libonnxruntime_providers_shared.so

# -----------------------------------------------------------------------------
# 2c) Web app stage (docs/server/ops-ui.md "Build and embedding", adr/0022).
#     It takes only the app's own tree, so a change to the Rust sources does
#     not build it again, nor a change to it the dependencies above. Its
#     output is the same on every architecture, so BuildKit runs it natively.
#     Node's major is the one mise.toml pins.
# -----------------------------------------------------------------------------
FROM --platform=${BUILDPLATFORM} node:22-${DEBIAN_SUITE}-slim AS ui
WORKDIR /ui
COPY falcon-server/ui/package.json falcon-server/ui/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY falcon-server/ui/ ./
RUN npm run build

# -----------------------------------------------------------------------------
# 3) Build stage: compile the binary on top of the cooked dependencies, with
#    the web app built above embedded in it.
#
#    FALCON_GIT_SHA reaches the compiler only when it is a commit id:
#    falcon-core reads it with `option_env!`, so an empty value would be
#    reported as an empty revision rather than an unknown one, and anything
#    else would be a claim about source that is not a commit. The ARG is
#    declared after the dependency cook, so a new commit never invalidates
#    the cooked dependency layer.
# -----------------------------------------------------------------------------
FROM cacher AS builder
ARG FALCON_GIT_SHA
COPY . .
COPY --from=ui /ui/dist falcon-server/ui/dist
RUN set -eu; \
    if [ -z "${FALCON_GIT_SHA:-}" ]; then \
      unset FALCON_GIT_SHA; \
    elif ! printf '%s' "$FALCON_GIT_SHA" | grep -Eqx '[0-9a-f]{40}'; then \
      echo "FALCON_GIT_SHA must be a full 40-hex commit id" >&2; exit 1; \
    fi; \
    cargo build --release --bin falcon --features falcon-server/embed-ui
# The bundled models (adr/0055), installed by the binary just built from the
# manifest compiled into it, so the image and `falcon models fetch` can never
# disagree on a pin. Each is verified against its SHA-256 before it is
# written; an upstream asset that changed fails the build. Only the bundled
# set: the face models' license keeps them out of the image.
RUN ./target/release/falcon models fetch --dir /build/app/models
# The data directory the runtime stage copies in with the server's owner.
RUN mkdir -p /build/app/data

# -----------------------------------------------------------------------------
# 4) Runtime stage: distroless cc with the binary, the ONNX Runtime shared
#    library, and the bundled ONNX models. The cc variant includes
#    libgcc and libstdc++, which `ort`, ONNX Runtime itself, and the C++ in
#    the dependency tree need.
#    Database migrations are embedded in the binary at compile time via
#    `sqlx::migrate!` (falcon-db/src/pool.rs), so no migration files are copied.
# -----------------------------------------------------------------------------
FROM gcr.io/distroless/cc-debian12 AS runtime
WORKDIR /app
COPY --from=builder /build/target/release/falcon /usr/local/bin/falcon
# /app/data (the database, segments and chunk spool by default) owned by
# the server's user. A named volume mounted there copies this ownership on
# first use; without it the volume is root's and the server cannot write.
# /app/models holds the bundled models, where the default model paths
# (`models/...` from WORKDIR /app) resolve, so detection works out of the
# box; owned by the server's user so `falcon models fetch` run in the
# container can add the face models.
COPY --from=builder --chown=65532:65532 /build/app/ /app/
# ONNX Runtime. Without it the binary still boots and serves, but every
# ORT-backed component -- object detection, face recognition, sound-event
# classification -- aborts the process the moment a model is configured,
# because `ort` is `load-dynamic` and panics rather than erroring when the
# library is absent. Shipping it is what makes a mounted model work.
COPY --from=onnxruntime-cpu /opt/onnxruntime/lib/ /usr/local/lib/onnxruntime/

# Log verbosity is NOT set via RUST_LOG: the process reads it only from
# `observability.log_filter` (default `info,falcon=debug`), overridable as
# FALCON_OBSERVABILITY__LOG_FILTER. See docs/core/observability.md D2.
# ORT_DYLIB_PATH is absolute and explicit rather than left to the loader:
# `ort` is `load-dynamic` and *panics* when the library is unresolvable, so
# an exact path is the difference between a clean startup abort and a
# process that dies inside a dependency. LD_LIBRARY_PATH covers the sibling
# provider libraries, which ONNX Runtime loads by bare name.
ENV FALCON_CONFIG=/etc/falcon/config.toml \
    PATH=/usr/local/bin \
    ORT_DYLIB_PATH=/usr/local/lib/onnxruntime/libonnxruntime.so \
    LD_LIBRARY_PATH=/usr/local/lib/onnxruntime

# 3000: the API, HLS and the ops UI. 9464: the ops listener (/metrics and
# the probes, server.ops_bind), unauthenticated and kept off the public edge.
EXPOSE 3000 9464
USER 65532:65532

# Liveness self-probe: distroless has no shell and no curl, so the binary
# probes its own /livez on the ops listener (exec form only). It must never
# point at /readyz: a replica that should stop taking traffic (an
# unreachable database or bucket) is not one a restart fixes, and
# restarting on it would crash-loop the server exactly when an operator
# needs it up to triage (adr/0076).
HEALTHCHECK --interval=15s --timeout=3s --start-period=30s --retries=3 \
    CMD ["/usr/local/bin/falcon", "healthcheck"]

ENTRYPOINT ["/usr/local/bin/falcon"]
CMD ["serve"]
