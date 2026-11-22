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
| Operational CLI | **Implemented** | `serve`, `migrate`, `config-validate`, `generate-key`, `healthcheck`, and `camera-test` (the compatibility-report probe, [operations/camera-compatibility](operations/camera-compatibility.md)), plus `--config`/`FALCON_CONFIG` (`falcon-server/src/cli.rs`). |
| Layered configuration | **Implemented** | Defaults, optional TOML, then `FALCON_` environment overrides with `__` nesting; unknown keys and invalid cross-field combinations fail startup ([configuration](configuration.md)). |
| Secret indirection | **Implemented** | Camera passwords, S3 secrets, and the default encryption key are sourced indirectly from environment variables rather than stored in TOML ([configuration](configuration.md)). |
| Live reconfiguration | **Not implemented** | The config *file* is immutable for the process lifetime; only camera pipelines change live, through the GraphQL mutations (`falcon-server/src/wiring.rs`). |
| Runtime camera lifecycle | **Implemented** | Camera mutations start, rebuild, and tear down supervised chains live through the `CameraRegistry`; runtime-created cameras are restored from their DB rows at boot ([server/wiring](server/wiring.md), [stream/supervision](stream/supervision.md)). |
| Hardware decode backend selection | **Implemented** | The `[decode] backend` key (`auto`/`nvdec`/`cpu`) with the staged startup NVDEC probe, loud CPU fallback (`WARN` + standing `cv:decode` degradation), `nvdec`-means-abort semantics, and the backend gauge/histogram ([configuration](configuration.md), [cv/pipeline](cv/pipeline.md) D6/D8, `falcon-cv/src/decoder/backend.rs`, `falcon-server/src/wiring.rs`). |
| Container liveness healthcheck | **Implemented** | `falcon healthcheck` GETs the process's own `/health/live` (wildcard bind hosts rewritten to loopback, `--url`/`--timeout` overrides) and exits 0/nonzero; the distroless image and compose service declare it as an exec-form `HEALTHCHECK` ([server/runtime](server/runtime.md), `deploy/Dockerfile`, `deploy/compose.yaml`). It never probes `/health/ready` ([operations/deployment](operations/deployment.md) D5). |
| CUDA image variant | **Implemented** | The `runtime-cuda` Dockerfile target builds the `cuda` feature on an NVIDIA CUDA runtime base, and the compose `cuda` profile runs it with a GPU device reservation (`deploy/Dockerfile`, `deploy/compose.yaml`; [operations/deployment](operations/deployment.md)). Models and the ONNX Runtime CUDA libraries remain operator-provisioned, and no GPU run has been verified (see "CUDA inference" below). |

## Camera ingest, recording, and playback

| Feature | Status | Concrete behavior and evidence |
|---|---|---|
| RTSP H.264 ingest | **Implemented** | In-process `retina` RTSP/RTP client, TCP or UDP transport, Basic/Digest camera credentials, SPS/PPS extraction, Annex-B access units, IDR recognition, and normalized timestamps (`falcon-stream/src/ingest.rs`; [ingest design](stream/ingest.md)). |
| Camera reconnection and health state | **Implemented** | One supervisor per camera publishes and persists Connecting, Healthy, Degraded, Unhealthy, and Disabled states; exponential retry grows from 1 to 60 seconds and marks unhealthy after three failures (`falcon-stream/src/supervisor.rs`). |
| Synthetic camera source | **Implemented** | Deterministic in-memory H.264-like source for development and testing, with configurable frame cadence, keyframe cadence, and finite runs (`falcon-stream/src/ingest.rs`). |
| HTTP/MJPEG camera ingest | **Not implemented by design** | A pinned non-goal ([ingest decision D7](stream/ingest.md)). Configuration accepts only `rtsp://` and `synthetic://` URLs and rejects everything else at load, so unsupported schemes fail startup instead of silently selecting the synthetic source ([configuration](configuration.md)). |
| Continuous fMP4 recording | **Implemented** | Native, no-transcode H.264 fMP4 muxing with init segments and keyframe-aligned media fragments; bytes are made durable before the DB row and event are emitted (`falcon-stream/src/recorder.rs`, `falcon-stream/src/muxer.rs`). |
| Keyframe-aware segment cutting | **Implemented** | Per-camera target duration, eight-second hard-cut ceiling, final flush, and PTS-based timing ([recording design](stream/recording.md)). |
| Motion-gated recording | **Implemented** | `motion_gating = true` selects `LumaDeltaGate`: downscaled decoded-keyframe luma delta with SSIM refinement, cooldown hysteresis, and per-camera `motion_sensitivity` / `motion_luma_threshold` / `motion_cooldown_seconds` thresholds; the gate rides the CV pipeline's one decode per keyframe, upstream of the inference sampling throttle (`falcon-stream/src/motion.rs`, `falcon-server/src/wiring.rs`; [stream/recording](stream/recording.md), [stream/keyframes](stream/keyframes.md)). |
| Motion gating v2 | **Implemented** | Landed as the production gate above (S64); `PayloadDeltaGate` is retired to a dev/test stand-in no configuration value reaches ([stream/recording](stream/recording.md), [configuration](configuration.md)). |
| Polygon motion zones | **Implemented** | Named per-camera polygons (`[[cameras.X.zones]]`) in normalized coordinates with per-zone sensitivity, rasterized to 320x180 masks once at load; pixels outside every zone are ignored, an empty list means the whole frame, and a degenerate, out-of-range, or empty-mask polygon is a load error naming the camera and zone ([configuration](configuration.md), [stream/recording](stream/recording.md)). Zones are config-file **or** mutation-managed: the S77 backend added `setCameraZones`/`clearCameraZones` with a persisted per-camera override that beats the config file and takes effect on the running camera ([api/graphql](api/graphql.md) zone administration); the web zone editor — an SVG polygon editor over the camera's live frame with `zonesSource` visibility and "return to config" — shipped with S77 ([ops UI](server/ops-ui.md) motion zone editing). |
| Plain live HLS | **Implemented** | HLS v6 master/media playlists, init segment and `.m4s` routes, 12-segment live window, database bootstrap, event updates, and storage fallback (`falcon-stream/src/hls.rs`). |
| Recording playback API | **Implemented** | Metadata, raw HLS segment routes, time-range VOD playlists, and the `playbackTimeline` query, plus the user-facing scrubbable timeline with seek, gap indicators, and range export in the frontend ([ops UI](server/ops-ui.md) playback timeline). |
| Historical playback | **Implemented** | Time-range VOD HLS playlists over stored recordings (`vod.m3u8?start=&end=`, max 6 h span, retention gaps are gaps not errors) plus the `playbackTimeline` GraphQL query returning recording boundaries, per-segment timing, and gaps ([HLS design](stream/hls.md), [schema](api/graphql.md)). The scrubbable timeline UI shipped with S72: window pickers, click-to-seek with wall-clock→media-offset mapping, gap indicators (never errors), and drag-select range export as a plain VOD-playlist link with the 6 h span enforced client-side ([ops UI](server/ops-ui.md) playback timeline). |
| LL-HLS | **Implemented, opt-in** | Per camera via `cameras.*.llhls`, off by default since it changes the on-disk shape of every segment a camera writes and no real player has confirmed the format here ([HLS decision D1](stream/hls.md)). When on: segments are muxed as parts and are the byte-exact concatenation of them, the playlist carries `EXT-X-SERVER-CONTROL` / `EXT-X-PART-INF` / `EXT-X-PART` / `EXT-X-PRELOAD-HINT`, and the playlist handler honours `_HLS_msn`/`_HLS_part` blocking reload. Parts are served from a bounded in-memory buffer and never stored, so the disk write budget is unchanged ([host setup](operations/host-setup.md) "Write budget"). Every `EXT-X-PART:DURATION` is asserted `<= PART-TARGET` on the rendered playlist, parts are asserted to tile their segment across generated frame rates, and the multi-fragment container is validated by ffprobe on both packet count and fragment count. Glass-to-glass latency is unmeasured — no browser harness exists here — so the `< 2 s` target is a design expectation, not a measured figure, and that is why the default is off. |
| HLS discontinuities | **Implemented** | Recording switches emit `#EXT-X-DISCONTINUITY` + a per-recording `#EXT-X-MAP` (`init.m4s?rec=<id>`), with `#EXT-X-DISCONTINUITY-SEQUENCE` tracking boundaries that leave the live window ([HLS design](stream/hls.md)). |
| H.265 (HEVC) video | **Partial** | Ingest and passthrough remux are implemented: RFC 7798 depacketization with VPS/SPS/PPS and IRAP keyframes (S60), `hvc1`/`hvcC` init segments with HEVC SPS dimension/conformance-window parsing, and `hvc1.*` HLS codec strings with a pinned fallback (S61) ([stream/ingest](stream/ingest.md), [stream/recording](stream/recording.md), [stream/hls](stream/hls.md)). CV **analysis** of HEVC is GPU-only *by design* (S63, [cv/pipeline](cv/pipeline.md) D7): a CPU H.265 decode path is deliberately absent, so on a CPU-only deployment an H.265 camera records and streams but is excluded from detection, face recognition, and motion gating v2 — loudly, once per camera (WARN + `cv:camera:{id}` degradation + a skip counter), never a per-frame failure storm. GPU HEVC analysis is declared on the NVDEC seam and pending the nvcuvid session engine ([cv/pipeline](cv/pipeline.md) V4). Passthrough only — the no-transcoding rule is not reopened. |
| Audio recording | **Partial** | RTSP audio demux (AAC per RFC 3640, G.711 µ-law/A-law) and a passthrough second fMP4 track — `mp4a`/`esds`, `Opus`/`dOps`, `ulaw`/`alaw` sample entries, video-authoritative segment cuts, ffprobe-validated A/V sync — shipped with S67 ([stream/ingest](stream/ingest.md), [stream/recording](stream/recording.md)). Wired behind `audio.enabled` (**off by default**) since S68 — with it off nothing is demuxed. Opus ingest waits on a retina RFC 7587 depacketizer (the muxer side is ready). |
| Two-way talk / intercom | **Not implemented** | No talkback or audio-out path exists or is designed. |
| Per-camera retention | **Implemented** | Hourly sweeper, 0 days meaning keep forever, storage-first deletion, retry through retained DB rows, and a shared 200-segment pass cap (`falcon-stream/src/retention.rs`). |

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
| Face enrollment and deletion | **Implemented** | Admin GraphQL mutations create identities/enrollments and refresh the matcher (`falcon-api/src/schema.rs`). |
| Five-point face alignment | **Planned** | Landmarks exist, but the current pipeline crops/resizes the face; landmark-based alignment is explicitly future work ([face decision D4](cv/face.md)). |
| Detection-to-recording correlation | **Not implemented** | Persisted detections currently do not identify the recording or segment that contains them ([CV pipeline](cv/pipeline.md)). |
| Hardware video decoding | **Partial** | The NVDEC backend, probe, selection, observability, and CUDA image variant shipped, but the nvcuvid decode-session engine awaits a safe binding ([cv/pipeline](cv/pipeline.md) V4/D8), so every deployment still decodes on CPU OpenH264; VAAPI, Quick Sync, and VideoToolbox remain out of scope. |
| CUDA inference | **Partial** | The Cargo `cuda` feature enables the ONNX Runtime CUDA provider, and the `runtime-cuda` image variant + compose `cuda` profile now build with it and reserve a GPU (`deploy/Dockerfile`, `deploy/compose.yaml`), but models/ONNX Runtime CUDA libraries are still not provisioned into the image and no GPU run has been verified. |
| Other AI accelerators | **Not implemented** | No Coral/EdgeTPU, Hailo, OpenVINO, ROCm, Apple Neural Engine, RKNN, or remote detector integration exists. |
| Sound-event classification | **Implemented, opt-in** | YAMNet ONNX classification of the four pinned classes (`sharp_sound`, `alarm`, `glass_break`, `speech`) with per-(camera, class) debounce, persisted `audio_events`, GraphQL query + subscription, MQTT publishing, and audio-triggered recording that forces the motion gate open for `trigger_cooldown` (`falcon-cv/src/audio.rs`, `falcon-cv/src/ort_yamnet.rs`; [cv/audio](cv/audio.md), [configuration](configuration.md)). The whole subsystem is **off by default** (`audio.enabled = false`), and an absent model file selects a warning stub classifier. |
| Semantic search, generative descriptions, LPR, transcription | **Not implemented** | No embedding search, GenAI description, license-plate/OCR, or speech-to-text pipeline exists or is designed. |
| `availableLabels` GraphQL query | **Not implemented** | Detectors expose `labels()` for logging/introspection only; there is no GraphQL surface for the label vocabulary and no documentation claims one (`falcon-api/src/schema.rs`). |

## API, identity, and integrations

| Feature | Status | Concrete behavior and evidence |
|---|---|---|
| GraphQL query API | **Implemented** | Current user; cameras; recordings; segments; filtered detection events; face identities; live-stream URLs; system health; and admin audit log, with default 50/max 500 offset pagination (`falcon-api/src/schema.rs`; [schema](api/graphql.md)). |
| GraphQL mutations | **Implemented** | Admin camera add/update/remove and face enroll/delete; authenticated detection acknowledgement; audit entries for administrative mutations. |
| Real-time GraphQL subscriptions | **Implemented** | Detection, face match, camera-state, segment-written, and system-health streams over WebSocket. Delivery is best effort and lagging subscribers may lose events. |
| Real-time alerts for a web client | **Implemented** | A browser client receives live detection, face-match, camera-state, and health alerts over the `graphql-transport-ws` subscription protocol — no polling and no extra service ([schema](api/graphql.md), `falcon-api/src/schema.rs`). |
| Home Assistant integration | **Implemented** | Retained HA discovery over MQTT registers motion/person binary sensors and camera-state sensors, and live view works today with a `generic` HA camera pointed at Falcon's HLS master playlist ([MQTT design](server/mqtt.md), [HLS design](stream/hls.md)). |
| Runtime camera management through GraphQL | **Implemented** | Startup config is reconciled into camera rows at boot (config is the source of truth for identity/URL/transport), and camera CRUD mutations act live: `addCamera` starts the supervisor/HLS/CV chain, `updateCamera` rebuilds it, `removeCamera` tears it down and clears its MQTT discovery (`falcon-api/src/schema.rs`, `falcon-server/src/camera_registry.rs`). |
| OIDC resource-server authentication | **Implemented** | Bearer JWT validation with discovery, JWKS cache, issuer/audience/time checks, RSA/EC keys, HTTP and GraphQL WebSocket authentication (`falcon-api/src/auth.rs`). |
| Built-in login/user administration | **Not implemented by design** | Falcon expects an external identity provider and stores no user accounts ([auth decision D1](api/auth.md)). |
| Authorization | **Implemented, coarse** | Authenticated-user and `admin` role checks; no per-camera or granular RBAC. |
| Development no-auth mode | **Implemented with guard** | Synthetic admin is available only in builds compiled with `dev-noauth`; release-safety validation prevents accidental ordinary use. |
| MQTT publishing and Home Assistant discovery | **Implemented, opt-in** | Optional `[mqtt]` section drives a supervised publisher (QoS 1, LWT availability, in-task reconnect) for detections, face matches, camera state, and system health, with retained Home Assistant discovery for motion/person binary sensors and camera-state sensors (`falcon-server/src/mqtt.rs`; [MQTT design](server/mqtt.md)). |
| Notification delivery (email, push, webhooks) | **Not implemented by design** | A pinned architectural boundary, not a shortfall: Falcon emits events (GraphQL subscriptions, MQTT) and Home Assistant or another automation consumer owns delivery ([MQTT design](server/mqtt.md), [philosophy T1](philosophy.md)). The honest tradeoff: a user with no Home Assistant gets less out of Falcon than a Frigate user does, and that is an accepted cost of not rebuilding a notification stack inside an NVR. |
| REST control API, ONVIF | **Partial** | The ONVIF Profile S boundary is implemented in full — WS-Discovery, `GetProfiles`/`GetStreamUri`, `GetDeviceInformation`, the PTZ service, and pull-point events ([stream/onvif](stream/onvif.md)) — consumed by the PTZ mutation backend, `falcon discover`, `falcon camera-test`, and, since S80, by recording itself: `cameras.*.onvif_events` feeds the camera's own motion detector into the gate ([recording](stream/recording.md) "ONVIF-triggered force-open"). Still **Partial** for the other half of the row: there is no general REST management surface beyond GraphQL/HLS/health/metrics/MQTT, and that remains a deliberate non-goal. Real-hardware verification is outstanding ([stream/onvif](stream/onvif.md) A3, A5). |
| PTZ control | **Partial** | The GraphQL surface is live: `ptzPresets` plus the five admin-gated mutations, backed by the ONVIF client through the per-camera `cameras.*.onvif_url` endpoint key, with `Camera.ptzSupported` as the capability signal ([schema](api/graphql.md) PTZ, [stream/onvif](stream/onvif.md)). The UI control cluster shipped with S75 — press-and-hold pan/tilt/zoom with stop-on-release and the preset list, rendered only for PTZ cameras ([ops UI](server/ops-ui.md) PTZ controls). Real-hardware verification ([operations/camera-compatibility](operations/camera-compatibility.md)) remains pending. |
| Trusted-proxy client IP | **Implemented** | `X-Forwarded-For` is resolved against `server.trusted_proxies` (default empty, so the header is never honored; untrusted peers are the client, trusted hops are walked right-to-left), feeding auth-failure logs and admin-mutation audit entries (`falcon-api/src/routes.rs`; [api/http](api/http.md) D7, [configuration](configuration.md)). |
| Auth-failure logging and metrics | **Implemented** | Structured logging of credential rejections with reason and resolved client IP, plus the `falcon_auth_failures_total{reason, transport}` counter (`falcon-api/src/auth.rs`; [api/auth](api/auth.md), [core/observability](core/observability.md)). |
| First-party web NVR frontend | **Implemented** | A Vite + Svelte + TypeScript application embedded in the binary (committed `dist/`, SPA fallback, self-only CSP) with browser PKCE login (`auth.browser_client_id`) replacing paste-the-token ([ops UI](server/ops-ui.md)). All designed views shipped (S71–S77): live grid, playback timeline with export, detection and audio event feeds, camera administration, face management (embedding-paste enrollment, live match review), the motion zone editor, and PTZ controls. **Native mobile and desktop apps remain out of scope**, and GraphQL remains the only API. |
| Ops UI today | **Implemented** | The Svelte frontend at `/ui` (vendored hls.js, PKCE or dev-noauth) provides readiness chips (database/storage/disk/`cv:decode`), camera status, live HLS view, detection and audio feeds, historical playback, camera/face administration, the zone editor, and PTZ when `server.enable_ui` is set (`falcon-server/src/ui.rs`; [ops UI](server/ops-ui.md)). |

## Persistence, resilience, and security

| Feature | Status | Concrete behavior and evidence |
|---|---|---|
| SQLite metadata store | **Implemented** | Embedded migrations and repositories for cameras, recordings, segments, detections, health events, faces/enrollments/matches, and audit entries (`falcon-db`). |
| Typed time-sortable IDs | **Implemented** | Strongly typed UUIDv7 identifiers and injectable clocks (`falcon-core/src/ids.rs`, `falcon-core/src/clock.rs`). |
| Filesystem storage | **Implemented** | Local object backend through OpenDAL (`falcon-storage/src/backend.rs`). |
| S3-compatible storage | **Implemented** | Bucket, region, optional prefix/endpoint, and environment-sourced credentials through OpenDAL. |
| Storage fallbacks | **Implemented** | Ordered synchronous fallback attempts under one configurable wall-clock budget (`falcon-storage/src/redundant.rs`). |
| Asynchronous replicas | **Implemented** | Concurrent best-effort replica fan-out after one synchronous destination succeeds; failures are logged/metricized and do not block recording. |
| At-rest video encryption | **Implemented, opt-in** | XChaCha20-Poly1305, random 24-byte nonces, HKDF-SHA256 per-object subkeys, storage-key AAD, and zeroized/redacted 32-byte master keys (`falcon-storage/src/encryption.rs`). |
| Encryption-key rotation | **Not implemented** | There is one active master key and no key ID/rotation workflow; replacing it makes existing objects unreadable unless externally re-encrypted. |
| Multi-node clustering/HA | **Not implemented** | The architecture targets a single host/process with SQLite and a process-local event bus. Storage replication is not server failover. |

## Operations and developer experience

| Feature | Status | Concrete behavior and evidence |
|---|---|---|
| Health endpoints | **Implemented** | Separate liveness and readiness; readiness actively probes SQLite, storage, and the disk free-space watermark and returns dependency details (`falcon-api/src/routes.rs`). |
| Prometheus metrics | **Implemented** | Optional `/metrics` with storage, recorder, camera restart, retention, CV, and inference metrics ([observability](core/observability.md)). |
| Structured logs and tracing | **Implemented** | Compact or JSON logs with configurable filtering and request spans. |
| OTLP export | **Implemented** | `serve` builds the Tokio runtime first and installs observability inside its context, and installing the OTLP batch exporter outside a runtime is a typed startup error with a regression test rather than a `tokio::spawn` panic ([core/observability](core/observability.md) A2, `falcon-core/src/observability.rs`, `falcon-server/src/main.rs`). |
| Graceful shutdown and task supervision | **Implemented** | SIGINT/SIGTERM root cancellation, unexpected-task shutdown, and bounded 30-second drain (`falcon-core/src/shutdown.rs`, `falcon-server/src/wiring.rs`). |
| Container image | **Implemented** | Multi-stage cargo-chef build and non-root distroless Debian 12 runtime (`deploy/Dockerfile`). |
| Local development stack | **Implemented** | Compose includes Falcon, an nginx reverse proxy carrying the canonical rate-limit configuration (`deploy/nginx/falcon.conf`), MediaMTX, Dex, Prometheus with a worked disk-free alerting rule (`deploy/prometheus-rules.yaml`), OpenTelemetry Collector, and an optional mosquitto profile; documentation correctly labels it non-production (`deploy/compose.yaml`). |
| Production deployment bundle | **Partial** | Reverse-proxy (nginx/Traefik) and backup/restore runbooks are supplied, and the nginx configuration ships in-tree and is exercised by the compose stack ([reverse proxy](operations/reverse-proxy.md), [backup/restore](operations/backup-restore.md)); no Kubernetes manifests, GPU pass-through, model provisioning, or production identity-provider recipe exists. |
| Automated tests | **Implemented** | Unit/property tests, shared testkit, API/OIDC/pagination/end-to-end tests, ffprobe validation, optional real-model inference tests, and server smoke tests ([testing](operations/testing.md)). |
| CI automation | **Implemented** | Tiered GitHub Actions CI: PR (`.github/workflows/ci.yml`, `.github/workflows/pr-title.yml`), master (`.github/workflows/master.yml`), release PR (`.github/workflows/release-pr.yml`), and an informational nightly benchmark workflow (`.github/workflows/nightly.yml`); helper scripts in `.github/ci/` ([deployment](operations/deployment.md)). |
| Capacity planning | **Partial** | Criterion micro-benches and an end-to-end harness driving the release binary with baselines exist (`falcon-bench/`; [benchmarks](operations/benchmarks.md)), but no published CPU/RAM/GPU/disk sizing or camera-density table; architecture assumes units to low tens of cameras. |
| Reliability targets | **Implemented** | Numeric targets are pinned and measured: the `falcon-bench` `crash-recovery` scenario SIGKILLs the server under recording load and asserts crash-to-ready (measured far under the 30 s target) and the one-in-flight-segment loss bound against a committed baseline, and the power-loss side of the bound is closed by design with `synchronous=FULL` ([backup/restore](operations/backup-restore.md), [benchmarks](operations/benchmarks.md)). |
| Camera compatibility program | **Partial** | The tooling shipped: `falcon camera-test` probes RTSP + ONVIF and emits the pinned `falcon-camera-report/v1` JSON (serials hashed, `--verify` validator), and submissions are open ([server/runtime](server/runtime.md), [operations/camera-compatibility](operations/camera-compatibility.md)). The tested-camera table itself still has no real entries — the residual is community hardware evidence, not code ([tested cameras](cameras/tested.md)). |

## Explicitly planned items

The repository explicitly commits to the following future features. Each is
**Planned** above (or the planned residue of a **Partial** row) — designed
and owned by a document, but with no runtime path today:

1. The nvcuvid decode-session engine — the missing half of
   hardware-accelerated keyframe decode, which also unlocks H.265 (HEVC)
   analysis (GPU-only **by design**; a CPU HEVC decode path is a pinned
   non-goal, [cv/pipeline](cv/pipeline.md) V4/D7/D8). The blocker is **not**
   that no safe nvcuvid binding exists — that earlier claim is withdrawn in
   D8. It is that the binding has not been chosen: every candidate needs
   Video Codec SDK headers at build time, which collides with the
   CUDA-less `--all-features` invariant D8 pins, and no NVDEC hardware has
   been available to verify an engine against. The comparison, which
   includes libavcodec-as-a-library, is an open survey awaiting a
   maintainer decision.
2. Five-point landmark face alignment ([cv/face](cv/face.md) D4).
3. Opus audio ingest, waiting on a retina RFC 7587 depacketizer (the muxer
   side is ready, [stream/ingest](stream/ingest.md)).
4. A populated tested-camera table: the `camera-test` tooling shipped and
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
  `synchronous=FULL`, trusted proxies, auth-failure telemetry, rate-limit
  proxy), H.265 ingest/remux/streaming, the decode-backend abstraction
  with the NVDEC probe and the CUDA image, audio recording and sound-event
  classification, motion gating v2 with polygon zones, historical
  playback, runtime camera lifecycle, the first-party web frontend with
  PKCE login, ONVIF/PTZ, and the `camera-test` compatibility tooling.
  Each is recorded as **Implemented** (or honestly **Partial**) above.
- SLICES.md Phase 10 (S78-S83) closed the four issues Phase 9 left
  standing, after auditing which of them the intervening work had already
  satisfied: LL-HLS, ONVIF pull-point events feeding recording, the SQLite
  WAL checkpoint policy, the boot-drive write budget, and the frontend's
  entry into the pre-handoff gate. H.265 passthrough and the ops-UI PKCE
  login needed no code — S60/S61/S63 and S71 had already delivered them.
- What remains open is narrow and **evidence-shaped rather than
  feature-shaped** — every item needs hardware or an environment the
  development machine does not have, and none is a coding gap: the nvcuvid
  session engine and with it GPU H.265 analysis
  ([cv/pipeline](cv/pipeline.md) V4, no NVIDIA GPU), the 50-camera and
  NVDEC-session measurements ([host setup](operations/host-setup.md) V1,
  V3, same), fault-injection confirmation of the power-loss story
  ([benchmarks](operations/benchmarks.md) V2, needs block-layer replay or a
  forced VM reset), real-hardware camera reports
  ([operations/camera-compatibility](operations/camera-compatibility.md)
  V4, [cameras/tested](cameras/tested.md) V1) — which also leaves ONVIF
  pull-point behaviour fixture-verified only ([stream/onvif](stream/onvif.md)
  A5) — and browser/Playwright end-to-end coverage of the frontend, which
  additionally caps LL-HLS verification at playlist and state-machine
  correctness rather than measured glass-to-glass latency.
