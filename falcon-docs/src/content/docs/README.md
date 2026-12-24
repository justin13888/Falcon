---
title: "Falcon documentation"
status: draft
---

This directory is the **single source of truth** for Falcon's design and
architecture. Each document exclusively owns a slice of the codebase: the
files it names in its **Owns:** line are specified by that document and no
other. If code and its owning document disagree, the document wins — either
the code is wrong (see the deviation register) or the document must be
changed *first*, in the same PR.

The companion file [`SLICES.md`](https://github.com/justin13888/Falcon/blob/master/SLICES.md) at the repository root maps
every place where today's code deviates from these documents onto concrete,
ordered work slices.

## How each document is structured

```markdown
# <Component name>

**Owns:** <exclusive file list>
**Related:** <links to sibling docs>

## Purpose            — why this component exists (2–4 sentences)
## Design             — the target design: types, traits, dataflow,
                        byte formats, constants, exact values
## Decisions          — D1, D2, …  each decision, its rationale, and
                        the alternatives that were rejected
## Assumptions        — A1, A2, …  what the component assumes about
                        its environment
## Current deviations — V1, V2, …  where the code as of today differs
                        from Design; each is discharged by a slice
                        in SLICES.md
```

Conventions:

- **Design sections describe the target system**, not necessarily what is
  implemented today. Anything unimplemented or divergent is listed under
  *Current deviations* — so a reader always knows exactly where reality
  stands.
- **Pin, don't paraphrase.** Constants, byte layouts, metric names, config
  keys, SQL, thresholds, and route paths are stated literally. Where a value
  is pinned from existing code, the doc cites `file:line` (line numbers are
  as of the commit that introduced the doc; treat them as hints, the file
  path as the contract).
- **Stable IDs.** Decisions, assumptions, and deviations are referenced
  globally as `<doc-path> <ID>`, e.g. `storage/encryption.md D3` or
  `stream/hls.md V5`. PRs and SLICES.md use these IDs.
- Cross-references use relative links, e.g. `[event bus](core/event-bus.md)`.

## Reading order

Start with [architecture.md](architecture.md) for the system-level picture,
then [philosophy.md](philosophy.md) for the design tenets behind it, then
[configuration.md](configuration.md) for the config surface everything
else refers to. After that, documents are self-contained.

For a cross-cutting view of the product, see the
[feature inventory](feature-inventory.md), which distinguishes implemented,
partial, planned, and absent capabilities. The companion
[market analysis](market-analysis.md) compares Falcon's AI and hosting profile
with Frigate, Blue Iris, and Shinobi.

Operators preparing a deployment should also read
[operations/host-setup.md](operations/host-setup.md) for sizing, filesystem
choice, and disk layout before provisioning hardware, and
[operations/backup-restore.md](operations/backup-restore.md) for the failure
model and reliability targets. [cameras/tested.md](cameras/tested.md) is a
community-maintained data table rather than a design document; entries reach
it only through the verified workflow in
[operations/camera-compatibility.md](operations/camera-compatibility.md).

The feature inventory and market analysis are dated snapshots that own no
source files, so the
change-the-owning-doc rule never forces them to update. When a SLICES.md
slice lands that changes a capability they describe, re-verify the affected
rows in the same PR (or as part of the slice's doc commit) and refresh the
review date.

## Ownership index

Every source file in the workspace appears in **exactly one** document's
Owns line. This table is the authoritative map.

| Document | Owns |
|---|---|
| [architecture.md](architecture.md) | `falcon-core/src/lib.rs`, `falcon-storage/src/lib.rs`, `falcon-db/src/lib.rs`, `falcon-stream/src/lib.rs`, `falcon-cv/src/lib.rs`, `falcon-api/src/lib.rs` (crate layering + public surfaces) |
| [philosophy.md](philosophy.md) | workspace design tenets + dependency policy (conventions, no source files) |
| [configuration.md](configuration.md) | `falcon-core/src/config.rs`, `falcon-core/src/zones.rs`, `deploy/falcon.example.toml` |
| [core/ids-and-time.md](core/ids-and-time.md) | `falcon-core/src/ids.rs`, `falcon-core/src/clock.rs` |
| [core/event-bus.md](core/event-bus.md) | `falcon-core/src/event_bus.rs` |
| [core/observability.md](core/observability.md) | `falcon-core/src/observability.rs` + the workspace metrics catalog |
| [api/http.md](api/http.md) (build identity) | `falcon-core/src/build_info.rs` — the AGPL-3.0 s13 source offer served at `GET /version`; listed here because the module lives in `falcon-core` while the surface it exists for is owned by [api/http.md](api/http.md) |
| [core/recording-cursor.md](core/recording-cursor.md) | `falcon-core/src/recording_cursor.rs` — the read-only edge letting analysis events name their footage |
| [core/shutdown.md](core/shutdown.md) | `falcon-core/src/shutdown.rs` |
| [core/errors.md](core/errors.md) | `falcon-core/src/error.rs` + workspace error-taxonomy conventions |
| [storage/interface.md](storage/interface.md) | `falcon-storage/src/storage.rs`, `falcon-storage/src/error.rs`, `falcon-storage/src/disk.rs` |
| [storage/backends.md](storage/backends.md) | `falcon-storage/src/backend.rs` |
| [storage/redundancy.md](storage/redundancy.md) | `falcon-storage/src/redundant.rs` |
| [storage/identity.md](storage/identity.md) | `falcon-storage/src/identity.rs`, `falcon-server/src/store.rs` |
| [storage/encryption.md](storage/encryption.md) | `falcon-storage/src/encryption.rs`, `falcon-storage/src/key_vault.rs`, `falcon-storage/src/encrypted.rs` |
| [db/schema.md](db/schema.md) | `falcon-db/migrations/sqlite/*.sql`, `falcon-db/src/types.rs` |
| [db/repositories.md](db/repositories.md) | `falcon-db/src/pool.rs`, `falcon-db/src/error.rs`, `falcon-db/src/repositories.rs`, `falcon-db/src/repositories/*.rs` |
| [stream/ingest.md](stream/ingest.md) | `falcon-stream/src/frame.rs`, `falcon-stream/src/ingest.rs` (+ `ingest/h265.rs`, `ingest/tests.rs`), `falcon-stream/src/error.rs` |
| [stream/recording.md](stream/recording.md) | `falcon-stream/src/recorder.rs`, `falcon-stream/src/motion.rs` (+ `motion/luma.rs`, `motion/onvif.rs`, `motion/tests.rs`), `falcon-stream/src/muxer.rs` (+ `muxer/hevc.rs`) |
| [stream/keyframes.md](stream/keyframes.md) | `falcon-stream/src/keyframe.rs`, `falcon-stream/src/pipeline.rs` |
| [stream/hls.md](stream/hls.md) | `falcon-stream/src/hls.rs` |
| [stream/retention.md](stream/retention.md) | `falcon-stream/src/retention.rs`, `falcon-stream/src/orphan.rs` |
| [stream/supervision.md](stream/supervision.md) | `falcon-stream/src/supervisor.rs` |
| [stream/onvif.md](stream/onvif.md) | `falcon-stream/src/onvif.rs`, `falcon-stream/src/onvif/*.rs` |
| [stream/probe.md](stream/probe.md) | `falcon-stream/src/probe.rs`, `falcon-stream/src/probe/*.rs` |
| [cv/pipeline.md](cv/pipeline.md) | `falcon-cv/src/scheduler.rs`, `falcon-cv/src/decoder.rs` + `falcon-cv/src/decoder/`, `falcon-cv/src/deferred.rs`, `falcon-cv/src/error.rs` |
| [cv/detection.md](cv/detection.md) | `falcon-cv/src/detector.rs`, `falcon-cv/src/ort_yolo.rs`, `falcon-cv/src/coco.rs`, `falcon-cv/src/image_ops.rs`, `falcon-cv/tests/ort_yolo_inference.rs` |
| [cv/face.md](cv/face.md) | `falcon-cv/src/face.rs`, `falcon-cv/src/ort_retinaface.rs`, `falcon-cv/src/ort_arcface.rs`, `falcon-cv/src/matcher.rs`, `falcon-cv/tests/ort_retinaface_arcface.rs` |
| [cv/models.md](cv/models.md) | `falcon-cv/src/model_store.rs` |
| [cv/audio.md](cv/audio.md) | `falcon-cv/src/audio.rs`, `falcon-cv/src/ort_yamnet.rs`, `falcon-cv/src/pcm.rs`, `falcon-cv/tests/ort_yamnet_inference.rs` |
| [api/graphql.md](api/graphql.md) | `falcon-api/src/schema.rs`, `falcon-api/src/types.rs`, `falcon-api/src/scalars.rs`, `falcon-api/src/context.rs`, `falcon-api/src/discovery.rs` |
| [api/auth.md](api/auth.md) | `falcon-api/src/auth.rs` |
| [api/http.md](api/http.md) | `falcon-api/src/routes.rs`, `falcon-api/src/error.rs` |
| [server/wiring.md](server/wiring.md) | `falcon-server/src/wiring.rs`, `falcon-server/src/camera_registry.rs`, `falcon-server/src/discovery_backend.rs` |
| [server/ops-ui.md](server/ops-ui.md) | `falcon-server/src/ui.rs`, `falcon-server/ui/**` (the Vite + Svelte + TypeScript frontend source tree with its npm `package-lock.json`, the SHA-256-pinned vendored assets under `falcon-server/ui/vendor/`, the installable app's files under `falcon-server/ui/pwa/` and the browser tests under `falcon-server/ui/e2e/`; the build output under `falcon-server/ui/dist/` is not committed), `deploy/e2e/**` |
| [server/runtime.md](server/runtime.md) | `falcon-server/src/main.rs`, `falcon-server/src/cli.rs`, `falcon-server/src/signal.rs`, `falcon-server/src/discover.rs`, `falcon-server/src/discover/*.rs` |
| [operations/deployment.md](operations/deployment.md) | `deploy/Dockerfile`, `deploy/helm/falcon/*`, `deploy/compose.yaml`, `deploy/dev/*`, root `Cargo.toml` (profiles/lints/deps), `rust-toolchain.toml`, `.cargo/config.toml`, `.github/workflows/{ci,pr-title,master,release-pr,release}.yml`, `.github/ci/*`, `mise.toml` |
| [operations/testing.md](operations/testing.md) | `testkit/src/*.rs`, every crate's `examples/*.rs`, `falcon-api/tests/*.rs`, `falcon-server/tests/*.rs`, `falcon-stream/tests/*.rs`, `falcon-stream/src/test_helpers.rs` + workspace testing conventions |
| [operations/reverse-proxy.md](operations/reverse-proxy.md) | `deploy/Caddyfile` (the compose edge) + operator guidance: fronting Falcon with a proxy or an ingress |
| [operations/benchmarks.md](operations/benchmarks.md) | `falcon-bench/*`, `.github/workflows/nightly.yml` |
| [operations/backup-restore.md](operations/backup-restore.md) | operator guidance: backup/restore + failure model + reliability targets (no source files) |
| [operations/host-setup.md](operations/host-setup.md) | operator guidance: host sizing, filesystem choice, disk layout, encryption posture (no source files) |
| [operations/camera-compatibility.md](operations/camera-compatibility.md) | operator and community guidance: the tested-camera program, report format, anti-fraud rules (no source files) |
| [cameras/tested.md](cameras/tested.md) | the tested-camera data table (no source files) |
| [reference/camera-report-v2.md](reference/camera-report-v2.md) | `falcon-cli/src/doctor.rs`, `falcon-cli/src/doctor/*.rs`, `falcon-cli/tests/doctor_fixtures.rs` |

## Keeping the docs true

- A PR that changes owned code must update the owning doc in the same PR
  (or state why no doc change is needed).
- A PR that discharges a deviation removes the `V<n>` entry from the doc and
  checks off the corresponding slice in `SLICES.md`. Deviation numbers are
  never reused.
- New source files must be added to exactly one doc's Owns line and to the
  table above.
