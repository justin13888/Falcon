---
title: "Falcon feature inventory"
status: draft
---

This inventory separates what Falcon does today from documented targets and
known gaps. That distinction matters because the design documents describe the
target system, while source code determines whether a feature is operational.
The review covers the repository as of 2026-09-01.

## Status key

| Status | Meaning |
|---|---|
| **Implemented** | A production code path exists and is wired into the server. |
| **Partial** | A usable path exists, but an important part is approximate, optional, or not packaged for deployment. |
| **Planned** | The repository explicitly describes the feature as future or a stretch goal. |
| **Not implemented** | Documentation implies the capability, but no corresponding runtime path exists. |

## Runtime and configuration

| Feature | Status | Concrete behavior and evidence |
|---|---|---|
| Single-binary server | **Implemented** | One multi-threaded Tokio process composes ingest, storage, metadata, CV, HLS, API, and background jobs (`falcon-server/src/main.rs`, `falcon-server/src/wiring.rs`; [architecture](architecture.md)). |
| Operational CLI | **Implemented** | `serve`, `migrate`, `config-validate`, `generate-key`, `healthcheck`, and `camera doctor` / `camera verify` (the compatibility report, [reference/camera-report-v2](reference/camera-report-v2.md)), plus `--config`/`FALCON_CONFIG` (`falcon-server/src/cli.rs`). |
| Admin CLI | **Implemented** | `falcon login`, `logout`, `cameras`, `users` and `export` administer a running server through its API from any machine; `keys`, `models` and `backup` stay local to the server ([server/runtime](server/runtime.md#admin-commands-against-a-running-server), adr/0077). |
| Layered configuration | **Implemented** | Defaults, optional TOML, then `FALCON_` environment overrides with `__` nesting; unknown keys and invalid cross-field combinations fail startup ([configuration](configuration.md)). |
| Secret indirection | **Implemented** | Camera passwords, S3 secrets, and the default encryption key are sourced indirectly from environment variables rather than stored in TOML ([configuration](configuration.md)). |
| Live reconfiguration | **Not implemented** | The config *file* is immutable for the process lifetime; only camera pipelines change live, through the GraphQL mutations (`falcon-server/src/wiring.rs`). |
| Runtime camera lifecycle | **Implemented** | Camera mutations start, rebuild, and tear down supervised chains live through the `CameraRegistry`; runtime-created cameras are restored from their DB rows at boot ([server/wiring](server/wiring.md), [stream/supervision](stream/supervision.md)). |
| Hardware decode backend selection | **Removed** | Deleted with NVDEC; analysis decodes on the CPU only (adr/0013). |
| Container liveness healthcheck | **Implemented** | `falcon healthcheck` GETs the process's own `/livez` on `server.ops_bind` (wildcard bind hosts rewritten to loopback, `--url`/`--timeout` overrides) and exits 0/nonzero; the distroless image and compose service declare it as an exec-form `HEALTHCHECK` ([server/runtime](server/runtime.md), `deploy/Dockerfile`, `deploy/dev/compose.yaml`). It never probes `/readyz` ([operations/deployment](operations/deployment.md) D5). |
| Kubernetes probes | **Implemented** | `/livez` (heartbeat), `/readyz` (database, storage, store identity, camera ownership; never disk) and `/startupz` (migrations, models, key unwrap) on both listeners; `/metrics` on the ops listener only (adr/0076, [api/http](api/http.md)). |
| GPU image variant | **Removed** | One CPU-only image ships (adr/0013). |

## Camera ingest, recording, and playback

| Feature | Status | Concrete behavior and evidence |
|---|---|---|
| RTSP H.264 ingest | **Implemented** | In-process `retina` RTSP/RTP client, TCP or UDP transport, Basic/Digest camera credentials, SPS/PPS extraction, Annex-B access units, IDR recognition, and normalized timestamps (`falcon-stream/src/ingest.rs`; [ingest design](stream/ingest.md)). |
| Camera reconnection and health state | **Implemented** | One supervisor per camera publishes and persists Connecting, Healthy, Degraded, Unhealthy, and Disabled states; exponential retry grows from 1 to 60 seconds and marks unhealthy after three failures (`falcon-stream/src/supervisor.rs`). |
| Synthetic camera source | **Implemented** | Deterministic in-memory H.264-like source for development and testing, with configurable frame cadence, keyframe cadence, and finite runs (`falcon-stream/src/ingest.rs`). |
| HTTP/MJPEG camera ingest | **Not implemented by design** | A pinned non-goal ([ingest decision D7](stream/ingest.md)). Configuration accepts only `rtsp://` and `synthetic://` URLs and rejects everything else at load, so unsupported schemes fail startup instead of silently selecting the synthetic source ([configuration](configuration.md)). |
| Continuous fMP4 recording | **Implemented** | Native, no-transcode H.264 fMP4 muxing with init segments and keyframe-aligned media fragments; bytes are made durable before the DB row and event are emitted (`falcon-stream/src/recorder.rs`, `falcon-stream/src/muxer.rs`). |
| Keyframe-aware segment cutting | **Implemented** | Per-camera target duration, eight-second hard-cut ceiling, final flush, and PTS-based timing ([recording design](stream/recording.md)). |
| Motion recording mode | **Implemented** | A `motion` recording mode (adr/0044) selects `LumaDeltaGate`, whose verdict marks chunks for retention rather than dropping frames: downscaled decoded-keyframe luma delta with SSIM refinement, cooldown hysteresis, and per-camera `motion_sensitivity` / `motion_luma_threshold` / `motion_cooldown_seconds` thresholds; the gate rides the CV pipeline's one decode per keyframe, upstream of the inference sampling throttle (`falcon-stream/src/motion.rs`, `falcon-server/src/wiring.rs`; [stream/recording](stream/recording.md), [stream/keyframes](stream/keyframes.md)). |
| Motion gating v2 | **Implemented** | Landed as the production gate above (S64); `PayloadDeltaGate` is retired to a dev/test stand-in no configuration value reaches ([stream/recording](stream/recording.md), [configuration](configuration.md)). |
| Polygon motion zones | **Implemented** | Named per-camera polygons (`[[cameras.X.zones]]`) in normalized coordinates with per-zone sensitivity, rasterized to 320x180 masks once at load; pixels outside every zone are ignored, an empty list means the whole frame, and a degenerate, out-of-range, or empty-mask polygon is a load error naming the camera and zone ([configuration](configuration.md), [stream/recording](stream/recording.md)). Zones live on the camera's row (adr/0046): written through the API or `falcon config import`, and applied to the running camera without a restart. |
| Live HLS | **Implemented** | Muxed in memory from ingest's frames, apart from recording: substream by default, main stream on demand (`falcon-live/src/live.rs`, adr/0068, [HLS design](stream/hls.md)). |
| Signed stream tokens | **Implemented** | Every `/streams` request needs a camera-scoped HMAC token valid 10 minutes and renewable ([auth](api/auth.md)). |
| Recording playback API | **Implemented** | Metadata, raw HLS segment routes, time-range VOD playlists, and the `playbackTimeline` query, plus the user-facing scrubbable timeline with seek, gap indicators, and range export in the frontend ([ops UI](server/ops-ui.md) playback timeline). |
| Historical playback | **Implemented** | Time-range VOD HLS playlists over stored recordings (`vod.m3u8?start=&end=`, max 6 h span, retention gaps are gaps not errors) plus the `playbackTimeline` GraphQL query returning recording boundaries, per-segment timing, and gaps ([HLS design](stream/hls.md), [schema](api/graphql.md)). The scrubbable timeline UI shipped with S72: window pickers, click-to-seek with wall-clock→media-offset mapping, gap indicators (never errors), and drag-select range export as a plain VOD-playlist link with the 6 h span enforced client-side ([ops UI](server/ops-ui.md) playback timeline). |
| MP4 clip and timelapse export | **Implemented** | A range as one progressive MP4, inline up to 10 minutes and through an export job up to 6 hours (adr/0042); a job can instead make a timelapse of the keyframes at a chosen speed or duration, at most 25 fps and without audio (adr/0071). Neither decodes nor re-encodes ([HLS design](stream/hls.md)). |
| LL-HLS | **Implemented** | On by default, per camera via `cameras.*.llhls`: parts, preload hints and blocking reload ([HLS design](stream/hls.md) "Low latency"). `mise run e2e:live` holds camera-to-screen latency in headless Chromium to a 95th percentile of 2 s; 1.56 s was measured for the substream and 1.57 s for the main stream (adr/0068). |
| HLS discontinuities | **Implemented** | Recording switches emit `#EXT-X-DISCONTINUITY` + a per-recording `#EXT-X-MAP` (`init.m4s?rec=<id>`), with `#EXT-X-DISCONTINUITY-SEQUENCE` tracking boundaries that leave the live window ([HLS design](stream/hls.md)). |
| H.265 (HEVC) video | **Partial** | Ingest and passthrough remux are implemented: RFC 7798 depacketization with VPS/SPS/PPS and IRAP keyframes (S60), `hvc1`/`hvcC` init segments with HEVC SPS dimension/conformance-window parsing, and `hvc1.*` HLS codec strings with a pinned fallback (S61) ([stream/ingest](stream/ingest.md), [stream/recording](stream/recording.md), [stream/hls](stream/hls.md)). There is no CV **analysis** of HEVC *by design* ([cv/pipeline](cv/pipeline.md) D7, adr/0013): an H.265 camera records and streams but is excluded from detection, face recognition, and motion gating v2 — loudly, once per camera (WARN + `cv:camera:{id}` degradation + a skip counter), never a per-frame failure storm. Passthrough only — the no-transcoding rule is not reopened. |
| Audio recording | **Partial** | RTSP audio demux (AAC per RFC 3640, G.711 µ-law/A-law) and a passthrough second fMP4 track — `mp4a`/`esds`, `Opus`/`dOps`, `ulaw`/`alaw` sample entries, video-authoritative segment cuts, ffprobe-validated A/V sync — shipped with S67 ([stream/ingest](stream/ingest.md), [stream/recording](stream/recording.md)). Wired behind `audio.enabled` (**off by default**) since S68 — with it off nothing is demuxed. Opus ingest waits on a retina RFC 7587 depacketizer (the muxer side is ready). |
| Two-way talk / intercom | **Partial, untested on real cameras** | `POST /api/cameras/{id}/talk` plays up to 30 s of audio through the speaker of a camera with an ONVIF backchannel, one talker at a time ([api/http](api/http.md#talk-back-adr0082), adr/0082). Off by default (`talkback_enabled`) and tested only against a fake camera. The web app has no talk button. |
| Per-camera retention | **Implemented** | Recording modes (continuous, motion, events), weekly schedules in a fixed UTC offset, and per-chunk retention tiers: continuous footage kept `continuous_days`, event-overlapping footage the longer of that and `event_days`, a per-camera byte quota evicting non-event footage first; settings from config or an admin API override, swept every 5 minutes with a shared 200-chunk budget, storage-first deletion; retention holds on a review item or a range that nothing deletes; eviction that keeps an hour of recording free on a filling disk, or within a store quota, event footage last (`falcon-record/src/retention.rs`, `falcon-record/src/retention/eviction.rs`, adr/0066). |

## AI and computer vision

| Feature | Status | Concrete behavior and evidence |
|---|---|---|
| Lossy analysis side-channel | **Implemented** | Keyframes are teed into a bounded broadcast channel without blocking recording (`falcon-stream/src/keyframe.rs`). |
| H.264 keyframe decoding | **Implemented** | In-process software OpenH264 decoding on blocking worker threads (`falcon-cv/src/decoder.rs`). |
| YOLO object detection | **Implemented when model is supplied** | ONNX Runtime YOLOv8-style inference, 640-pixel letterboxing, RGB/CHW normalization, COCO-80 labels, confidence filtering, unletterboxing, per-class NMS, and a 300-result cap (`falcon-cv/src/ort_yolo.rs`; [detection design](cv/detection.md)). |
| Detection scheduling | **Implemented** | Global and per-camera enablement, default 500 ms sampling interval, confidence threshold, per-camera/label debounce, persistence before publication, and per-frame error isolation (`falcon-cv/src/scheduler.rs`). |
| Model integrity checks | **Implemented** | Optional SHA-256 verification for locally provisioned ONNX files (`falcon-cv/src/model_store.rs`). |
| Model acquisition/bundling | **Not implemented** | Models are neither downloaded nor included in the supplied image. Missing files cause inert stub detectors and startup warnings rather than functional AI ([model handling](cv/models.md)). |
| RetinaFace face detection | **Implemented when model is supplied** | ONNX face boxes, confidence filtering, NMS, and five landmarks (`falcon-cv/src/ort_retinaface.rs`). |
| ArcFace embeddings | **Implemented when model is supplied** | Normalized 512-dimensional face embeddings (`falcon-cv/src/ort_arcface.rs`). |
| Face identity matching | **Implemented** | Cosine comparison against an in-memory enrollment index, configurable threshold, persisted matches, events, startup load, immediate mutation refresh, and periodic 60-second refresh (`falcon-cv/src/matcher.rs`, `falcon-server/src/wiring.rs`). |
| Face enrollment and deletion | **Implemented** | An admin uploads photos through the API; each must show one face, is aligned and embedded, and only the embedding is kept. The matcher refreshes at once ([cv/face](cv/face.md)). |
| Five-point face alignment | **Implemented** | Every enrolled and live face is warped to the ArcFace template from its landmarks before it is embedded ([face decision D4](cv/face.md)). |
| Detection-to-recording correlation | **Not implemented** | Persisted detections currently do not identify the recording or segment that contains them ([CV pipeline](cv/pipeline.md)). |
| Hardware video decoding | **Not implemented by design** | Analysis decodes on CPU OpenH264; NVDEC is deleted and VAAPI, Quick Sync, and VideoToolbox are out of scope (adr/0013). |
| GPU inference | **Not implemented by design** | Inference runs on the ONNX Runtime CPU execution provider (adr/0013). |
| Other AI accelerators | **Not implemented** | No Coral/EdgeTPU, Hailo, OpenVINO, ROCm, Apple Neural Engine, RKNN, or remote detector integration exists. |
| Sound-event classification | **Implemented, opt-in** | YAMNet ONNX classification of the four pinned classes (`sharp_sound`, `alarm`, `glass_break`, `speech`) with per-(camera, class) debounce, persisted `audio_events`, GraphQL query + subscription, and audio-triggered recording that forces the motion gate open for `trigger_cooldown` (`falcon-cv/src/audio.rs`, `falcon-cv/src/ort_yamnet.rs`; [cv/audio](cv/audio.md), [configuration](configuration.md)). The whole subsystem is **off by default** (`audio.enabled = false`), and an absent model file selects a warning stub classifier. |
| Licence plate recognition | **Implemented, opt-in** | One-line plates of Latin letters and digits are read on tracked cars, trucks and buses, stored as detections and deleted with their footage. Off by default (`plates.enabled = false`), and its models are fetched separately ([CV pipeline](cv/pipeline.md#licence-plates), adr/0080). |
| Semantic search | **Implemented, opt-in** | `GET /api/search` ranks event thumbnails by CLIP similarity to an English text ([cv/search](cv/search.md)); the web app has no search box yet. |
| Generative descriptions | **Implemented, opt-in, experimental** | A local SmolVLM-256M writes one sentence about each review item's thumbnail, shown by the API and the web app ([cv/descriptions](cv/descriptions.md)). |
| Transcription | **Not implemented** | No speech-to-text pipeline exists or is designed. |
| `availableLabels` GraphQL query | **Not implemented** | Detectors expose `labels()` for logging/introspection only; there is no GraphQL surface for the label vocabulary and no documentation claims one (`falcon-api/src/schema.rs`). |

## API, identity, and integrations

| Feature | Status | Concrete behavior and evidence |
|---|---|---|
| GraphQL query API | **Implemented** | Current user; cameras; recordings; segments; filtered detection events; face identities; live-stream URLs; system health; and admin audit log, with default 50/max 500 offset pagination (`falcon-api/src/schema.rs`; [schema](api/graphql.md)). |
| GraphQL mutations | **Implemented** | Admin camera add/update/remove and face enroll/delete; authenticated detection acknowledgement; audit entries for administrative mutations. |
| Real-time GraphQL subscriptions | **Implemented** | Detection, face match, camera-state, segment-written, and system-health streams over WebSocket. Delivery is best effort and lagging subscribers may lose events. |
| Real-time alerts for a web client | **Implemented** | A browser client receives live detection, face-match, camera-state, and health alerts over the `graphql-transport-ws` subscription protocol — no polling and no extra service ([schema](api/graphql.md), `falcon-api/src/schema.rs`). |
| Home Assistant integration | **Removed** | The MQTT / Home Assistant publisher is removed (adr/0003); integrations use signed webhooks, SSE and the REST API. |
| Runtime camera management through GraphQL | **Implemented** | Startup config is reconciled into camera rows at boot (config is the source of truth for identity/URL/transport), and camera CRUD mutations act live: `addCamera` starts the supervisor/HLS/CV chain, `updateCamera` rebuilds it, `removeCamera` tears it down (`falcon-api/src/schema.rs`, `falcon-server/src/camera_registry.rs`). |
| OIDC resource-server authentication | **Implemented** | Bearer JWT validation with discovery, JWKS cache, issuer/audience/time checks, RSA/EC keys, HTTP and GraphQL WebSocket authentication (`falcon-api/src/auth.rs`). |
| Built-in login/user administration | **Not implemented by design** | Falcon expects an external identity provider and stores no user accounts ([auth decision D1](api/auth.md)). |
| Authorization | **Implemented, coarse** | Authenticated-user and `admin` role checks; no per-camera or granular RBAC. |
| Development no-auth mode | **Implemented with guard** | Synthetic admin is available only in builds compiled with `dev-noauth`; release-safety validation prevents accidental ordinary use. |
| Notification delivery (push, webhooks) | **Not implemented yet** | Planned as a built-in alert-rule engine delivering over SSE, UnifiedPush and signed webhooks, with no email and no public push relays (adr/0004). |
| REST control API, ONVIF | **Partial** | The ONVIF Profile S boundary is implemented in full — WS-Discovery, `GetProfiles`/`GetStreamUri`, `GetDeviceInformation`, and pull-point events ([stream/onvif](stream/onvif.md)) — consumed by `falcon discover`, `falcon camera doctor`, and, since S80, by recording itself: `cameras.*.onvif_events` feeds the camera's own motion detector into the gate ([recording](stream/recording.md) "ONVIF-triggered force-open"). Still **Partial** for the other half of the row: there is no general REST management surface beyond GraphQL/HLS/health/metrics, and that remains a deliberate non-goal. Real-hardware verification is outstanding ([stream/onvif](stream/onvif.md) A3, A5). |
| PTZ control | **Removed** | The ONVIF PTZ client, API and UI are removed until asked for (adr/0019). |
| Trusted-proxy client IP | **Implemented** | `X-Forwarded-For` is resolved against `server.trusted_proxies` (default empty, so the header is never honored; untrusted peers are the client, trusted hops are walked right-to-left), feeding auth-failure logs and admin-mutation audit entries (`falcon-api/src/routes.rs`; [api/http](api/http.md) D7, [configuration](configuration.md)). |
| Auth-failure logging and metrics | **Implemented** | Structured logging of credential rejections with reason and resolved client IP, plus the `falcon_auth_failures_total{reason, transport}` counter (`falcon-api/src/auth.rs`; [api/auth](api/auth.md), [core/observability](core/observability.md)). |
| First-party web NVR frontend | **Implemented** | A Vite + Svelte + TypeScript application embedded in the binary (committed `dist/`, SPA fallback, self-only CSP) with browser PKCE login (`auth.browser_client_id`) replacing paste-the-token ([ops UI](server/ops-ui.md)). All designed views shipped (S71–S77): live grid, playback timeline with export, detection and audio event feeds, camera administration, face management (embedding-paste enrollment, live match review), and the motion zone editor. **Native mobile and desktop apps remain out of scope**, and GraphQL remains the only API. |
| Ops UI today | **Implemented** | The Svelte frontend at `/ui` (vendored hls.js, PKCE or dev-noauth) provides readiness chips (database/storage/disk), camera status, live HLS view, detection and audio feeds, historical playback, camera/face administration, and the zone editor when `server.enable_ui` is set (`falcon-server/src/ui.rs`; [ops UI](server/ops-ui.md)). |

## Persistence, resilience, and security

| Feature | Status | Concrete behavior and evidence |
|---|---|---|
| SQLite metadata store | **Implemented** | Embedded migrations and repositories for cameras, recordings, segments, detections, health events, faces/enrollments/matches, and audit entries (`falcon-db`). |
| Typed time-sortable IDs | **Implemented** | Strongly typed UUIDv7 identifiers and injectable clocks (`falcon-core/src/ids.rs`, `falcon-core/src/clock.rs`). |
| Filesystem storage | **Implemented** | Local object backend through OpenDAL (`falcon-storage/src/backend.rs`). |
| S3-compatible storage | **Implemented** | Bucket, region, optional prefix/endpoint, and environment-sourced credentials through OpenDAL. |
| Storage fallbacks | **Implemented** | Ordered synchronous fallback attempts under one configurable wall-clock budget (`falcon-storage/src/redundant.rs`). |
| Off-site replicas | **Implemented** | A durable outbox copies every stored object to each replica with retry, backoff and backfill, and reports lag (`falcon-record/src/replication.rs`, [storage/redundancy](storage/redundancy.md)). |
| Off-site database backup | **Implemented for SQLite** | Scheduled snapshots sealed under the master key follow the footage to every replica; `falcon backup verify` and `falcon backup restore` ([operations/backup-restore](operations/backup-restore.md)). |
| At-rest video encryption | **Implemented, opt-in** | Envelope encryption (adr/0051): a key-ID'd master key wraps per-camera, per-day data keys in the database; each fragment is sealed alone with XChaCha20-Poly1305 bound to its camera, chunk and offset; keys cached and zeroized (`falcon-storage/src/encryption.rs`). |
| Encryption-key rotation | **Implemented** | `falcon keys rotate --old-key-file PATH` re-wraps the data keys under the configured master key without rewriting footage ([storage/encryption](storage/encryption.md#rotation)). |
| Multi-node clustering/HA | **Implemented on PostgreSQL** | Per-camera leases divide the cameras between servers and fail over within `cluster.lease_ttl`; any server answers for any camera (`falcon-server/src/cluster.rs`, adr/0075). A dead server's cameras miss footage until they are taken over. SQLite serves one server. |

## Operations and developer experience

| Feature | Status | Concrete behavior and evidence |
|---|---|---|
| Health endpoints | **Implemented** | Separate liveness and readiness; readiness actively probes SQLite, storage, and the disk free-space watermark and returns dependency details (`falcon-api/src/routes.rs`). |
| Prometheus metrics | **Implemented** | `/metrics` on the ops listener (`server.ops_bind`) with storage, recorder, camera restart, retention, CV, and inference metrics ([observability](core/observability.md)). |
| Structured logs and tracing | **Implemented** | Compact or JSON logs with configurable filtering and request spans. |
| OTLP export | **Implemented** | `serve` builds the Tokio runtime first and installs observability inside its context, and installing the OTLP batch exporter outside a runtime is a typed startup error with a regression test rather than a `tokio::spawn` panic ([core/observability](core/observability.md) A2, `falcon-core/src/observability.rs`, `falcon-server/src/main.rs`). |
| Graceful shutdown and task supervision | **Implemented** | SIGINT/SIGTERM root cancellation, unexpected-task shutdown, and bounded 30-second drain (`falcon-core/src/shutdown.rs`, `falcon-server/src/wiring.rs`). |
| Container image | **Implemented** | Multi-stage cargo-chef build and non-root distroless Debian 12 runtime (`deploy/Dockerfile`). |
| Local development stack | **Implemented** | Compose (`deploy/dev/`) includes Falcon, MediaMTX, Dex, Prometheus with a worked disk-free alerting rule (`deploy/dev/prometheus-rules.yaml`), and an OpenTelemetry Collector; documentation correctly labels it non-production (`deploy/dev/compose.yaml`). |
| Production deployment bundle | **Partial** | `deploy/compose.yaml` runs Falcon behind Caddy with optional `postgres` and `s3` profiles, and the reverse-proxy and backup/restore runbooks are supplied ([deployment](operations/deployment.md), [reverse proxy](operations/reverse-proxy.md), [backup/restore](operations/backup-restore.md)); the Helm chart (`deploy/helm/falcon`) covers single-node and HA with probes, a PDB, a NetworkPolicy and a ServiceMonitor, though HA replicas still each record every camera until per-camera leases land; no model provisioning or production identity-provider recipe exists. |
| Automated tests | **Implemented** | Unit/property tests, shared testkit, API/OIDC/pagination/end-to-end tests, ffprobe validation, optional real-model inference tests, and server smoke tests ([testing](operations/testing.md)). |
| CI automation | **Implemented** | Tiered GitHub Actions CI: PR (`.github/workflows/ci.yml`, `.github/workflows/pr-title.yml`), master (`.github/workflows/master.yml`), release PR (`.github/workflows/release-pr.yml`), and an informational nightly benchmark workflow (`.github/workflows/nightly.yml`); helper scripts in `.github/ci/` ([deployment](operations/deployment.md)). |
| Capacity planning | **Partial** | Criterion micro-benches and an end-to-end harness driving the release binary with baselines exist (`falcon-bench/`; [benchmarks](operations/benchmarks.md)), but no published CPU/RAM/GPU/disk sizing or camera-density table; architecture assumes units to low tens of cameras. |
| Reliability targets | **Implemented** | Numeric targets are pinned and measured: the `falcon-bench` `crash-recovery` scenario SIGKILLs the server under recording load and asserts crash-to-ready (measured far under the 30 s target) and the one-in-flight-segment loss bound against a committed baseline, and the power-loss side is bounded by design to the open chunk by boot chunk recovery under `synchronous=NORMAL` (adr/0036) ([backup/restore](operations/backup-restore.md), [benchmarks](operations/benchmarks.md)). |
| Camera compatibility program | **Partial** | The tooling shipped: `falcon camera doctor` runs a camera through the record and analysis pipeline and emits a redacted `falcon-camera-report/v2` with a verdict ([reference](reference/camera-report-v2.md); `falcon camera verify` validates it), and submissions are open ([server/runtime](server/runtime.md), [operations/camera-compatibility](operations/camera-compatibility.md)). The tested-camera table itself still has no real entries — the residual is community hardware evidence, not code ([tested cameras](cameras/tested.md)). |

## Explicitly planned items

The repository explicitly commits to the following future features. Each is
**Planned** above (or the planned residue of a **Partial** row) — designed
and owned by a document, but with no runtime path today:

1. Five-point landmark face alignment ([cv/face](cv/face.md) D4).
2. Opus audio ingest, waiting on a retina RFC 7587 depacketizer (the muxer
   side is ready, [stream/ingest](stream/ingest.md)).
3. A populated tested-camera table: the `camera doctor` tooling shipped and
   submissions are open; what remains is verified reports from real
   hardware ([operations/camera-compatibility](operations/camera-compatibility.md),
   [tested cameras](cameras/tested.md)).

Everything else marked **Not implemented** above is a gap, an unspecified
direction, or a deliberate boundary — not a committed roadmap item. Native
mobile and desktop applications and a second (REST) API are explicit
non-goals, as is notification delivery.

## Documentation and implementation issues discovered

- The streaming-robustness gaps identified by the 2026-07-17 audit are
  **closed**. SLICES.md Phase 6 (S42–S53) has landed in full: edge-triggered
  health signals and per-camera keyframe broadcasters with a lag signal,
  explicit RTSP connect/read timeouts, corrupt-access-unit tolerance,
  mid-stream SPS/PPS rollover to a fresh recording, CV decode-failure
  degradation, the bounded deferred-write queue, fsync-on-close for
  filesystem segments, orphaned-object reconciliation, emergency eviction
  under disk pressure, and HLS discontinuity handling. Each is recorded as
  **Implemented** in the tables above.
- The capability program carried by SLICES.md Phases 7–9 (S54–S77) has
  landed in full: hardening (healthcheck, reliability measurement,
  the SQLite durability policy (since `synchronous=NORMAL`, adr/0036), trusted proxies, auth-failure telemetry, rate-limit
  proxy), H.265 ingest/remux/streaming, audio recording and sound-event
  classification, motion gating v2 with polygon zones, historical
  playback, runtime camera lifecycle, the first-party web frontend with
  PKCE login, ONVIF, and the `camera doctor` compatibility tooling.
  Each is recorded as **Implemented** (or honestly **Partial**) above.
- SLICES.md Phase 10 (S78-S83) closed the four issues Phase 9 left
  standing, after auditing which of them the intervening work had already
  satisfied: LL-HLS, ONVIF pull-point events feeding recording, the SQLite
  WAL checkpoint policy, the boot-drive write budget, and the frontend's
  entry into the pre-handoff gate. H.265 passthrough and the ops-UI PKCE
  login needed no code — S60/S61/S63 and S71 had already delivered them.
- What remains open is narrow and **evidence-shaped rather than
  feature-shaped** — every item needs hardware or an environment the
  development machine does not have, and none is a coding gap: the camera-target
  measurement ([host setup](operations/host-setup.md) V1), fault-injection confirmation of the power-loss story
  ([benchmarks](operations/benchmarks.md) V2, needs block-layer replay or a
  forced VM reset), real-hardware camera reports
  ([operations/camera-compatibility](operations/camera-compatibility.md)
  V4, [cameras/tested](cameras/tested.md)) — which also leaves ONVIF
  pull-point behaviour fixture-verified only ([stream/onvif](stream/onvif.md)
  A5) — and browser end-to-end coverage of the frontend beyond its live
  player, which `mise run e2e:live` drives.
