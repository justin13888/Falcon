# CV pipeline (detection scheduler)

**Owns:** `falcon-cv/src/scheduler.rs`, `falcon-cv/src/decoder.rs`, `falcon-cv/src/deferred.rs`, `falcon-cv/src/error.rs`
**Related:** [detection.md](detection.md), [face.md](face.md), [models.md](models.md), [audio.md](audio.md), [../stream/keyframes.md](../stream/keyframes.md), [../core/event-bus.md](../core/event-bus.md), [../server/wiring.md](../server/wiring.md), [../configuration.md](../configuration.md), [../db/repositories.md](../db/repositories.md)

## Purpose

The `DetectionScheduler` is the driver of the analysis dataflow
([architecture](../architecture.md), Dataflow 2): it consumes keyframes from
the stream side, turns them into pixels, runs object detection and (optionally)
face recognition, and emits the results as database rows plus event-bus events.
This document also owns the keyframe decoder abstraction and the `CvError`
taxonomy shared by all of `falcon-cv`.

## Design

### Input: `SchedulerKeyframe`

The scheduler is driven by any `Stream<Item = SchedulerKeyframe>`
(`scheduler.rs:218`). `SchedulerKeyframe` (`scheduler.rs:84`) carries
`camera_id: CameraId` and `payload: bytes::Bytes` (an Annex-B framed access
unit). It deliberately **mirrors** the essential fields of
`falcon_stream::KeyframeNotice` rather than importing it (see D1); the
composition root maps one to the other
(`falcon-server/src/wiring.rs:753`).

### Per-keyframe flow

```
SchedulerKeyframe
   │ 1. sampling throttle: per-camera min interval (detection.interval)   ── skip if too soon
   ▼
KeyframeDecoder::decode  ──▶ DynamicImage (RGB)
   │ 2. ObjectDetector::detect                                            ── falcon_cv_detect_seconds
   ▼
detections
   │ 3. drop confidence < min_confidence
   │ 4. per-(camera, label) debounce (monotonic Instant)                  ── skip if within event_debounce
   ▼
   5. DetectionRepo::insert(DetectionEventRow)   THEN
   6. EventBus::publish(DetectionEvent)                                   ── falcon_cv_detection_events_total
   │
   ▼ (if face_enabled)
   7. FaceDetector::detect_faces → take(max_faces_per_frame)
      → crop (clamped to image bounds) → FaceEmbedder::embed
      → FaceMatcher::match_face
      → FaceRepo::record_match THEN publish FaceMatchEvent                ── falcon_cv_face_matches_total
```

All steps below are implemented, including the step-1 sampling throttle.
Details:

- **Sampling throttle (step 1).** `SchedulerConfig::sample_interval: Duration`
  is populated from the `detection.interval` config key (default 500 ms,
  `falcon-core/src/config.rs:502`). The scheduler keeps a per-camera
  `HashMap<CameraId, DateTime<Utc>>` of the last *processed* keyframe's time —
  taken from the injected `Clock` — and drops any keyframe arriving within
  `sample_interval` of it, **before** decode and inference, so a skipped
  keyframe costs nothing (`DetectionScheduler::should_process`). A skipped
  keyframe never advances the window, so a steady feed is sampled at roughly
  one keyframe per `sample_interval` per camera; `sample_interval = 0` disables
  the throttle. The throttle bounds inference cost per camera; the debounce
  (step 4) separately bounds event *emission* after inference. The two are
  independent controls. The throttle reads the injected `Clock` rather than a
  raw `Instant` so it is deterministically testable (see D3).
- **Decode (step 2).** `KeyframeDecoder::decode(&[u8]) -> DynamicImage`
  (`decoder.rs:22-27`). See "Decoders" below.
- **Confidence filter (step 3).** Detections below
  `SchedulerConfig::min_confidence` are dropped (`scheduler.rs:331`).
- **Debounce (step 4).** A `parking_lot::Mutex<HashMap<(CameraId, String),
  Instant>>` (`scheduler.rs:100`) records the last emission per (camera, label).
  A detection within `event_debounce` of the previous emission for the same
  key is dropped (`scheduler.rs:334-347`); otherwise the event proceeds and
  the entry is updated once the row is persisted or deferred-enqueued —
  the entry records the last *emission*, so a failed, unqueued insert never
  arms it (`scheduler.rs:357-373`). Monotonic `Instant`, not wall clock.
- **Persist-then-publish (steps 5–6).** The `DetectionEventRow` is inserted
  (`scheduler.rs:357`) *before* the `DetectionEvent` is published on the bus
  (`scheduler.rs:380`) — see D2. `occurred_at` comes from the injected `Clock`
  (`scheduler.rs:351`); `recording_id`/`segment_id` are `None` (keyframes are
  not currently correlated to segments).
- **Face pipeline (step 7).** Runs only when `face_enabled` and all three of
  detector/embedder/matcher were supplied (`scheduler.rs:404`). At most
  `max_faces_per_frame` faces are processed (`scheduler.rs:411`). The face
  crop clamps the bbox to image bounds and falls back to the whole image if
  the clamped box is empty (`scheduler.rs:465`). Each successful match is
  written via `FaceRepo::record_match` (`scheduler.rs:432`) and then published
  as `FaceMatchEvent` (`scheduler.rs:444`) with the identity name resolved
  from the DB (`"unknown"` if the identity row is missing, `scheduler.rs:418-420`).
  A face-pipeline error is logged and does **not** fail the keyframe
  (`scheduler.rs:317`).

### `SchedulerConfig`

| Field | Default | Config source | Pinned at |
|---|---|---|---|
| `event_debounce` | 10 s | `detection.event_debounce` | `scheduler.rs:54`, `config.rs:506` |
| `min_confidence` | 0.45 | `detection.confidence_threshold` | `scheduler.rs:56`, `config.rs:505` |
| `face_enabled` | `true` | `face.enabled` | `scheduler.rs:58`, `config.rs:517` |
| `max_faces_per_frame` | 8 | — (no config key) | `scheduler.rs:60`, `wiring.rs:725` |
| `sample_interval` | 500 ms | `detection.interval` | `scheduler.rs:50`, `config.rs:502` |
| `decode_failure_threshold` | 10 | `detection.decode_failure_threshold` | `scheduler.rs:65`, `config.rs:507` |

### Run loop and cancellation

`DetectionScheduler::run(stream, cancel)` (`scheduler.rs:218`) is a `biased`
`tokio::select!` loop: cancellation wins over the next keyframe; stream end
returns `Ok(())`. A failed keyframe is logged, counted
(`falcon_cv_keyframe_errors_total`, `scheduler.rs:243`), and the loop
continues — one bad keyframe never kills the scheduler.

**Deferred writes (`DeferredWriteQueue`, `deferred.rs`).** A DB outage
used to drop detection/face rows silently. Insert failures now enqueue
the row into a bounded FIFO (`detection.write_retry_capacity`, default
512 entries shared across kinds; `detection.write_retry_max_age`, default
5 m) that the run loop flushes every 5 s (`DEFERRED_FLUSH_INTERVAL`),
FIFO, stopping at the first failure — the interval is the backoff. The
bounds are hard and loud: overflow drops the *oldest* entry (freshest
data wins) and expiry drops at flush, each with an `error!` naming the
row and the tuning keys, `falcon_cv_deferred_dropped_total{kind,reason}`,
and a `cv:persistence` degradation; draining to empty recovers. Queue
depth rides the `falcon_cv_deferred_depth` gauge.

**Decision — deferred rows still publish their live event immediately.**
Alert timeliness beats row/event consistency: an admin should see the
detection now, not after the DB recovers. Consequence:
`acknowledgeDetection` on a deferred event may transiently return
NOT_FOUND until the row flushes (documented in
[../api/graphql.md](../api/graphql.md)). Rejected: holding the event with
the row (alerts delayed or lost during exactly the outages where they
matter most).

**Decode-failure degradation.** Per-frame error isolation alone would let
a camera whose *every* keyframe fails to decode (codec mismatch, chronic
corruption) stay invisibly broken — analysis silently produces nothing
while the camera looks Healthy. Each decode failure counts
`falcon_cv_decode_failures_total{camera}` and bumps a per-camera
consecutive counter; at `detection.decode_failure_threshold` (default 10)
the `cv:camera:{id}` health component degrades (edge-triggered
`HealthSignal`, [../core/event-bus.md](../core/event-bus.md) — one event
per episode, admin-visible via `systemHealth` and MQTT, with the config
key named in the detail). The first successful decode resets the counter
and recovers the component. `0` disables the signal; failures still count.

### Decoders

`KeyframeDecoder` (`decoder.rs:15`): `async fn decode(&self, keyframe: &[u8])
-> Result<DynamicImage, CvError>` plus `name()` for metrics.

The CV keyframe decode path is the **only** decoder in Falcon. The recording
path is pure passthrough remux and never decodes
([stream/recording.md](../stream/recording.md) D3), and HLS serves the same
stored bytes ([stream/hls.md](../stream/hls.md)). Hardware acceleration
therefore has exactly one consumer, and its entire benefit accrues here — see
D6.

#### Backend selection

`decode.backend` selects the production decoder: `auto` (default), `nvdec`, or
`cpu`. Selection happens **once at startup**, in the composition root
([server/wiring.md](../server/wiring.md)), never per keyframe.

| Value | Behaviour |
|---|---|
| `auto` | probe for a usable NVDEC device; on success use `NvdecDecoder`, otherwise fall back to the CPU backend and emit a `WARN` naming the probe failure reason |
| `nvdec` | require NVDEC; a failed probe is a **startup abort**, not a fallback (the operator asked for it explicitly, T4 loud failures) |
| `cpu` | use the CPU backend unconditionally; no probe is run |

**The `auto` fallback is loud.** A single `WARN` line at startup names the
selected backend, the rejected backend, and the concrete reason — no CUDA
driver, no NVDEC-capable device, driver/runtime version mismatch, all decode
sessions in use, or codec unsupported by this GPU generation. Silent
degradation to CPU on a 50-camera deployment is a performance cliff that looks
like an unexplained CPU regression; the operator must be told at boot and must
be able to see it later from metrics alone (below).

The probe is a real capability check, not a device-file existence check: it
initializes a decoder context and tears it down. A device that exists but
cannot allocate a decode session fails the probe and falls back.

#### `NvdecDecoder` (production, GPU)

Decodes Annex-B keyframe access units on the GPU and copies the surface back
to host memory as RGB. `name()` = `"nvdec"`. Failures surface as
`CvError::NalDecode`, identically to the CPU backend, so the decode-failure
degradation path below is backend-agnostic.

Pinned codec coverage, subject to GPU generation:

| Codec | Bit depth | Covered |
|---|---|---|
| H.264 (AVC) | 8-bit | yes |
| H.265 (HEVC) | 8-bit | yes |
| H.265 (HEVC) | 10-bit (Main10) | yes, Pascal and newer |
| H.264 | 10-bit | no — NVDEC does not decode High10 H.264; falls to the CPU backend |

A codec the probed device cannot decode is treated the same as a failed probe
for that camera's stream: the WARN names the codec and the decoder used
instead. Decode concurrency is bounded by the GPU's NVDEC session limit;
consumer cards cap decode sessions, so at high camera counts the scheduler's
sampling throttle (`detection.interval`) is what keeps demand under that cap.

#### `OpenH264Decoder` (production, CPU)

Decodes H.264 Annex-B keyframe access units to RGB in-process via the
`openh264` crate, reporting failures as `CvError::NalDecode`. `name()` =
`"openh264"`. A fresh `openh264` decoder is created per `decode` call so
decoding is stateless and safe to share across interleaved cameras (no decoder
state leaks between cameras); the CPU-bound decode runs on `spawn_blocking`.
See D4 for the build/licensing trade-off.

**`openh264` is H.264-only.** CPU H.265 decode has no implementation pinned:
see D7, which records it as an explicitly open question rather than a settled
design.

#### `ConstantDecoder` (tests only)

Returns a fixed blank RGB image, default 640×480, `name()` = `"constant"`.
Gated behind the `test`/`mocks` cfg so it is compiled only for unit tests and
never wired in production.

#### Observability of backend state

Backend state is observable from metrics alone, without reading boot logs:

- `falcon_cv_decode_backend_active{backend}` — gauge, `1` for the selected
  backend and `0` for every other known backend value (`nvdec`, `openh264`),
  set once at startup. An operator alerts on
  `falcon_cv_decode_backend_active{backend="openh264"} == 1` where GPU decode
  was expected.
- `falcon_cv_decode_seconds{backend}` — histogram, per-keyframe decode wall
  time, labelled by `KeyframeDecoder::name()`. The label is the backend name,
  which is low cardinality (architecture A3).
- Health component **`cv:decode`** — a process-wide `HealthSignal`
  ([../core/event-bus.md](../core/event-bus.md)), degraded at startup when
  `decode.backend = auto` probed NVDEC and fell back to CPU, with the probe
  failure reason as the `detail`. It never recovers within a process, because
  backend selection never re-runs; a restart after fixing the driver clears
  it. This makes the fallback visible through `systemHealth`, the
  `health/cv:decode` MQTT topic, and a `system_events` row — the same three
  surfaces every other degradation uses.

The existing per-camera decode-failure degradation (`cv:camera:{id}`,
`detection.decode_failure_threshold`) is **unchanged** and orthogonal:
`cv:decode` reports *which backend is running*, `cv:camera:{id}` reports *that
one camera's keyframes will not decode*.

### Metrics

| Metric | Type | Labels | Recorded at |
|---|---|---|---|
| `falcon_cv_keyframes_processed_total` | counter | — | keyframe fully handled (`scheduler.rs:321`) |
| `falcon_cv_keyframe_errors_total` | counter | — | keyframe handling failed (`scheduler.rs:243`) |
| `falcon_cv_decode_failures_total` | counter | `camera` | every keyframe-decode failure (`note_decode_failure`; drives `cv:camera:{id}` degradation) |
| `falcon_cv_deferred_dropped_total` | counter | `kind` ∈ {`detection`, `face_match`}, `reason` ∈ {`overflow`, `expired`} | deferred row dropped — data lost (`deferred.rs`) |
| `falcon_cv_deferred_depth` | gauge | — | current deferred-write queue depth (`deferred.rs`) |
| `falcon_cv_decode_backend_active` | gauge | `backend` ∈ {`nvdec`, `openh264`} | set once at startup: `1` for the selected backend, `0` for the others (`decoder.rs`) |
| `falcon_cv_decode_seconds` | histogram | `backend` | per-keyframe decode wall time (`decoder.rs`) |
| `falcon_cv_keyframe_total_seconds` | histogram | — | decode + detect + faces wall time (`scheduler.rs:320`) |
| `falcon_cv_detect_seconds` | histogram | `detector` | object-detect inference only (`scheduler.rs:312`) |
| `falcon_cv_detection_events_total` | counter | `label` | per emitted (post-debounce) event (`scheduler.rs:392`) |
| `falcon_cv_face_matches_total` | counter | — | face matches emitted, incremented by count per frame (`scheduler.rs:459`) |

Catalogued in [core/observability.md](../core/observability.md).

### Error taxonomy (`CvError`, `error.rs:8`)

| Variant | Raised by |
|---|---|
| `ModelNotFound { path }` | `ModelStore::ensure` ([models.md](models.md)) |
| `IntegrityFailed { path, expected, actual }` | `ModelStore::ensure` on SHA-256 mismatch |
| `Ort(ort::Error)` | ORT session build/run ([detection.md](detection.md), [face.md](face.md)) |
| `Image(image::ImageError)` | reserved for image codec failures; currently unraised |
| `InvalidDimensions { width, height }` | `image_ops` tensorizers on input exceeding the target side ([detection.md](detection.md) shared preprocessing) |
| `NalDecode(&'static str)` | keyframe decoding (`OpenH264Decoder`) |
| `Scheduler(String)` | catch-all: blocking-task panics, unexpected model output shapes |
| `Database(DbError)` | repo calls from the scheduler |
| `Io(std::io::Error)` | model file reads |

## Decisions

- **D1 — Mirror `KeyframeNotice`, don't depend on `falcon-stream`.**
  `SchedulerKeyframe` duplicates the fields the scheduler needs
  (`scheduler.rs:84`) so `falcon-cv` depends only on core + db
  ([architecture](../architecture.md) layering table); the mapping lives in
  the composition root (`wiring.rs:753`). Rejected: depending on
  `falcon-stream` (couples the CV crate to the whole streaming stack and
  invites a dependency cycle once stream wants CV types); moving the notice
  type into `falcon-core` (would drag codec/stream vocabulary into the
  vocabulary crate, against architecture D6).
- **D2 — Insert the row, then publish the event.** The DB row is the durable
  record; the bus is lossy fan-out. Publishing only after a successful insert
  means a subscriber can always re-read what it saw on the bus
  (`scheduler.rs:357-391`; instance of architecture D4).
- **D3 — Two independent rate controls.** The sampling throttle
  (`detection.interval`, pre-decode) bounds *compute*; the per-(camera, label)
  debounce (`detection.event_debounce`, post-inference) bounds *event noise*.
  Debounce alone cannot save CPU because it runs after inference
  (`scheduler.rs:51-55`); throttle alone cannot deduplicate a person standing
  in frame. The debounce uses monotonic `Instant` (architecture A4); the
  throttle instead keys on the injected `Clock`'s wall-clock time so it can be
  driven deterministically in tests. That trade is acceptable here — a
  keyframe-sampling window is best-effort compute shedding, not a
  security-sensitive retention boundary, so a small backward NTP step at worst
  processes one extra keyframe.
- **D4 — In-process `openh264` decoding over an ffmpeg subprocess.** One
  keyframe every few hundred milliseconds per camera does not justify a
  subprocess pipeline, its lifecycle supervision, or the container-image
  weight of ffmpeg; an in-process safe-Rust-wrapped decoder keeps the failure
  domain inside `CvError`. Honest licensing note: Cisco's royalty-free H.264
  patent coverage applies only to Cisco's *prebuilt* OpenH264 binaries; the
  `openh264` crate compiles the codec **from source**, so that coverage does
  not attach and any H.264 patent-royalty exposure rests with the deployer.
  The code itself is BSD-2-Clause. Rejected: linking Cisco's prebuilt binary
  (fragile download-at-build, platform matrix); ffmpeg subprocess (above);
  hardware decoders (out of scope at this scale).
- **D5 — Face-pipeline errors are non-fatal per keyframe.** Object detection
  results are already persisted by the time faces run; a face failure logs and
  moves on (`scheduler.rs:317`). Rejected: failing the keyframe (would count
  successful detections as errors).
- **D6 — Hardware decode is a first-class backend: NVDEC primary, CPU
  fallback, selected once at startup.** D4's closing "hardware decoders (out
  of scope at this scale)" is **superseded** on two grounds it did not have.
  First, H.265 is the common case on modern cameras, not an exotic one, and
  `openh264` cannot decode it at all — so the codec question and the hardware
  question are the same question. Second, the CV decode path is the *only*
  decoder in the process (recording is passthrough remux, D3 of
  [stream/recording.md](../stream/recording.md)), so a decode backend is a
  single, well-bounded seam rather than a transcoding pipeline; this does not
  reopen the transcoding rejection ([stream/recording.md](../stream/recording.md)
  D6), which stands. The abstraction is deliberately thin: `KeyframeDecoder`
  already exists, so a backend is one more impl plus a startup probe, and the
  scheduler is untouched. The default is `auto` because the common deployment
  has no GPU and must keep working; `nvdec` aborts on a failed probe because an
  explicit request that silently does something else is exactly the failure T4
  forbids. Rejected: per-keyframe backend selection (probes on the hot path,
  and a backend that flaps is worse than one that is wrong loudly at boot);
  making CPU the default and requiring opt-in GPU (leaves the majority of GPU
  deployments accidentally on CPU); silent fallback with no signal (the
  performance cliff this decision exists to make visible).
- **D7 — OPEN QUESTION: CPU H.265 decode has no chosen implementation.** This
  is unresolved and is recorded as unresolved rather than papered over.
  `openh264` is H.264-only and there is no mature pure-Rust HEVC decoder, so a
  CPU H.265 fallback almost certainly requires FFI to a C library. That
  collides with T2 (minimal dependencies) and with the standing no-ffmpeg
  rejections in [stream/ingest.md](../stream/ingest.md) D2,
  [stream/recording.md](../stream/recording.md) D3, and D4 above. Note
  precisely what those rejections rejected: an **ffmpeg subprocess** —
  per-camera process supervision, pipe buffering, opaque failure modes, an
  external binary in the image. An in-process FFI library is a materially
  different tradeoff (failure domain stays inside `CvError`, no process
  lifecycle) and must be argued on its own terms — build complexity, C attack
  surface in a process that holds camera credentials, `unsafe` glue against the
  workspace `unsafe_code = "forbid"`, and image weight — not by citing the
  subprocess rejection as if it settled the matter. The three candidates:
  1. **ffmpeg FFI** (`ffmpeg-next` or similar) — widest codec coverage, one
     dependency covers every future codec; heaviest build and license surface
     (LGPL/GPL configuration matters against AGPL-3.0 redistribution), largest
     C attack surface.
  2. **`libde265` FFI** — narrow, HEVC-only, far smaller than ffmpeg; less
     maintained, and each future codec repeats the exercise.
  3. **NVDEC-only for HEVC, no CPU fallback** — zero new dependencies; an
     H.265 camera on a GPU-less host then gets *no* CV analysis, which must
     degrade loudly (per-camera WARN plus `cv:camera:{id}` degradation) rather
     than looking like a camera that simply never detects anything.

  Whichever is chosen **must amend T2 in [philosophy.md](../philosophy.md)
  openly, in the same PR**, adding it to the T2 case law with its rationale —
  a new C dependency is exactly the kind of change the tenets exist to make
  argued rather than incidental. Option 3 needs no amendment but needs the
  degradation path specified. The decision is **deferred pending evaluation**
  (build matrix, image size delta, licensing review); until it lands, the
  design pinned here is the backend *interface* plus the NVDEC backend, and
  H.265 on a CPU-only host is unsupported.

## Assumptions

- **A1** — Keyframe payloads are complete Annex-B access units with in-band
  parameter sets (SPS/PPS) sufficient for stateless decode (architecture A2).
  If a camera emits parameter sets out-of-band only,
  `KeyframeNotice.params` exists on the stream side
  (`falcon-stream/src/keyframe.rs:45`) and `SchedulerKeyframe` would grow a
  mirrored field — a doc change here first.
- **A2** — The keyframe feed is a lossy broadcast: when the scheduler lags,
  keyframes are dropped upstream ([stream/keyframes.md](../stream/keyframes.md));
  the pipeline is best-effort analysis, never a recording-path dependency.
- **A3** — Debounce and throttle state is process-local and resets on restart;
  a restart may re-emit an event inside a debounce window. Acceptable: events
  are notifications, not accounting.
- **A4** — A host with an NVDEC-capable GPU has a working CUDA driver stack
  visible to the server process (device nodes present, driver/runtime versions
  compatible). Falcon probes and falls back; it does not install, diagnose, or
  repair drivers ([operations/deployment.md](../operations/deployment.md)
  owns passing the device through to the container).
- **A5** — Backend selection is fixed for the process lifetime. A GPU that
  becomes available (or fails) while the server runs does not change the
  backend; the operator restarts. This keeps the hot path probe-free (D6).

## Current deviations

- **V4 — No NVDEC backend.** `NvdecDecoder` does not exist; the only
  production `KeyframeDecoder` impl is `OpenH264Decoder` (`decoder.rs`). All
  keyframe decode is CPU today.
- **V5 — No H.265 decode at all.** Neither backend decodes HEVC. An H.265
  keyframe fails with `CvError::NalDecode` and, after
  `detection.decode_failure_threshold` failures, degrades `cv:camera:{id}` —
  which is at least loud, but the camera gets no CV analysis. Blocked on D7
  for the CPU path; the GPU path is V4. Ingest must also carry H.265 access
  units and IRAP keyframe detection before this path can be exercised
  ([stream/ingest.md](../stream/ingest.md) D3, architecture A2).
- **V6 — No backend selection, probe, or fallback WARN.** There is no
  `decode.backend` config key, no startup NVDEC probe, no `auto`/`nvdec`/`cpu`
  selection in the composition root, and no fallback warning.
- **V7 — No decode-backend observability.** `falcon_cv_decode_backend_active`
  and `falcon_cv_decode_seconds` are not emitted, and the `cv:decode` health
  component does not exist.
