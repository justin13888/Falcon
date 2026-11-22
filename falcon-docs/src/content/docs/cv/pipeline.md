---
title: "CV pipeline (detection scheduler)"
status: draft
---

**Owns:** `falcon-cv/src/scheduler.rs`, `falcon-cv/src/decoder.rs` + `falcon-cv/src/decoder/`, `falcon-cv/src/deferred.rs`, `falcon-cv/src/error.rs`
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
(`scheduler.rs`). `SchedulerKeyframe` carries
`camera_id: CameraId`, `codec: KeyframeCodec` (the access unit's video
codec, consulted by the codec gate — step 0 below), `payload: bytes::Bytes`
(an Annex-B framed access unit), and `pts: Duration` (the keyframe's media
timestamp, forwarded to the motion-gate sink). It deliberately **mirrors**
the essential fields of `falcon_stream::KeyframeNotice` rather than
importing it (see D1) — `KeyframeCodec` likewise mirrors `VideoCodec`, and
the mapping is an exhaustive match so a new stream-side codec is a compile
error, not a misrouted keyframe; the composition root maps one to the other
(`falcon-server/src/camera_registry.rs`, the CV keyframe forwarder).

### Per-keyframe flow

```
SchedulerKeyframe
   ▼
0. codec gate: KeyframeDecoder::supports(codec)          ── unsupported ⇒ camera excluded loudly, ONCE (D7)
   ▼
1. KeyframeDecoder::decode  ──▶ DynamicImage (RGB)      ── EVERY keyframe, never throttled
   │ 2. DecodedKeyframeSink::keyframe_decoded            ── motion-gate feed, unconditional
   │ 3. sampling throttle: per-camera min interval (detection.interval) ── skips INFERENCE if too soon
   ▼
4. ObjectDetector::detect                                ── falcon_cv_detect_seconds
   ▼
detections
   │ 5. drop confidence < min_confidence
   │ 6. per-(camera, label) debounce (monotonic Instant) ── skip if within event_debounce
   ▼
   7. DetectionRepo::insert(DetectionEventRow)   THEN
   8. EventBus::publish(DetectionEvent)                  ── falcon_cv_detection_events_total
   │
   ▼ (if face_enabled)
   9. FaceDetector::detect_faces → take(max_faces_per_frame)
      → crop (clamped to image bounds) → FaceEmbedder::embed
      → FaceMatcher::match_face
      → FaceRepo::record_match THEN publish FaceMatchEvent ── falcon_cv_face_matches_total
```

**Decode-then-throttle is pinned ordering, not an accident**
([../stream/keyframes.md](../stream/keyframes.md) "Two consumers"): every
keyframe is decoded exactly once and handed to the motion-gate sink before
the sampling throttle runs, so `detection.interval` gates *inference
only*. The gate must see every keyframe or it silently misses motion on
short-GOP cameras; inference need not. All steps below are implemented.
Details:

- **Codec gate (step 0).** `KeyframeDecoder::supports(kf.codec)` — a codec
  the active backend cannot decode *at all* (H.265 on the CPU backend, D7)
  is a deployment property, not a per-keyframe failure. The first such
  keyframe excludes the camera loudly, exactly once; every later one is
  skipped silently and only counted. Nothing on this path touches the
  decode-failure accounting below. See "Codec capability" under Decoders.
- **Decode (step 1).** `KeyframeDecoder::decode(&[u8]) -> DynamicImage`
  (`decoder.rs`). See "Decoders" below. Runs for **every** keyframe the
  stream delivers; a decode failure counts toward the per-camera
  degradation below and skips the remaining steps (the sink never sees a
  failed decode).
- **Motion-gate feed (step 2).** The decoded image goes to the installed
  `DecodedKeyframeSink` (`scheduler.rs`, `with_motion_sink`) — in
  production the `MotionGateDirectory` bridging to each camera's
  `LumaDeltaGate` ([../server/wiring.md](../server/wiring.md),
  [../stream/recording.md](../stream/recording.md) D8). The trait lives in
  `falcon-cv` and is mirrored rather than importing stream types, exactly
  like `SchedulerKeyframe` (D1); `SchedulerKeyframe` carries the
  keyframe's `pts` for the gate's media-time state machine.
- **Sampling throttle (step 3).** `SchedulerConfig::sample_interval: Duration`
  is populated from the `detection.interval` config key (default 500 ms,
  `falcon-core/src/config.rs`). The scheduler keeps a per-camera
  `HashMap<CameraId, DateTime<Utc>>` of the last *inferred* keyframe's time —
  taken from the injected `Clock` — and drops from inference any keyframe
  arriving within `sample_interval` of it
  (`DetectionScheduler::should_process`). A skipped
  keyframe never advances the window, so a steady feed is sampled at roughly
  one keyframe per `sample_interval` per camera; `sample_interval = 0` disables
  the throttle. The throttle bounds inference cost per camera; the debounce
  (step 6) separately bounds event *emission* after inference. The two are
  independent controls. The throttle reads the injected `Clock` rather than a
  raw `Instant` so it is deterministically testable (see D3).
- **Confidence filter (step 5).** Detections below
  `SchedulerConfig::min_confidence` are dropped (`scheduler.rs`).
- **Debounce (step 6).** A `parking_lot::Mutex<HashMap<(CameraId, String),
  Instant>>` (`scheduler.rs:100`) records the last emission per (camera, label).
  A detection within `event_debounce` of the previous emission for the same
  key is dropped (`scheduler.rs:334-347`); otherwise the event proceeds and
  the entry is updated once the row is persisted or deferred-enqueued —
  the entry records the last *emission*, so a failed, unqueued insert never
  arms it (`scheduler.rs:357-373`). Monotonic `Instant`, not wall clock.
- **Persist-then-publish (steps 7–8).** The `DetectionEventRow` is inserted
  *before* the `DetectionEvent` is published on the bus — see D2.
  `occurred_at` comes from the injected `Clock`;
  `recording_id`/`segment_id` are `None` (keyframes are
  not currently correlated to segments).
- **Face pipeline (step 9).** Runs only when `face_enabled` and all three of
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
depth rides the `falcon_cv_deferred_depth` gauge. The CV queue and the
audio analyzer's queue ([../cv/audio.md](../cv/audio.md)) share **one**
`cv:persistence` `HealthSignal` instance, each under its own cause
(`detection-writes` / `audio-writes`,
[../core/event-bus.md](../core/event-bus.md) sharing rule): a healthy
queue's routine drain never masks the other's open drop episode, and `Up`
publishes once the last queue drains.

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

The scheduler holds **one** `cv:camera:{id}` signal per camera — obtained
from the wiring's shared `HealthRegistry` and also written by the audio
analyzer — and this decode path degrades it under the `video-decode`
cause while the codec gate below uses `codec`
([../core/event-bus.md](../core/event-bus.md) sharing rule). The
aggregation is load-bearing: with the two paths on separate instances, a
codec exclusion's later recovery published a premature `Up` while decode
kept failing, and the still-degraded decode instance then swallowed every
subsequent degradation — a permanently masked broken camera.

**Camera removal.** The server's camera registry calls
`DetectionScheduler::forget_camera(camera_id)` and
`AudioAnalyzer::forget_camera(camera_id)` on every chain stop/rebuild
(`falcon-server/src/camera_registry.rs`): the per-camera
sampling-throttle, debounce, decode-failure, and codec-exclusion entries
(and the analyzer's PCM slot) are dropped, any standing `cv:camera:{id}`
degradation the caller holds is recovered, and the shared registry entry
is forgotten — a long-lived process never accumulates state for removed
cameras, and a re-added camera starts from a fresh, healthy signal.

### Decoders

`KeyframeDecoder` (`decoder.rs`): `async fn decode(&self, keyframe: &[u8])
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

Concretely (`decoder/nvdec.rs`, mechanism pinned in D8) the probe is
**staged**, so the fallback reason always names the *first* missing
prerequisite: (1) NVDEC compiled in (the `nvdec` cargo feature, carried by
the CUDA image build — a CPU-only binary reports exactly that); (2) NVIDIA
kernel driver loaded (`/proc/driver/nvidia/version`); (3) `libcuda`
discoverable (`LD_LIBRARY_PATH` + the standard driver directories — a guard
required because the dlopen layer treats a missing library as fatal);
(4) CUDA driver init and a device-0 context created and torn down;
(5) an NVDEC decode session opened. The pure host checks are unit-tested
with injected paths; stages 4–5 need real hardware.

#### `NvdecDecoder` (production, GPU)

Decodes Annex-B keyframe access units on the GPU and copies the surface back
to host memory as RGB. `name()` = `"nvdec"`. Failures surface as
`CvError::NalDecode`, identically to the CPU backend, so the decode-failure
degradation path below is backend-agnostic.

`NvdecDecoder` is constructible **only** from the `NvdecEngine` a successful
probe returned (`decoder/nvdec.rs`) — the type system guarantees a process
can never run an NVDEC decoder whose device was not verified at startup. The
engine seam is also where the nvcuvid session binding plugs in; its current
status is V4.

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
consumer cards cap decode sessions. Since S64 the sampling throttle no
longer shields decode (every delivered keyframe is decoded, only inference
is sampled — the motion gate requires it), so decode demand scales with
the aggregate keyframe rate: at realistic 0.5–1 Hz GOPs
([../stream/keyframes.md](../stream/keyframes.md) A2) the ~50-camera
target stays within session limits, and the safety valve under overload is
the keyframe rings dropping oldest — loud, per camera — never a stalled
recorder.

#### `OpenH264Decoder` (production, CPU)

Decodes H.264 Annex-B keyframe access units to RGB in-process via the
`openh264` crate, reporting failures as `CvError::NalDecode`. `name()` =
`"openh264"`. A fresh `openh264` decoder is created per `decode` call so
decoding is stateless and safe to share across interleaved cameras (no decoder
state leaks between cameras); the CPU-bound decode runs on `spawn_blocking`.
See D4 for the build/licensing trade-off.

**`openh264` is H.264-only — and that is now by design, not a gap.** D7
resolved against any CPU H.265 decode path: `supports(H265)` is `false`,
and the scheduler's codec gate excludes an H.265 camera from analysis on
this backend loudly, once (see "Codec capability" below). An HEVC access
unit never reaches this decoder.

#### Codec capability

`KeyframeDecoder::supports(codec: KeyframeCodec) -> bool` declares which
codecs a backend decodes; the scheduler consults it **before** every decode
(step 0). The pinned matrix (D7):

| Backend | H.264 | H.265 (HEVC) |
|---|---|---|
| `openh264` (CPU) | yes | **no — by design (D7)** |
| `nvdec` (GPU) | yes | yes — declared on the engine seam; live when the V4 session engine lands |

An unsupported-codec keyframe is **not** a decode failure. The first one
**excludes the camera**: one `WARN` naming the camera, the codec, the
active backend, and the remedy (an NVDEC-capable GPU via `decode.backend`
and the CUDA image), plus a single `cv:camera:{id}` degradation carrying
the same detail — on the camera's one shared signal, under the `codec`
cause ([../core/event-bus.md](../core/event-bus.md)). Subsequent
keyframes are skipped silently and counted
(`falcon_cv_unsupported_codec_keyframes_total{camera, codec}`) so the
ongoing exclusion is visible from metrics alone; nothing counts toward
`detection.decode_failure_threshold` and no per-keyframe error is logged —
a 1 Hz HEVC keyframe feed must not be a log-and-health storm. If the camera
later delivers a supported codec (reconfigured to H.264), the component
recovers and analysis resumes; the backend itself never changes in-process
(A5), so a GPU fix requires a restart.

The consequence of an exclusion is precise: the camera still **records and
streams normally** (both paths are codec-agnostic passthrough), but it
produces no detections and no face matches. A `motion_gating = true`
camera's `LumaDeltaGate` is starved of decoded keyframes — and **recording
is protected**: the gate fails open rather than holding Idle forever. The
composition root hands every gate the selected backend's codec capability,
so the first frame of an un-analyzable codec latches the gate open
immediately; any other starvation latches it after the pinned threshold of
verdict-less keyframe waits. Either way the camera records continuously,
with one WARN and `falcon_motion_gate_fail_open_total`
([../stream/recording.md](../stream/recording.md) D11, "Fail-open
starvation latch"). The exclusion WARN states this outright.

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
| `falcon_cv_unsupported_codec_keyframes_total` | counter | `camera`, `codec` | keyframe skipped by the codec gate (`note_unsupported_codec` — backend cannot decode the codec at all, D7; not a decode failure) |
| `falcon_cv_deferred_dropped_total` | counter | `kind` ∈ {`detection`, `face_match`}, `reason` ∈ {`overflow`, `expired`} | deferred row dropped — data lost (`deferred.rs`) |
| `falcon_cv_deferred_depth` | gauge | — | current deferred-write queue depth (`deferred.rs`) |
| `falcon_cv_decode_backend_active` | gauge | `backend` ∈ {`nvdec`, `openh264`} | set once at startup: `1` for the selected backend, `0` for the others (`decoder/backend.rs`) |
| `falcon_cv_decode_seconds` | histogram | `backend` | per-keyframe decode wall time (`decoder.rs` `TimedDecoder`) |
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

### Event linkage

Every row and envelope this pipeline writes — detection events, face
matches, and the audio analyzer's sound events — carries the
`recording_id`/`segment_id` of the footage being recorded at the time, read
from the shared [core/recording-cursor](../core/recording-cursor.md) map
installed by `with_recording_cursors`.

The read happens **once per emitted event**, after debounce, and the same
pair is used for both the persisted row and the published envelope. That is
deliberate: the two share an event id, so a segment cut landing between them
would let a subscriber and a later query resolve the same event to different
video.

Without cursors installed, or for a camera that is not recording, both are
`None` and the event is written unlinked — the behaviour before the seam
existed, and still correct.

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
  (`detection.interval`, post-decode / pre-inference — decode itself is
  never throttled, [../stream/keyframes.md](../stream/keyframes.md))
  bounds *inference* compute; the per-(camera, label)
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
- **D7 — RESOLVED (S63): HEVC analysis is NVDEC-only; there is no CPU
  H.265 decode path, by design.** `openh264` is H.264-only and there is no
  mature pure-Rust HEVC decoder, so a CPU fallback required FFI to a C
  library; the resolution takes **zero new dependencies** instead. On a
  CPU-only deployment an H.265 camera records, streams, and is retained
  normally — recording and HLS are codec-agnostic passthrough and never
  decode — but produces **no CV analysis**, and that gap is loud and
  bounded: the codec gate (step 0, "Codec capability") excludes the camera
  exactly once, with one WARN and one `cv:camera:{id}` degradation naming
  the camera, the codec, and the remedy, never a per-keyframe failure
  storm. The deployment reality that decides it: only analysis needs
  pixels, and the deployments that want multi-camera HEVC analysis are the
  ones the GPU backend already targets (D6). What the no-CPU-path choice
  costs (no detections/faces on CPU-only H.265 cameras, and their motion
  gates failing open to continuous recording,
  [../stream/recording.md](../stream/recording.md) D11) is visible and
  reversible per camera; what either FFI alternative costs is permanent
  and process-wide.

  The standing subprocess rejections
  ([stream/ingest.md](../stream/ingest.md) D2,
  [stream/recording.md](../stream/recording.md) D3, D4 above) rejected an
  **ffmpeg subprocess** — process supervision, pipe plumbing, opaque
  failure modes — none of which applies to in-process FFI. Both FFI
  candidates are therefore rejected **on their own terms**, separately:
  1. **ffmpeg FFI (`ffmpeg-next` or similar) — rejected.** In-process it
     is the largest practical C surface a Rust process can link — demuxers,
     protocols, filters, dozens of codecs beyond the one HEVC decoder
     needed — parsing hostile camera-controlled bitstreams inside the
     process that holds camera credentials and storage keys. The binding
     layer is `unsafe` glue against the workspace
     `unsafe_code = "forbid"`; the build drags pkg-config/system-ffmpeg or
     a vendored C toolchain into every CI platform; and ffmpeg's LGPL/GPL
     configuration surface must be re-audited against AGPL-3.0
     redistribution per enabled feature. Buying that whole toolbox to turn
     one screwdriver is the exact dependency shape T2 exists to refuse.
  2. **`libde265` FFI — rejected.** Scoped to HEVC and far smaller, so it
     fails more narrowly but on the same axes: a C decoder eating
     untrusted bitstreams in-process (bitstream-decoder CVEs are a
     recurring class), `unsafe` binding glue under our crates, a second
     build system in the image — and it buys *only* HEVC, so every future
     codec (AV1 is already appearing on cameras) repeats the whole
     exercise with another C library, while its maintenance cadence is
     thin for code on a hostile-input path.

  **T2 stands unamended** ([philosophy.md](../philosophy.md)): no FFI
  lands, no C is compiled, `unsafe_code = "forbid"` holds workspace-wide.
  Per the rule T2 itself pinned for this decision, the no-FFI resolution
  documents the capability gap
  ([../feature-inventory.md](../feature-inventory.md)) instead of amending
  the tenet; T2's pressure note now records this outcome as case law.

  Mechanically the resolution is the codec-capability seam:
  `KeyframeDecoder::supports`, `openh264` declaring H.264-only, and
  `NvdecDecoder` declaring HEVC on the engine seam so GPU HEVC analysis
  lights up the moment the V4 session engine lands, with no scheduler
  change. Revisit trigger: reopen (as a new D-number) only if a mature
  **safe-Rust** HEVC decoder emerges, or field evidence shows CPU-only
  H.265 deployments that cannot add a GPU — and a revisit re-argues FFI
  from these rejections, not from zero.
- **D8 — NVDEC integration is runtime dynamic loading via `cudarc`, behind
  the `nvdec` cargo feature; the nvcuvid session sits behind an internal
  engine seam.** The probe and any future GPU work reach CUDA through
  `cudarc` (`driver` + `dynamic-loading`, pinned `cuda-12060` bindings): a
  safe wrapper that dlopens `libcuda` at **runtime**, so enabling the
  feature adds no link-time CUDA dependency — the workspace, CI, and
  `cargo check --workspace --all-features` build identically on CUDA-less
  machines, and one binary difference (the `cuda` feature) separates the
  CPU and CUDA images. T2 stands unamended: no C is compiled in, no
  `unsafe` appears in Falcon's crates, and the dependency is optional
  behind a default-off feature. The decode-session half is
  unbuilt, and the reason is **not** that no binding exists. The S62-era
  claim recorded here — "no safe-Rust nvcuvid binding exists today" — was
  an over-generalization from a two-crate survey and is **withdrawn**. What
  that survey established remains true and is narrowed to it: `cudarc`
  stops at the driver API (0.19.9 ships no nvcuvid or video module), and
  `nvidia-video-codec-sdk` wraps NVENC safely but states plainly that
  decode "has no safe wrapper yet", leaving only raw `sys` call sites that
  would violate the workspace `unsafe_code = "forbid"`. Neither fact
  generalizes: other crates do wrap NVCUVID decode behind a safe API, at
  least one of them dlopening the CUDA driver at runtime exactly as this
  decision requires. **The real blockers are three, and none of them is
  the absence of a binding:** (1) every candidate surveyed needs Video
  Codec SDK or nvcodec-headers **at build time**, which breaks the
  `cargo check --workspace --all-features`-on-a-CUDA-less-runner invariant
  this very decision pins; (2) supply-chain confidence — the closest fit is
  a pre-release with a closed support channel; (3) no NVDEC hardware has
  ever been available to verify against, so any engine would ship
  unexercised. The design therefore still pins `NvdecEngine` as the seam:
  selection, probe, fallback, health, and metrics are all live and tested
  against it, and the probe's session stage reports the gap verbatim, so
  NVDEC is never selected while it could not actually decode. Choosing a
  binding is deliberately **not** made here: the comparison — libavcodec
  via `hwaccel`/`*_cuvid` (which would also reopen D7's CPU-HEVC half,
  and whose prior rejection was argued against *subprocess* ffmpeg and
  libde265, not against libavcodec-as-library), direct SDK FFI under a
  scoped `unsafe_code` exception, and the third-party safe wrappers — is
  tracked as an open survey for a maintainer decision, and lands through
  the T2-amendment ceremony philosophy.md pins for any FFI. Rejected:
  link-time SDK bindings (`cargo:rustc-link-lib=nvcuvid` breaks every
  CUDA-less build of the feature, including CI); raw `sys` bindings called
  from `falcon-cv` (forbidden `unsafe`, and untestable on the machines that
  build this workspace); shipping an `NvdecDecoder` that gets selected but
  fails per frame (worse than a loud fallback — exactly the T4 failure D6
  exists to prevent); and adopting any decode binding without the survey
  above being decided.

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

- **V4 (narrowed by S62; HEVC residual folded in by S63; blocker restated
  after the S62 survey was found over-general) — The NVDEC decode *session*
  has no engine.** Everything around it shipped: `NvdecDecoder`, the
  `decode.backend` selection, the staged startup probe, the loud fallback,
  `cv:decode`, and both decode metrics. What remains is the nvcuvid session
  half of the probe's stage 5 and `NvdecEngine`'s production
  implementation. **This is no longer blocked on a binding not existing** —
  D8 records the withdrawal of that claim. It is blocked on three things
  D8 now states: build-time SDK headers versus the CUDA-less
  `--all-features` invariant, supply-chain confidence in the candidates,
  and the absence of NVDEC hardware to verify against. The binding choice
  is an open survey for a maintainer decision, and lands through the
  T2-amendment ceremony philosophy.md pins. This deviation now also carries the whole of HEVC
  analysis (folded here from V5): D7 closed the CPU path *by design*, and
  `NvdecDecoder` already declares HEVC capability, so H.265 keyframes
  decode nowhere until this engine lands — on every deployment today the
  codec gate excludes H.265 cameras from analysis, loudly, once per camera.
  The pinned per-camera codec handling on GPU (the H.264-High10 row's
  "falls to the CPU backend") is likewise engine-pending behaviour, not
  shipped code. Until the engine lands, the probe's session stage fails
  naming this exact gap, `auto` falls back loudly, and every deployment
  decodes on CPU. GPU-hardware behaviour (probe stages 4–5, decode
  correctness — including HEVC pixel correctness — and session limits) is
  unverified on real devices for the same reason
  ([operations/host-setup.md](../operations/host-setup.md) V1, V3).
- *(V5 was resolved by S63 **by design**, not by code: D7 closed against
  any CPU HEVC decode path, so "the CPU backend does not decode H.265" is
  the design, no longer a deviation. What replaced the old failure mode —
  an H.265 keyframe storming `CvError::NalDecode` into the
  decode-failure threshold — is the codec gate: exclusion once, loudly,
  with `cv:camera:{id}` degraded and skips counted. The residual gap,
  NVDEC not decoding HEVC *yet*, is exactly V4's pending session engine
  and is folded there. Number retired, never reused.)*
- *(V6 and V7 were discharged by S62: `decode.backend` selection with the
  staged probe and fallback WARN lives in `decoder/backend.rs` +
  `falcon-server/src/wiring.rs` step 7a, and the backend gauge, decode
  histogram, and `cv:decode` component are all emitted. Numbers retired,
  never reused.)*
