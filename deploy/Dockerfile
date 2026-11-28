## Falcon container image. Multi-stage build: cargo-chef for dependency
## caching, then a build stage, then a distroless runtime image.
##
## Two published variants share the planner/cacher stages and differ only in
## the build features and the runtime base (docs/operations/deployment.md D7):
##   docker build -f deploy/Dockerfile .                      -> falcon:X.Y.Z       (CPU, distroless, default)
##   docker build -f deploy/Dockerfile --target runtime-cuda . -> falcon:X.Y.Z-cuda (CUDA runtime, NVDEC + CUDA EP)
##
## The CPU image builds for linux/amd64 and linux/arm64 (each natively, on a
## runner of that architecture); the CUDA image is linux/amd64 only.
##
## Pass `--build-arg FALCON_GIT_SHA=$(git rev-parse HEAD)` so `GET /version`
## names the exact commit (falcon-core build_info); without it the revision
## is reported as unknown, never guessed.

# Debian suite for the ONNX Runtime fetch stages, WITHOUT a variant suffix:
# `debian` tags slim as `<suite>-slim`. It was previously spelled
# `bookworm-slim` and interpolated into `rust:<version>-<suffix>` as well,
# producing `rust:1.90-bookworm-slim` -- a tag that has never existed on
# Docker Hub, so the image could not build at all. The Rust stages no longer
# reference it: they all descend from the cargo-chef base (stage 1).
ARG DEBIAN_SUITE=bookworm
# CUDA runtime for the -cuda variant. 12.6 matches the cudarc `cuda-12060`
# bindings pinned in the workspace manifest; the host driver must be at least
# as new as this runtime (deployment.md A4).
ARG CUDA_VERSION=12.6.3
# ONNX Runtime for the `ort` crate. `ort` is built `load-dynamic`
# (workspace manifest), so it dlopens libonnxruntime at *runtime* -- the
# binary carries no copy and the runtime images must supply one, or every
# ORT-backed component (object detection, face recognition, sound-event
# classification) aborts the process on first use.
#
# 1.22.x is not a preference: the workspace builds `ort` with its `api-22`
# feature, so it requires ORT_API_VERSION 22 and refuses an older minor.
# Bump this only together with that feature.
ARG ONNXRUNTIME_VERSION=1.22.0
# The CPU image takes the library from Microsoft's NuGet package
# (Microsoft.ML.OnnxRuntime), because that one immutable artefact carries
# both the linux-x64 and the linux-arm64 builds under one digest, which is
# what a multi-arch image needs. The CUDA image takes the upstream `-gpu`
# release tarball, because only it carries libonnxruntime_providers_cuda.so,
# which the `cuda` feature's execution provider needs at runtime. Digests are
# of those artefacts, verified by download.
ARG ONNXRUNTIME_NUPKG_SHA256=d571e63a2329baacb713f441e65ad75284de354db6e1ac435fe4bebbb417986a
ARG ONNXRUNTIME_GPU_SHA256=2a19dbfa403672ec27378c3d40a68f793ac7a6327712cd0e8240a86be2b10c55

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
# -----------------------------------------------------------------------------
FROM lukemathwalker/cargo-chef:latest-rust-1 AS chef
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
#     unchanged. Both build stages descend from this, so they share one
#     compiled dependency tree without copying it anywhere.
# -----------------------------------------------------------------------------
FROM chef AS cacher
COPY --from=planner /build/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json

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

FROM debian:${DEBIAN_SUITE}-slim AS onnxruntime-gpu
ARG ONNXRUNTIME_VERSION
ARG ONNXRUNTIME_GPU_SHA256
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
RUN set -eux; \
    curl -fsSL --retry 3 -o /tmp/ort.tgz \
      "https://github.com/microsoft/onnxruntime/releases/download/v${ONNXRUNTIME_VERSION}/onnxruntime-linux-x64-gpu-${ONNXRUNTIME_VERSION}.tgz"; \
    echo "${ONNXRUNTIME_GPU_SHA256}  /tmp/ort.tgz" | sha256sum -c -; \
    mkdir -p /opt/onnxruntime; \
    tar -xzf /tmp/ort.tgz -C /opt/onnxruntime --strip-components=1; \
    test -f /opt/onnxruntime/lib/libonnxruntime_providers_cuda.so

# -----------------------------------------------------------------------------
# 3) Build stage: compile the binary on top of the cooked dependencies. There
#    is deliberately NO node stage: the web frontend's production build
#    (falcon-server/ui/dist) is committed to the repository and embedded by
#    `include_dir!` at cargo build time (docs/server/ops-ui.md "Build and
#    embedding"); CI rebuilds the bundle from source and fails when the
#    committed dist has drifted.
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
RUN set -eu; \
    if [ -z "${FALCON_GIT_SHA:-}" ]; then \
      unset FALCON_GIT_SHA; \
    elif ! printf '%s' "$FALCON_GIT_SHA" | grep -Eqx '[0-9a-f]{40}'; then \
      echo "FALCON_GIT_SHA must be a full 40-hex commit id" >&2; exit 1; \
    fi; \
    cargo build --release --bin falcon

# -----------------------------------------------------------------------------
# 3b) CUDA build stage: same sources, built with `--features cuda` (ort CUDA
#     EP registration + the NVDEC decode probe/backend, falcon-vision `nvdec`).
#     The feature is runtime-dlopen only (cudarc dynamic-loading, ort
#     load-dynamic), so this stage needs no CUDA SDK -- only the runtime image
#     and the host driver differ (docs/cv/pipeline.md D8). The cooked tree
#     covers the default features; `cuda`-only dependencies compile here.
#     FALCON_GIT_SHA follows the same rule as the CPU build stage.
# -----------------------------------------------------------------------------
FROM cacher AS builder-cuda
ARG FALCON_GIT_SHA
COPY . .
RUN set -eu; \
    if [ -z "${FALCON_GIT_SHA:-}" ]; then \
      unset FALCON_GIT_SHA; \
    elif ! printf '%s' "$FALCON_GIT_SHA" | grep -Eqx '[0-9a-f]{40}'; then \
      echo "FALCON_GIT_SHA must be a full 40-hex commit id" >&2; exit 1; \
    fi; \
    cargo build --release --bin falcon --features cuda

# -----------------------------------------------------------------------------
# 4b) CUDA runtime stage (falcon:X.Y.Z-cuda): NVIDIA's CUDA runtime image so
#     NVDEC and the CUDA execution provider have their userspace libraries.
#     Opt-in and much larger than the distroless default — an installation
#     without a GPU should not run it (docs/operations/deployment.md D7).
#     Host prerequisites: NVIDIA kernel driver + NVIDIA Container Toolkit +
#     a device reservation with the `video` capability (NVDEC lives behind
#     it, not behind `gpu` alone).
#     Built only with `--target runtime-cuda`; the default target below stays
#     the CPU image.
# -----------------------------------------------------------------------------
FROM nvidia/cuda:${CUDA_VERSION}-runtime-ubuntu22.04 AS runtime-cuda
WORKDIR /app
COPY --from=builder-cuda /build/target/release/falcon /usr/local/bin/falcon
# The GPU ONNX Runtime build: libonnxruntime.so plus the CUDA execution
# provider the `cuda` feature registers.
COPY --from=onnxruntime-gpu /opt/onnxruntime/lib/ /usr/local/lib/onnxruntime/

# Same runtime contract as the default image: config path via FALCON_CONFIG,
# log filter from config only (never RUST_LOG), nonroot numeric user.
# ORT_DYLIB_PATH is absolute and explicit rather than left to the loader:
# `ort` is `load-dynamic` and *panics* when the library is unresolvable, so
# an exact path is the difference between a clean startup abort and a
# process that dies inside a dependency. LD_LIBRARY_PATH covers the sibling
# provider libraries, which ONNX Runtime loads by bare name.
ENV FALCON_CONFIG=/etc/falcon/config.toml \
    ORT_DYLIB_PATH=/usr/local/lib/onnxruntime/libonnxruntime.so \
    LD_LIBRARY_PATH=/usr/local/lib/onnxruntime
EXPOSE 3000
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/falcon"]
CMD ["serve"]

# -----------------------------------------------------------------------------
# 4) Runtime stage: distroless cc with the binary, the ONNX Runtime shared
#    library, and (later) vendored ONNX models. The cc variant includes
#    libgcc and libstdc++, which `ort`, ONNX Runtime itself, and the C++ in
#    the dependency tree need.
#    Database migrations are embedded in the binary at compile time via
#    `sqlx::migrate!` (falcon-db/src/pool.rs), so no migration files are copied.
# -----------------------------------------------------------------------------
FROM gcr.io/distroless/cc-debian12 AS runtime
WORKDIR /app
COPY --from=builder /build/target/release/falcon /usr/local/bin/falcon
# ONNX Runtime. Without it the binary still boots and serves, but every
# ORT-backed component -- object detection, face recognition, sound-event
# classification -- aborts the process the moment a model is configured,
# because `ort` is `load-dynamic` and panics rather than erroring when the
# library is absent. Shipping it is what makes a mounted model work.
COPY --from=onnxruntime-cpu /opt/onnxruntime/lib/ /usr/local/lib/onnxruntime/
# Optional: copy vendored ONNX models here when they're produced by CI.
# COPY models /app/models

# Log verbosity is NOT set via RUST_LOG: the process reads it only from
# `observability.log_filter` (default `info,falcon=debug`), overridable as
# FALCON_OBSERVABILITY__LOG_FILTER. See docs/core/observability.md D2.
ENV FALCON_CONFIG=/etc/falcon/config.toml \
    PATH=/usr/local/bin \
    ORT_DYLIB_PATH=/usr/local/lib/onnxruntime/libonnxruntime.so \
    LD_LIBRARY_PATH=/usr/local/lib/onnxruntime

EXPOSE 3000
USER 65532:65532

# Liveness self-probe: distroless has no shell and no curl, so the binary
# probes its own /health/live (exec form only). It must never point at
# /health/ready — readiness is an alert channel, not a kill switch
# (docs/operations/deployment.md D5): a full disk degrades readiness while
# recording continues, and restarting on it would crash-loop the server
# exactly when an operator needs it up to triage.
HEALTHCHECK --interval=15s --timeout=3s --start-period=30s --retries=3 \
    CMD ["/usr/local/bin/falcon", "healthcheck"]

ENTRYPOINT ["/usr/local/bin/falcon"]
CMD ["serve"]
