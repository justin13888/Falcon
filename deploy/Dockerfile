## Falcon container image. Multi-stage build: cargo-chef for dependency
## caching, then a build stage, then a distroless runtime image.
##
## Two published variants share the planner/cacher stages and differ only in
## the build features and the runtime base (docs/operations/deployment.md D7):
##   docker build -f deploy/Dockerfile .                      -> falcon:X.Y.Z       (CPU, distroless, default)
##   docker build -f deploy/Dockerfile --target runtime-cuda . -> falcon:X.Y.Z-cuda (CUDA runtime, NVDEC + CUDA EP)

ARG RUST_VERSION=1.90
# The Debian suite, WITHOUT any variant suffix, because the two image
# families this file pulls from spell their variants differently: `debian`
# tags slim as `<suite>-slim`, `rust` as `<version>-slim-<suite>`. Baking a
# suffix into this value is what produced `rust:1.90-bookworm-slim` -- a tag
# that does not exist on Docker Hub -- so the whole image failed to build.
# The suffix belongs at each point of use.
#
# The build stages take the FULL rust image, not `-slim`: four dependencies
# compile C (aws-lc-sys, ring, openh264-sys2, libsqlite3-sys) and the slim
# variant ships no C toolchain. It is also what `lukemathwalker/cargo-chef`
# is built from, so the `target`/`CARGO_HOME` this file copies out of the
# cacher come from a matching environment. Nothing from these stages reaches
# a runtime image, so their size is build-time cost only.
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
# 1.22.x is not a preference: ort 2.0.0-rc.10 pins ORT_API_VERSION = 22 and
# panics outright on an older minor. Bump this only together with `ort`.
ARG ONNXRUNTIME_VERSION=1.22.0
# Digests are of the upstream release tarballs, verified by download; the
# CUDA image takes the `-gpu` build because only it carries
# libonnxruntime_providers_cuda.so, which the `cuda` feature's execution
# provider needs at runtime.
ARG ONNXRUNTIME_SHA256=8344d55f93d5bc5021ce342db50f62079daf39aaafb5d311a451846228be49b3
ARG ONNXRUNTIME_GPU_SHA256=2a19dbfa403672ec27378c3d40a68f793ac7a6327712cd0e8240a86be2b10c55

# -----------------------------------------------------------------------------
# 1) Plan stage: produce a recipe.json listing all dependencies. This layer is
#    cached as long as Cargo.toml / Cargo.lock don't change.
# -----------------------------------------------------------------------------
FROM lukemathwalker/cargo-chef:latest-rust-${RUST_VERSION} AS planner
WORKDIR /build
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# -----------------------------------------------------------------------------
# 2) Cook stage: build only the dependencies. Cached when recipe.json doesn't
#    change.
# -----------------------------------------------------------------------------
FROM lukemathwalker/cargo-chef:latest-rust-${RUST_VERSION} AS cacher
WORKDIR /build
# Build deps for the libonnxruntime + sqlx requires libsqlite + reqsign-ish
# native bits; we keep the build image with the standard cargo-chef base.
# nasm: the openh264 `source` build assembles its SIMD kernels with nasm;
# openh264-sys2 treats a missing nasm as non-fatal and silently falls back to
# the pure-C decoder — a silent decode-throughput regression vs CI/bench,
# which install nasm (.github/workflows/*.yml).
RUN apt-get update \
    && apt-get install -y --no-install-recommends nasm \
    && rm -rf /var/lib/apt/lists/*
COPY --from=planner /build/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json

# -----------------------------------------------------------------------------
# 2b) ONNX Runtime fetch stages. Kept separate from the build so the download
#     is cached independently of the Rust compile, and so the checksum gate
#     lives in one obvious place. `--fail` matters: without it curl writes an
#     HTML error page to the tarball and the sha256 check reports a confusing
#     mismatch instead of a 404.
# -----------------------------------------------------------------------------
FROM debian:${DEBIAN_SUITE}-slim AS onnxruntime-cpu
ARG ONNXRUNTIME_VERSION
ARG ONNXRUNTIME_SHA256
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
RUN set -eux; \
    curl -fsSL --retry 3 -o /tmp/ort.tgz \
      "https://github.com/microsoft/onnxruntime/releases/download/v${ONNXRUNTIME_VERSION}/onnxruntime-linux-x64-${ONNXRUNTIME_VERSION}.tgz"; \
    echo "${ONNXRUNTIME_SHA256}  /tmp/ort.tgz" | sha256sum -c -; \
    mkdir -p /opt/onnxruntime; \
    tar -xzf /tmp/ort.tgz -C /opt/onnxruntime --strip-components=1; \
    test -f /opt/onnxruntime/lib/libonnxruntime.so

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
# 3) Build stage: compile the binary. There is deliberately NO node stage: the
#    web frontend's production build (falcon-server/ui/dist) is committed to
#    the repository and embedded by `include_dir!` at cargo build time
#    (docs/server/ops-ui.md "Build and embedding"); CI rebuilds the bundle
#    from source and fails when the committed dist has drifted.
# -----------------------------------------------------------------------------
FROM rust:${RUST_VERSION}-${DEBIAN_SUITE} AS builder
WORKDIR /build
# nasm for the same reason as the cacher stage: a rebuild of openh264 here
# (e.g. on a cache miss) must never silently produce the slow pure-C decoder.
RUN apt-get update \
    && apt-get install -y --no-install-recommends nasm \
    && rm -rf /var/lib/apt/lists/*
COPY --from=cacher /build/target target
COPY --from=cacher /usr/local/cargo /usr/local/cargo
COPY . .
RUN cargo build --release --bin falcon

# -----------------------------------------------------------------------------
# 3b) CUDA build stage: same sources, built with `--features cuda` (ort CUDA
#     EP registration + the NVDEC decode probe/backend, falcon-cv `nvdec`).
#     The feature is runtime-dlopen only (cudarc dynamic-loading, ort
#     load-dynamic), so this stage needs no CUDA SDK — only the runtime image
#     and the host driver differ (docs/cv/pipeline.md D8).
# -----------------------------------------------------------------------------
FROM rust:${RUST_VERSION}-${DEBIAN_SUITE} AS builder-cuda
WORKDIR /build
# nasm for the same reason the CPU builder installs it: on a cache miss
# openh264-sys2 treats a missing nasm as non-fatal and silently falls back to
# the pure-C decoder. The CUDA image decodes H.264 on the CPU backend too
# (NVDEC has no session engine yet, docs/cv/pipeline.md V4), so it is exactly
# as exposed to that regression as the CPU image.
RUN apt-get update \
    && apt-get install -y --no-install-recommends nasm \
    && rm -rf /var/lib/apt/lists/*
COPY --from=cacher /build/target target
COPY --from=cacher /usr/local/cargo /usr/local/cargo
COPY . .
RUN cargo build --release --bin falcon --features cuda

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
#    libgcc and libstdc++, which `ort`, ONNX Runtime itself, and `chrono`
#    need.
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
