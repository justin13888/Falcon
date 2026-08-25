# NVR market and hosting analysis

This comparison evaluates Falcon against Frigate, Blue Iris, and Shinobi using
Falcon's repository and the alternatives' official documentation. Competitor
capabilities change quickly; external claims were checked on 2026-07-16.
Falcon-side capabilities were re-verified against the repository and the
design corpus on **2026-08-15**.

**Reading this document.** Falcon rows distinguish three states and the
distinction is load-bearing: *implemented* (in the repository today),
*target design* (pinned in `docs/`, not yet built — stated as "planned",
"designed", or "committed target design"), and *boundary* (deliberately
out of scope per [philosophy](philosophy.md) T1, and therefore not a gap
that will ever close). Nothing marked target design is shipped code.

## Executive view

Falcon's current differentiators are a compact Rust/GraphQL architecture,
encrypted and redundantly addressable object storage, OIDC, strong
observability, and MQTT/Home Assistant event integration. Its largest
product gaps remain the lack of a full operator dashboard (the minimal
`/ui` ops page covers status and live view only), dynamic runtime camera
management, ONVIF/PTZ, historical playback/export, hardware video
acceleration, and packaged AI models.

Several of those have moved category since the last revision. A
first-party web NVR frontend (playback timeline, live camera
administration, PTZ, face management, zone editing), NVDEC-with-CPU-fallback
analysis decode, and sound event classification are now **committed target
design** rather than open gaps — pinned in `docs/`, and none of them
implemented. Host sizing is now addressed by
`docs/operations/host-setup.md`. Email/push/SMS notification delivery has
moved the other way: it is a **pinned boundary** Falcon will not close.

Frigate is the strongest AI-first local alternative: it combines tracking,
zones, review workflows, rich local enrichments, many accelerators, and deep
Home Assistant integration. Blue Iris is the broadest polished Windows VMS,
with mature camera/device control, remote clients, alert actions, and built-in
AI in version 6. Shinobi offers the broadest open, plugin-oriented traditional
NVR surface, including a dashboard, REST/WebSocket APIs, PTZ, triggers, and
detector plugins, but has a heavier multi-service runtime.

## Product and platform comparison

| Area | Falcon | Frigate | Blue Iris | Shinobi |
|---|---|---|---|---|
| Primary positioning | Headless, API-first surveillance server | Local AI NVR designed around Home Assistant | Commercial Windows VMS/NVR | Web-based, extensible NVR/VMS |
| License/model | AGPL-3.0 source | Open-source core; optional Frigate+ services/models | Proprietary paid license; up to 128 cameras | Open-source/community plus subscription/commercial offerings |
| Operator UI | Implemented: minimal `/ui` ops page (camera status + live HLS); GraphQL Playground. Committed target design: a first-party web NVR frontend with playback timeline, live camera administration, PTZ, face management, and zone editing — designed, none of it built | Full responsive live, review, explore, export, and settings UI | Native Windows console, UI3 web app, and mobile apps | Full browser dashboard and administrative UI |
| Camera ingest | RTSP H.264 (`rtsp://`/`synthetic://` only; other schemes rejected at config load) | FFmpeg/go2rtc camera inputs and restreaming | Network/USB/analog/Desktop sources; broad codec/device support | FFmpeg-based monitors and broad stream inputs |
| Recording | H.264 fMP4 segments, continuous or approximate motion gate | Continuous/event-aware recording, retention, review and exports | Continuous/periodic/motion/audio triggered; multiple file formats | Continuous, event, motion and timelapse workflows |
| Live delivery | Plain HLS | MSE/WebRTC/go2rtc and RTSP restream, including two-way-talk paths | Native console, web and mobile remote live view | Browser streams, embeds and API stream access |
| Historical UX/export | Implemented: metadata API only. Committed target design: playback timeline and export in the first-party frontend — not implemented | Review/History/Explore and normal or timelapse exports | Mature clips/alerts/timeline playback and export | Videos, alarms, timelapse and file APIs/UI |
| Camera control | Present-tense gap narrowing: the ONVIF Profile S client (discovery, stream URIs, device information, PTZ service calls) is implemented as a library ([stream/onvif](stream/onvif.md)); no runtime surface consumes it yet. The GraphQL PTZ contract is designed, and live camera administration is committed target design | Camera-specific integrations and go2rtc; HA ecosystem | PTZ, IR, listen/talk and broad device management | ONVIF and custom GET/PUT/POST PTZ through UI/API |
| API/integration | GraphQL queries/mutations/subscriptions; MQTT publishing with Home Assistant discovery | HTTP API, MQTT, Home Assistant integration | Built-in web server/API and alert actions | REST API and WebSocket; dashboard itself uses the API |
| Notifications/actions | MQTT events (detections, faces, camera state, health) with HA discovery, plus GraphQL subscriptions. Email/push/SMS delivery is a **pinned architectural boundary**, not a missing feature ([philosophy](philosophy.md) T1): automation consumers own delivery, preferences, quiet hours, and device registries | MQTT, Home Assistant and native web-push workflows | Rich action sets including email, push, sound and programs/scripts | Event filters, alarms, MQTT/SMTP/FTP/ONVIF triggers, multi-camera actions |
| Authentication | External OIDC/JWT; user/admin roles | Local users/auth plus HA deployment patterns | Built-in users and permission-based viewing | Users, groups and API/session keys |
| Storage | Filesystem or S3-compatible; fallbacks, replicas, optional AEAD | Local recording storage and retention | Local Windows volumes/folders | Local/server storage with database-backed management |
| Deployment scale | Single host, units to low tens assumed | Single local host; detector capacity scales by accelerator | Single Windows host, advertised up to 128 cameras | Dedicated host through large server deployments; cluster/plugin modes exist |

Sources: [Frigate introduction](https://docs.frigate.video/), [Frigate restreaming](https://docs.frigate.video/configuration/restream/), [Frigate recording](https://docs.frigate.video/configuration/record/), [Blue Iris product and requirements](https://blueirissoftware.com/), [Shinobi API](https://docs.shinobi.video/api), and [Shinobi detection/event index](https://docs.shinobi.video/detect).

## AI capability comparison

| AI capability | Falcon | Frigate | Blue Iris | Shinobi |
|---|---|---|---|---|
| Motion prefilter | Encoded-payload-size delta; real image gate planned | CPU motion regions/masks drive detector work | Motion/audio triggers plus AI confirmation/cancellation | CPU motion detection and masks/events |
| General object detection | Local YOLOv8-style ONNX; COCO-80 | Local object detection/tracking with configurable models and labels | Version 6 built-in AI; external CodeProject.AI/Blue Onyx options remain | TensorFlow, Coral, YOLO, DeepStack and custom detector plugins |
| Object tracking and zones | No tracking or spatial zones | Mature tracking, zones, masks, object filters, alerts vs detections | AI objects feed alerts and action rules; camera zones/masks available | Detection regions, event filters and monitor triggers |
| Face recognition | RetinaFace + ArcFace + cosine identity matching | Local face recognition enrichment | Built-in/external face identification and known/unknown face workflow | TensorFlow facial-recognition plugin |
| Face alignment | Crop/resize; five-point alignment planned | Packaged enrichment workflow | Provider-managed | Plugin-dependent |
| License-plate recognition | None | Local YOLO plate detection plus PaddleOCR | Built-in/external ALPR with known/bad/custom plate lists | Plugin/custom-detector dependent; not a comparable core workflow in cited docs |
| Semantic search | None | Local Jina AI embeddings; text/image search and similarity triggers | None documented as a core feature | None documented as a core feature |
| Generative AI | None | Object descriptions and review summaries through local/remote providers | None documented as a core feature | None documented as a core feature |
| Audio/sound event detection | Committed target design: a four-class sound event classification subsystem (YAMNet-derived ONNX), with classified events published on the bus and optionally triggering recording. Not implemented; no speech transcription designed or planned | Audio event detection over an AudioSet-derived vocabulary, plus optional speech transcription | Audio triggers can start recording and feed alert rules; no comparable classification vocabulary documented | Audio/event capabilities exist via plugins; no comparable first-party classification workflow documented |
| Audio AI (transcription) | None | Audio event detection and optional speech transcription | Audio sensing, but no comparable transcription workflow documented | Audio/event capabilities, but no comparable transcription workflow documented |
| AI event correlation | Detection/face events, but no recording/segment linkage | Tracked objects are grouped into review items with recording context | AI integrates with alerts, clips and actions | Detector events integrate with alarms, recordings and filters |
| Model delivery | User supplies local ONNX files; absent files yield inert stubs | Default/container models plus several custom/Frigate+ paths | Built-in AI in v6, plus external provider options | Plugins install their own engines/models |
| Inference scheduling | Sampled keyframes, default 500 ms/camera; serialized sessions | Motion regions and tracking reduce detector work | Per-camera AI settings and provider pipeline | Per-monitor/plugin configuration |

Frigate's AI breadth includes independent enrichments such as semantic search,
face recognition and LPR; its documentation recommends at least 8 GB RAM for
enrichments. Semantic search specifically requires AVX/AVX2 and 8 GB minimum,
with 16 GB and a GPU recommended. See [Frigate planning](https://docs.frigate.video/frigate/planning_setup/), [enrichment acceleration](https://docs.frigate.video/configuration/hardware_acceleration_enrichments/), [semantic search](https://docs.frigate.video/configuration/semantic_search/), and [LPR](https://docs.frigate.video/configuration/license_plate_recognition/).

Blue Iris version 6 now advertises built-in AI. Its current manual documents
face identification and automatic plate recognition; CodeProject.AI remains an
external option. See the [Blue Iris product page](https://blueirissoftware.com/)
and [current manual](https://blueirissoftware.com/blueiris.pdf).

Shinobi's official documentation lists TensorFlow, Coral, YOLO, DeepStack,
facial-recognition, and custom detector plugins. This is flexible, but the
operational quality and hardware support can vary by plugin. See
[object detection](https://docs.shinobi.video/detect/object) and
[detector plugin development](https://docs.shinobi.video/create/detector-plugin).

## Hosting and hardware comparison

| Requirement | Falcon | Frigate | Blue Iris | Shinobi |
|---|---|---|---|---|
| Supported host | Documented target: linux/amd64 glibc; Docker supplied | Docker on Linux; bare-metal Debian-based host recommended; Home Assistant App available | Windows 10 64-bit minimum; Windows 11 recommended | Dedicated Ubuntu 22.04 recommended; Docker and several Linux/macOS paths documented |
| Core services | One Falcon process, SQLite, filesystem/S3 | Frigate container, FFmpeg/go2rtc; MQTT optional but required for HA integration | One Windows application/service; optional AI provider | Node.js, FFmpeg and MariaDB; PM2/install tooling |
| Baseline RAM | Unspecified | Workload-dependent; 8 GB minimum for enrichments | 8 GB minimum; recommendation adds roughly 1 GB per high-MP camera | Official tables start around 4–6 GB for five cameras and scale substantially |
| CPU baseline | Unspecified; software H.264 decode | AVX + AVX2 required; modern Intel/AMD recommended | Newer Intel minimum; Core/Ultra recommended | Intel/AMD dedicated host; official tables vary by resolution/count |
| Video decode acceleration | Committed target design: NVDEC primary with CPU fallback, for analysis decode only (no encoder). Not implemented — decode is software today | Strongly recommended; Intel/AMD/NVIDIA/Rockchip and platform presets | GPU integration; current product recommends optional NVIDIA | FFmpeg/NVIDIA deployment options; workload-specific |
| AI on CPU | ORT CPU default; performance not benchmarked | CPU detector exists but is not recommended; OpenVINO CPU is preferable | Built-in AI runs on capable hardware; exact sizing is workload-dependent | CPU possible at small scale, but official object-detection sizing says GPU mandatory |
| AI accelerators | Optional CUDA source feature only | Hailo, Coral, OpenVINO Intel GPU/NPU, NVIDIA ONNX/TensorRT, ROCm, Apple Silicon, RKNN, MemryX, Synaptics and community Jetson paths | Optional NVIDIA; built-in AI and external-server options | NVIDIA and Coral/plugin-dependent paths |
| Storage guidance | Implemented: retention config, disk free-space watermark, bench harness. Sizing formulas and a ~50-camera-per-node target are now specified in `docs/operations/host-setup.md`; the guide is written, the figures are design targets rather than measured maxima | Camera/bitrate/retention dependent; project supplies planning guidance | 7200+ RPM disks and/or SSD recommended | Detailed estimates by count, resolution and continuous/event retention |
| Container GPU readiness | Not supplied | Purpose-built images/device mappings documented | Not a container-first product | NVIDIA Dockerfile/install path documented |
| High availability | None | Primarily single-host; external ecosystem may supervise it | Single Windows server; multiple installations manageable from clients | Cluster/plugin and central-management options, with added complexity |

Sources: [Frigate installation](https://docs.frigate.video/frigate/installation/), [Frigate recommended hardware](https://docs.frigate.video/frigate/hardware/), [Blue Iris minimum/recommended requirements](https://blueirissoftware.com/), [Shinobi installation](https://docs.shinobi.video/installation), and [Shinobi hardware sizing](https://docs.shinobi.video/installation/hardware).

### Falcon's concrete hosting requirements today

- Build: Rust 1.90, a C compiler and NASM for source-built OpenH264; the
  workspace uses ONNX Runtime's dynamically loaded runtime mode.
- Runtime: the supplied image is a non-root distroless Debian 12 container,
  exposes port 3000, and expects persistent SQLite/segment storage plus
  environment- or file-delivered secrets.
- Video: RTSP cameras must deliver H.264. Every analysis keyframe is decoded in
  software, so camera count, resolution, keyframe cadence and scene activity
  all affect CPU load.
- AI: local YOLO/RetinaFace/ArcFace ONNX files are required for real inference.
  The normal image builds CPU inference only. CUDA needs a custom feature build,
  compatible ONNX Runtime/CUDA libraries, NVIDIA driver/container pass-through,
  and model provisioning; none is pinned or automated by this repository.
- Storage: capacity is approximately aggregate camera bitrate multiplied by
  retention time, plus metadata and encryption overhead. The `falcon-bench`
  harness produces repeatable throughput/resource measurements, and
  `docs/operations/host-setup.md` now publishes sizing formulas; those
  formulas are design targets, not measurements from a validated fleet.
- Scale: `docs/operations/host-setup.md` sets a ~50-camera-per-node target.
  Older design documentation assumes units to low tens of cameras, and there
  is still no evidence-backed maximum camera count.

## Strategic position and gaps

### Where Falcon is notably stronger

1. **Storage security and topology.** Neither competitor documentation makes
   per-segment AEAD, ordered fallback storage, asynchronous replicas, and
   S3-compatible object storage as central and explicit as Falcon does.
2. **API and identity architecture.** Typed GraphQL plus subscriptions and a
   pure OIDC resource-server model are unusually clean foundations for custom
   integrations and enterprise identity.
3. **Operational internals.** Dependency-aware readiness, Prometheus, optional
   OTLP, structured logs, explicit task supervision, and a compact single binary
   are strong platform primitives.
4. **Replaceable boundaries.** Traits around ingest, storage, muxing, detection,
   embedding, and auth make the codebase suitable for controlled extension.

### Where alternatives are materially ahead

1. **Usable product surface.** All three alternatives have operator dashboards,
   historical playback, exports, camera setup, and mature remote viewing.
   Falcon's equivalents are designed but unbuilt, so this gap is real today
   regardless of the roadmap.
2. **Camera ecosystem.** PTZ/ONVIF, audio, two-way talk, codec breadth, discovery,
   restreaming, and device compatibility are established elsewhere.
3. **Actionable events.** Alternatives connect detections to clips, zones,
   alerts, push/automation, MQTT, scripts, and review workflows. Falcon exposes
   events but does not yet turn them into a complete operator workflow. Part
   of this gap closes with the planned frontend; the delivery part
   (email/push/SMS) does not close and is not meant to — it is delegated to
   the automation layer by design. The honest tradeoff: **a user without
   Home Assistant or an equivalent automation platform genuinely gets less
   out of Falcon than a Frigate user does.** That is an accepted cost of the
   boundary, not an oversight, and it should weigh against Falcon for buyers
   who want a self-contained alerting product.
4. **AI packaging and breadth.** Frigate is far ahead in accelerator coverage,
   tracking, zones, LPR, semantic search, and GenAI. Blue Iris packages AI into
   the commercial product. Shinobi provides a broad plugin ecosystem.
5. **Capacity confidence.** Competitors publish at least minimum requirements or
   concrete sizing examples. Falcon now has a benchmark harness with baselines
   and a published sizing guide (`docs/operations/host-setup.md`, with sizing
   formulas and a ~50-camera-per-node target), which substantially narrows
   this gap. What is still missing is *validation*: the competitors' figures
   reflect large deployed fleets, while Falcon's are derived targets.

## Recommended market priorities

These are market recommendations. Several now coincide with committed
target design (priorities 1, 2, and 5 in particular) — where they do, the
design is pinned in `docs/` and the implementation is still outstanding.
Where they do not, they remain suggestions rather than commitments, and
none of them overrides a T1 boundary.

| Priority | Capability | Rationale |
|---|---|---|
| 1 | Extend boot-time camera reconciliation into full runtime lifecycle management | Boot reconciliation shipped; live create/stop/reconfigure would make existing camera mutations truthful. |
| 2 | Deliver historical playback/export and grow the `/ui` ops page into an operator dashboard | Converts the server from an integration substrate into a usable NVR. |
| 3 | Correlate detections/faces to segments and add zones/tracking | Makes AI events actionable and closes the largest data-model gap. |
| 4 | Package models and production GPU deployment | Prevents silent inert AI and makes CUDA a supportable feature rather than a build option. |
| 5 | Add hardware decode and publish repeatable sizing benchmarks | Improves density and allows buyers to select CPU/RAM/GPU/storage confidently. |
| 6 | Add ONVIF/PTZ | MQTT/HA integration shipped, the GraphQL PTZ contract is designed, and the ONVIF Profile S client library is implemented ([stream/onvif](stream/onvif.md)); wiring it to the PTZ mutations and `camera-test` is the remaining expected camera integration work. Outbound *notification* delivery (email/push/SMS) is deliberately excluded — see the T1 boundary; a generic webhook sink would be an event transport, not a notification feature, and is unscheduled. |
| 7 | Expand AI selectively | LPR is a more direct surveillance need than GenAI; semantic search can follow after event/clip UX is sound. |

Falcon should not attempt to match every alternative immediately. Its most
credible niche is a secure, headless, automation-friendly NVR with excellent
storage and identity primitives. The next product work should make that niche
operationally complete before pursuing the broad AI catalogue led by Frigate.
