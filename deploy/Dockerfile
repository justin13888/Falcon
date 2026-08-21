## Falcon container image. Multi-stage build: cargo-chef for dependency
## caching, then a build stage, then a distroless runtime image.

ARG RUST_VERSION=1.90
ARG DEBIAN_VERSION=bookworm-slim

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
# 3) Build stage: compile the binary.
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
ENTRYPOINT ["/usr/local/bin/falcon"]
CMD ["serve"]
