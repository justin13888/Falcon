# Falcon

A modern, state-of-the-art, open surveillance system with a high-performance GraphQL API.

## Why another surveillance system?

We need something that feels modern, up-to-date and undisputedly robust. Home surveillance software is nothing new nor is the technology but Falcon is a solution that is built with proven technologies, fault-tolerance, and state-of-the-art features.

## GraphQL API

Falcon includes a high-performance GraphQL server built with Rust, Axum, and async-graphql.

### Quick Start

1. Run the server:

   ```bash
   cargo run
   ```

2. Open your browser and visit:

   - Server health check: <http://localhost:3001/health>
   - GraphQL Playground: <http://localhost:3001/playground>
   - GraphQL endpoint: <http://localhost:3001/graphql>

### API Endpoints

- `GET /` - Health check endpoint
- `GET /health` - Health check endpoint  
- `POST /graphql` - GraphQL endpoint
- `GET /playground` - GraphQL Playground interface

## Features

- [ ] **99.99% uptime**: The server is designed to be highly available and fault-tolerant (assuming you have power and OS is working). If it started, it should stasy up. It has multiple fallback mechanisms, automatic recovery, and production-grade logging/monitoring.
- [ ] **Modern video processing**: Falcon has all the standard deep-learning based video processing features, such as person/object detection, face recognition. Models are regularly updated as new architectures and datasets are developed.
- [ ] **Protocol support**: Falcon efficiently supports several streams as long it is RTSP or HTTP.
- [ ] **Redundant Data Streaming**: Automatically stream data to multiple storage locations with fallback. Maximum 10-second failure tolerance.
- [ ] **Video transcoding**: Transcode video streams to different formats and resolutions on-the-fly (H.264, H.265, AV1).
- [ ] **Data Encryption**: All data can optionally be encrypted-at-rest.
- [ ] **Monitoring Integration**: Falcon is integrated with Prometheus and OTEL tracing for observability.
- [ ] **OIDC Authentication**: Falcon supports OpenID Connect for industry-standard authentication.

<!-- TODO: Finish feature list and verify all the features are implemented -->

## Installation

Falcon consists of both a server and some options for clients. The server is a GraphQL server written in [Rust](https://www.rust-lang.org/) and for clients, most are recommended to use the web app/[PWA](https://web.dev/progressive-web-apps/).

The server could be built as a binary but we distribute it as a OCI container image which runs on any container runtime like Docker, Podman, etc. Considering the convenience of isolating all the system dependencies, there are no significant downsides (e.g. negligible performance overhead) to a container compared to a compiled binary. If you need the server to be compiled to specific targets/hardware, refer to the [Development](#development) section for self-compilation.

<!-- TODO -->

## Usage

<!-- TODO -->

## Development

- Prerequisite: You use a glibc-based Linux distribution (e.g. Ubuntu, Fedora, Arch). You're on your own for system API support otherwise.
- Hardware:
  - CPU: x86_64 or ARM64
  - RAM: 4GB minimum
  - Storage: As much as needed for recordings
  - GPU/NPU: Optional, but recommended for video processing
- Install Rust toolchain via [rustup](https://rustup.rs/)
- Install Bun via [bun.sh](https://bun.sh/)
- Clone the repository

```bash
cargo build

bun install
bun dev
```

### Roadmap

The project is in active development and the following features are planned for future releases:

- [ ] Multi-stream recording (e.g. high/low resolution, day/night mode)

### Unplanned Features

There are a few features that have been intentionally left out due to complexity or lack of requirement. These include:

- Load balancing across multiple processing nodes
  - Related: Primary-secondary failover (could make sense but most people's network aren't redundant either)
- Distributed storage and snapshotting
- WebRTC streaming
  - Related: RTSP/RTMP support (could be added later)

## License

This project is licensed under [AGPL-3.0](LICENSE).
