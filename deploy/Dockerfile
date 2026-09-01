## Falcon container image. Multi-stage build: cargo-chef for dependency
## caching, then a build stage, then a distroless runtime image.
##
## Two published variants share the planner/cacher stages and differ only in
## the build features and the runtime base (docs/operations/deployment.md D7):
##   docker build -f deploy/Dockerfile .                      -> falcon:X.Y.Z       (CPU, distroless, default)
##   docker build -f deploy/Dockerfile --target runtime-cuda . -> falcon:X.Y.Z-cuda (CUDA runtime, NVDEC + CUDA EP)

ARG RUST_VERSION=1.90
ARG DEBIAN_VERSION=bookworm-slim
# CUDA runtime for the -cuda variant. 12.6 matches the cudarc `cuda-12060`
# bindings pinned in the workspace manifest; the host driver must be at least
# as new as this runtime (deployment.md A4).
ARG CUDA_VERSION=12.6.3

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
# 3) Build stage: compile the binary. There is deliberately NO node stage: the
#    web frontend's production build (falcon-server/ui/dist) is committed to
#    the repository and embedded by `include_dir!` at cargo build time
#    (docs/server/ops-ui.md "Build and embedding"); CI rebuilds the bundle
#    from source and fails when the committed dist has drifted.
# -----------------------------------------------------------------------------
FROM rust:${RUST_VERSION}-${DEBIAN_VERSION} AS builder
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
FROM rust:${RUST_VERSION}-${DEBIAN_VERSION} AS builder-cuda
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

# Same runtime contract as the default image: config path via FALCON_CONFIG,
# log filter from config only (never RUST_LOG), nonroot numeric user.
ENV FALCON_CONFIG=/etc/falcon/config.toml
EXPOSE 3000
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/falcon"]
CMD ["serve"]

# -----------------------------------------------------------------------------
# 4) Runtime stage: distroless cc with just the binary + (later) vendored ONNX
#    models. The cc variant includes libgcc which `ort` and `chrono` need.
#    Database migrations are embedded in the binary at compile time via
#    `sqlx::migrate!` (falcon-db/src/pool.rs), so no migration files are copied.
# -----------------------------------------------------------------------------
FROM gcr.io/distroless/cc-debian12 AS runtime
WORKDIR /app
COPY --from=builder /build/target/release/falcon /usr/local/bin/falcon
# Optional: copy vendored ONNX models here when they're produced by CI.
# COPY models /app/models

# Log verbosity is NOT set via RUST_LOG: the process reads it only from
# `observability.log_filter` (default `info,falcon=debug`), overridable as
# FALCON_OBSERVABILITY__LOG_FILTER. See docs/core/observability.md D2.
ENV FALCON_CONFIG=/etc/falcon/config.toml \
    PATH=/usr/local/bin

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
