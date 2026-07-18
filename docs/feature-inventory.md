# Falcon feature inventory

This inventory separates what Falcon does today from documented targets and
known gaps. That distinction matters because the design documents describe the
target system, while source code determines whether a feature is operational.
The review covers the repository as of 2026-07-17.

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
| Operational CLI | **Implemented** | `serve`, `migrate`, `config-validate`, and `generate-key`, plus `--config`/`FALCON_CONFIG` (`falcon-server/src/cli.rs`). |
| Layered configuration | **Implemented** | Defaults, optional TOML, then `FALCON_` environment overrides with `__` nesting; unknown keys and invalid cross-field combinations fail startup ([configuration](configuration.md)). |
| Secret indirection | **Implemented** | Camera passwords, S3 secrets, and the default encryption key are sourced indirectly from environment variables rather than stored in TOML ([configuration](configuration.md)). |
| Live reconfiguration | **Not implemented** | Configuration is immutable for the process lifetime. Camera pipelines are created from startup config only (`falcon-server/src/wiring.rs`). |

## Camera ingest, recording, and playback

| Feature | Status | Concrete behavior and evidence |
|---|---|---|
| RTSP H.264 ingest | **Implemented** | In-process `retina` RTSP/RTP client, TCP or UDP transport, Basic/Digest camera credentials, SPS/PPS extraction, Annex-B access units, IDR recognition, and normalized timestamps (`falcon-stream/src/ingest.rs`; [ingest design](stream/ingest.md)). |
| Camera reconnection and health state | **Implemented** | One supervisor per camera publishes and persists Connecting, Healthy, Degraded, Unhealthy, and Disabled states; exponential retry grows from 1 to 60 seconds and marks unhealthy after three failures (`falcon-stream/src/supervisor.rs`). |
| Synthetic camera source | **Implemented** | Deterministic in-memory H.264-like source for development and testing, with configurable frame cadence, keyframe cadence, and finite runs (`falcon-stream/src/ingest.rs`). |
| HTTP/MJPEG camera ingest | **Not implemented** | Configuration accepts only `rtsp://` and `synthetic://` URLs and rejects everything else at load, so unsupported schemes fail startup instead of silently selecting the synthetic source ([configuration](configuration.md)). |
| Continuous fMP4 recording | **Implemented** | Native, no-transcode H.264 fMP4 muxing with init segments and keyframe-aligned media fragments; bytes are made durable before the DB row and event are emitted (`falcon-stream/src/recorder.rs`, `falcon-stream/src/muxer.rs`). |
| Keyframe-aware segment cutting | **Implemented** | Per-camera target duration, eight-second hard-cut ceiling, final flush, and PTS-based timing ([recording design](stream/recording.md)). |
| Motion-gated recording | **Partial** | The selectable gate compares encoded payload lengths. A decoded, downscaled luma/SSIM-quality motion gate is explicitly future work (`falcon-stream/src/motion.rs`, `falcon-server/src/wiring.rs`). |
| Plain live HLS | **Implemented** | HLS v6 master/media playlists, init segment and `.m4s` routes, 12-segment live window, database bootstrap, event updates, and storage fallback (`falcon-stream/src/hls.rs`). |
| Recording playback API | **Partial** | Metadata and raw HLS segment routes exist, but there is no user-facing historical playback timeline or export workflow. The HLS playlist is live-only ([HLS design](stream/hls.md)). |
| LL-HLS | **Not implemented / non-goal** | Explicitly excluded from this design generation ([HLS decision D1](stream/hls.md)). |
| HLS discontinuities | **Implemented** | Recording switches emit `#EXT-X-DISCONTINUITY` + a per-recording `#EXT-X-MAP` (`init.m4s?rec=<id>`), with `#EXT-X-DISCONTINUITY-SEQUENCE` tracking boundaries that leave the live window ([HLS design](stream/hls.md)). |
| H.265 video | **Planned** | Named as a stretch goal; the active ingest, mux, and CV decode path is H.264-only ([architecture assumption A2](architecture.md)). |
| Audio recording and talkback | **Not implemented** | Recorder deliberately ignores non-video frames; no audio playback, intercom, or two-way-talk path exists ([recording assumption A4](stream/recording.md)). |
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
| Hardware video decoding | **Not implemented** | Decode is CPU OpenH264 only; no VAAPI, Quick Sync, NVDEC, VideoToolbox, or other hardware decoder path exists. |
| CUDA inference | **Partial** | A Cargo `cuda` feature enables the ONNX Runtime CUDA provider, but the supplied Docker build does not enable it, provision models/runtime libraries, or expose a GPU (`falcon-cv/Cargo.toml`, `deploy/Dockerfile`, `deploy/compose.yaml`). |
| Other AI accelerators | **Not implemented** | No Coral/EdgeTPU, Hailo, OpenVINO, ROCm, Apple Neural Engine, RKNN, or remote detector integration exists. |
| Semantic search, generative descriptions, LPR, audio AI | **Not implemented** | No embedding search, GenAI description, license-plate/OCR, audio classification, or transcription pipeline exists. |
| `availableLabels` GraphQL query | **Not implemented** | Detectors expose `labels()` for logging/introspection only; there is no GraphQL surface for the label vocabulary and no documentation claims one (`falcon-api/src/schema.rs`). |

## API, identity, and integrations

| Feature | Status | Concrete behavior and evidence |
|---|---|---|
| GraphQL query API | **Implemented** | Current user; cameras; recordings; segments; filtered detection events; face identities; live-stream URLs; system health; and admin audit log, with default 50/max 500 offset pagination (`falcon-api/src/schema.rs`; [schema](api/graphql.md)). |
| GraphQL mutations | **Implemented** | Admin camera add/update/remove and face enroll/delete; authenticated detection acknowledgement; audit entries for administrative mutations. |
| Real-time GraphQL subscriptions | **Implemented** | Detection, face match, camera-state, segment-written, and system-health streams over WebSocket. Delivery is best effort and lagging subscribers may lose events. |
| Runtime camera management through GraphQL | **Partial** | Startup config is reconciled into camera rows at boot (config is the source of truth for identity/URL/transport), but camera CRUD mutations change SQLite only — they do not create, stop, or reconfigure the camera supervisor/HLS/CV chain until restart (`falcon-api/src/schema.rs`, `falcon-server/src/wiring.rs`). |
| OIDC resource-server authentication | **Implemented** | Bearer JWT validation with discovery, JWKS cache, issuer/audience/time checks, RSA/EC keys, HTTP and GraphQL WebSocket authentication (`falcon-api/src/auth.rs`). |
| Built-in login/user administration | **Not implemented by design** | Falcon expects an external identity provider and stores no user accounts ([auth decision D1](api/auth.md)). |
| Authorization | **Implemented, coarse** | Authenticated-user and `admin` role checks; no per-camera or granular RBAC. |
| Development no-auth mode | **Implemented with guard** | Synthetic admin is available only in builds compiled with `dev-noauth`; release-safety validation prevents accidental ordinary use. |
| MQTT publishing and Home Assistant discovery | **Implemented, opt-in** | Optional `[mqtt]` section drives a supervised publisher (QoS 1, LWT availability, in-task reconnect) for detections, face matches, camera state, and system health, with retained Home Assistant discovery for motion/person binary sensors and camera-state sensors (`falcon-server/src/mqtt.rs`; [MQTT design](server/mqtt.md)). |
| REST control API, ONVIF, webhooks | **Not implemented** | Beyond GraphQL/HLS/health/metrics/MQTT there is no ONVIF discovery/PTZ, outbound webhook, or general REST management surface. |
| First-party web/mobile UI | **Partial** | A minimal ops UI at `/ui` (vanilla JS, vendored hls.js, paste-token auth) provides camera status and live HLS view when `server.enable_ui` is set; no full operator dashboard or mobile app exists (`falcon-server/src/ui.rs`; [ops UI](server/ops-ui.md)). |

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
| OTLP export | **Partial** | OTLP/gRPC configuration exists, but the documented initialization order occurs before the Tokio runtime while the batch exporter expects runtime context; deployment verification is needed (`falcon-server/src/main.rs`; [runtime assumptions](server/runtime.md)). |
| Graceful shutdown and task supervision | **Implemented** | SIGINT/SIGTERM root cancellation, unexpected-task shutdown, and bounded 30-second drain (`falcon-core/src/shutdown.rs`, `falcon-server/src/wiring.rs`). |
| Container image | **Implemented** | Multi-stage cargo-chef build and non-root distroless Debian 12 runtime (`deploy/Dockerfile`). |
| Local development stack | **Implemented** | Compose includes Falcon, MediaMTX, Dex, Prometheus, OpenTelemetry Collector, and an optional mosquitto profile; documentation correctly labels it non-production (`deploy/compose.yaml`). |
| Production deployment bundle | **Partial** | Reverse-proxy (nginx/Traefik) and backup/restore runbooks are supplied ([reverse proxy](operations/reverse-proxy.md), [backup/restore](operations/backup-restore.md)); no Kubernetes manifests, GPU pass-through, model provisioning, or production identity-provider recipe exists. |
| Automated tests | **Implemented** | Unit/property tests, shared testkit, API/OIDC/pagination/end-to-end tests, ffprobe validation, optional real-model inference tests, and server smoke tests ([testing](operations/testing.md)). |
| CI automation | **Implemented** | GitHub Actions CI (check/clippy/test) plus an informational nightly benchmark workflow (`.github/workflows/ci.yml`, `.github/workflows/bench.yml`; [deployment](operations/deployment.md)). No pre-commit configuration. |
| Capacity planning | **Partial** | Criterion micro-benches and an end-to-end harness driving the release binary with baselines exist (`falcon-bench/`; [benchmarks](operations/benchmarks.md)), but no published CPU/RAM/GPU/disk sizing or camera-density table; architecture assumes units to low tens of cameras. |

## Explicitly planned items

The repository explicitly identifies only a small set of future features:

1. H.265 support as a stretch goal.
2. Decoded luma/SSIM-grade motion gating.
3. Five-point landmark face alignment.
4. HLS discontinuity handling.

Everything else marked **Not implemented** above is a gap or unspecified
direction, not a committed roadmap item.

## Documentation and implementation issues discovered

- Camera CRUD mutations still change SQLite only; live pipeline
  creation/teardown requires a restart, so the API remains ahead of runtime
  camera management even though boot reconciliation now exists.
- Streaming-robustness gaps identified by the 2026-07-17 audit (silent
  keyframe-lag loss, detection loss during DB outages, mid-stream parameter
  changes, missing fsync/orphan reconciliation, corrupt-frame session
  teardown, watermark/eviction decoupling, missing RTSP timeouts, missing CV
  decode degradation policy) are tracked as SLICES.md Phase 6 (S42–S52) and
  will be struck from this list as those slices land.
