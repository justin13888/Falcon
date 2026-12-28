---
title: "Architecture"
status: draft
---

One binary, `falcon`, ingests cameras, records them, analyses them, and serves
the API and the web app.

```mermaid title="What talks to what"
flowchart LR
  cam[Cameras]:::external -->|RTSP, ONVIF| ingest[Ingest]:::server
  ingest --> recorder[Recorder]:::server
  ingest --> live[Live view]:::server
  ingest --> analysis[Analysis]:::server
  recorder --> store[(Footage store)]:::store
  recorder --> db[(Database)]:::store
  analysis --> db
  analysis --> alerts[Alerts]:::server
  store --> api[REST, events, HLS]:::server
  db --> api
  live --> api
  api --> edge[Reverse proxy]:::external
  edge --> client[Web app, CLI, players]:::client
  alerts --> push[Webhook, UnifiedPush, Web Push]:::external
  store -.-> replica[(Off-site replica)]:::store
```

- **Recording never waits.** Live view and analysis get their own copy of the
  frames. When they fall behind they lose frames, and the recorder does not.
- **Each camera stands alone.** A crash in one camera's task restarts that
  task. The others go on.
- **Two stores.** The database (SQLite or PostgreSQL) holds the index, the
  settings and the wrapped data keys. The footage store (a filesystem or S3)
  holds sealed chunks. A backup needs both, and the master key.
- **Settings live in the database.** The configuration file holds only what is
  needed to reach it.

## Crates

| Crate | Does |
| --- | --- |
| `falcon-core` | identifiers, clock, configuration, event bus, metrics, the traits the others meet at |
| `falcon-media` | frames, H.264 and H.265 parsing, the fMP4 muxer |
| `falcon-ingest` | RTSP, ONVIF, discovery, talk-back |
| `falcon-storage` | filesystem and S3 stores, encryption, replicas, store identity |
| `falcon-db` | the database: migrations and repositories |
| `falcon-record` | recorder, camera supervision, retention, replication |
| `falcon-vision` | motion, detection, tracking, faces, plates, sounds |
| `falcon-alerts` | alert rules, faults, delivery |
| `falcon-live` | live HLS, playback, clip export |
| `falcon-api` | the HTTP API and authentication |
| `falcon-client` | the Rust client generated from the API description |
| `falcon-cli` | operator commands |
| `falcon-server` | wires them into the binary, and holds the web app |

`falcon-core`, `falcon-media` and `falcon-client` depend on no other crate
here. The rest depend only on what
`falcon-server/tests/topology.rs` lists; that test fails on any other edge.
Each crate's design is in its rustdoc: `cargo doc --workspace --no-deps --open`.
