---
title: "CV pipeline (detection scheduler)"
status: draft
---

**Owns:** `falcon-cv/src/scheduler.rs`, `falcon-cv/src/decoder.rs` + `falcon-cv/src/decoder/`, `falcon-cv/src/deferred.rs`, `falcon-cv/src/error.rs`
**Related:** [detection.md](detection.md), [face.md](face.md), [models.md](models.md), [audio.md](audio.md), [../stream/keyframes.md](../stream/keyframes.md), [../core/event-bus.md](../core/event-bus.md), [../server/wiring.md](../server/wiring.md), [../configuration.md](../configuration.md), [../db/repositories.md](../db/repositories.md)

## Purpose

> **Scope since [ADR 0011](/developer/decisions/0011-cpu-only-analysis/).**
> Object detection and faces run in the CPU-first analysis pipeline
> (`falcon-vision/src/analysis`): per camera, a persistent decoder on the
> substream (or the main stream's keyframes without one), Y-plane motion
> regions, the shared batched `InferenceScheduler`, a tracker, and faces
> on tracked people only; its deferred rows are retried by the
> `analysis-deferred-writes` task. The `DetectionScheduler` below survives
> only as the **motion gates' decode pump**: the composition root runs it
> when some camera has a `motion` recording mode, with an inert detector and
> no face stack, so steps 3–9 produce nothing in production. Its
> `sample_interval` is `1 / detection.analysis_fps`; there is no
> `detection.interval` key.

The `DetectionScheduler` was the driver of the analysis dataflow
([architecture](../architecture.md), Dataflow 2): it consumes keyframes from
the stream side, turns them into pixels, runs object detection and (optionally)
face recognition, and emits the results as database rows plus event-bus events.
This document also owns the keyframe decoder abstraction and the `CvError`
taxonomy shared by all of `falcon-cv`.

## Motion regions

Inference runs only on regions around tracked objects
([ADR 0059](/developer/decisions/0059-detector-regions-from-tracks-and-motion-gated-on/))
and where the analysis stream moved
(`falcon-vision/src/analysis/regions.rs`,
[ADR 0058](/developer/decisions/0058-motion-regions-ignore-lighting-noise-and-static/)).
For each sampled frame:

1. The Y plane is box-averaged to about `motion_frame_height` rows and
   compared with a background that follows the scene slowly.
2. A change over `motion_lightswitch_fraction` of the unmasked frame is
   lighting: nothing is reported, the background starts over, and
   `falcon_vision_motion_lightswitch_resets_total` counts it. When masks
   leave less than a fifth of the frame, one person can fill that much of
   it, so every change there is motion.
3. For `motion_calibration` after a start or a reset, the background only
   learns.
4. Change that stays put for `motion_static_time` becomes background.
5. After `motion_min_frames` frames in a row with motion, the changed areas
   that no tracked object's region covers get regions too, at most
   `max_regions_per_frame` in all.

The knobs are `[detection]` settings
([configuration](../configuration.md)); the per-pixel threshold is each
camera's `motion_luma_threshold`. The defaults are not tuned on real
footage. If a camera misses objects, lower its threshold or
turn off `motion_contrast_normalization`; if its reset counter climbs
steadily, raise `motion_lightswitch_fraction`.

## Rate shedding

When the CPU cannot keep up, a camera is analysed less often rather than
ever later
([ADR 0062](/developer/decisions/0062-shed-analysis-rate-while-results-stay-late/),
`falcon-vision/src/analysis/shedding.rs`). Recording is never slowed.

- While most of a camera's detections come later than
  `analysis_lag_threshold` after their frame arrived, its sampling rate is
  halved every 6 s, down to `analysis_fps_floor`.
- Once they come within half the threshold for 15 s, the rate doubles, step
  by step up to `analysis_fps`. If a raised rate has to be lowered again, the
  next try waits twice as long, up to 5 minutes.

| Signal | Reads |
|---|---|
| `falcon_vision_analysis_fps{camera}` | the rate the camera is sampled at now; 0 once its analysis stopped |
| `falcon_vision_analysis_shed_steps{camera}` | how many times it is halved; above 0 while shedding |
| `falcon_vision_analysis_lag_seconds` | the lag itself, over all cameras |
| `cv:camera:{id}`, cause `analysis-rate` | degraded while shedding |
| `analysis_rate` in `GET /api/system/camera-health` | the camera's rate and shed steps now; null while it is not analysed |

A camera that sheds for long is asking for more than the machine has: lower
`analysis_fps` or `max_regions_per_frame`, mask busy areas, or give inference
more cores.

## Still frames

Analysis also cuts JPEG stills from the frames it has already decoded and
masked
([ADR 0065](/developer/decisions/0065-still-frames-from-analysis/),
`falcon-vision/src/analysis/stills.rs`). None costs a decode.

| Kind | Shows | Stored |
|---|---|---|
| `snapshot` | the whole frame a review item opened on, at most 1280 px | when the item opens |
| `thumbnail` | the item's best object, cropped, at most 320 px | when the item closes |
| `preview` | a sheet of up to 30 tiles, 160 px wide, about 10 s apart, 6 across | when full, or 5 minutes after its first tile |

A preview's tiles may be irregular: a camera gated on its own motion
detector decodes nothing in between. Place each by its `offsets_ms`, not by
its position.

A task per camera encodes and stores them behind a queue of 4, so a slow
disk drops stills (`falcon_vision_stills_dropped_total`) and never delays
analysis. They are sealed like footage and deleted by
[retention](../stream/retention.md#still-frames).

A camera without detection, or whose analysed stream is H.265, has none. Its
main stream can still be shown
[on demand](../api/http.md#still-frames-adr0065) if that is H.264.

## Motion activity

Every 10 s each camera's analyzer writes one row about that bucket of time,
from what it measures anyway
([ADR 0070](/developer/decisions/0070-motion-activity-series-kept-with-the-footage/),
`falcon-vision/src/analysis/activity.rs`), so a client can draw where the
activity is without opening footage.

- `motion_area` is the largest share of the unmasked frame that moved in any
  one frame, after the filters that keep noise and lighting out of
  inference. Motion only the camera's own detector reports counts as the
  whole frame.
- `labels` are the objects tracked in it, without those only re-checked while
  they stand still, so a parked car is no activity.

A quiet bucket is a row with area 0; a bucket nothing was analysed in has no
row. A failed write is retried every second; past 5 minutes the oldest
buckets are dropped (`falcon_vision_activity_dropped_total`).
[Served downsampled](../api/http.md#motion-activity-adr0070) over HTTP and
deleted [with the footage](../stream/retention.md#motion-activity).

## Event search

With `search.enabled`, off by default, the thumbnails of events are searched
in words: see [search.md](search.md).

## Event descriptions

With `descriptions.enabled`, off by default and experimental, a small model
writes a sentence about each event's thumbnail: see
[descriptions.md](descriptions.md).

## Licence plates

With `plates.enabled`, off by default, analysis reads the plates of tracked
cars, trucks and buses
([ADR 0080](/developer/decisions/0080-read-licence-plates-on-tracked-vehicles-stored/),
`falcon-vision/src/analysis/plates.rs`, `ort_plate.rs`).

- One vehicle's crop at a time goes through two small
  [models](models.md#pinned-models-and-falcon-models-fetch-adr0055): one
  finds the plate, the other reads it.
- A plate is reported once per vehicle, when `plates.match_frames` reads at
  `plates.min_confidence` agree: a detection labelled `license_plate` whose
  `plate` is the text, in `GET /api/detections`. The event stream says only
  that one was read.
- After eight times `plates.match_frames` counted reads without a majority,
  the vehicle is given up on: no plate is reported for the rest of its track.
- All cameras share one reader. It rests three times as long as each look
  takes, so it uses at most a quarter of one core.
- It is deleted [with the footage](../stream/retention.md#licence-plates).

The plate must be readable in the **analysed** stream; when none is reported,
try a larger substream or a closer view. One line of Latin letters and digits
is read. `O` and `0` are often confused.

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
   │ 3. sampling throttle: per-camera min interval (1 / detection.analysis_fps) ── skips INFERENCE if too soon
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
      → on the first face of a person: record a sighting, publish FaceSeenEvent
      → align_face (warp by the five landmarks) → FaceEmbedder::embed
      → FaceMatcher::match_face
      → once enough frames agree (face.md): settle the sighting
      → FaceRepo::record_match THEN publish FaceMatchEvent ── falcon_cv_face_matches_total
```

**Decode-then-throttle is pinned ordering, not an accident**
([../stream/keyframes.md](../stream/keyframes.md) "Two consumers"): every
keyframe is decoded exactly once and handed to the motion-gate sink before
the sampling throttle runs, so the sampling interval gates *inference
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
  is `1 / detection.analysis_fps` (default 200 ms at 5 fps,
  `falcon-core/src/config.rs`). The scheduler keeps a per-camera
  `HashMap<CameraId, Timestamp>` of the last *inferred* keyframe's time —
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
  `max_faces_per_frame` faces are processed (`scheduler.rs:411`). Each
  face is warped to the embedder's template by its landmarks
  ([face.md](face.md) D4); one that cannot be aligned is skipped. Each successful match is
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
| `sample_interval` | 200 ms | `1 / detection.analysis_fps` | `scheduler.rs:50`, `config.rs:502` |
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
per episode, admin-visible via `systemHealth`, with the config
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
stored bytes ([stream/hls.md](../stream/hls.md)).

There is **no hardware decode** and no backend to select (adr/0013): the
composition root builds one `OpenH264Decoder`, wrapped in `TimedDecoder`,
and shares it with every CV consumer. An H.265 camera records and streams
but is not analysed; analysis needs an H.264 stream.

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

An unsupported-codec keyframe is **not** a decode failure. The first one
**excludes the camera**: one `WARN` naming the camera, the codec, the
active backend, and the remedy (configure the camera's stream as H.264),
plus a single `cv:camera:{id}` degradation carrying
the same detail — on the camera's one shared signal, under the `codec`
cause ([../core/event-bus.md](../core/event-bus.md)). Subsequent
keyframes are skipped silently and counted
(`falcon_cv_unsupported_codec_keyframes_total{camera, codec}`) so the
ongoing exclusion is visible from metrics alone; nothing counts toward
`detection.decode_failure_threshold` and no per-keyframe error is logged —
a 1 Hz HEVC keyframe feed must not be a log-and-health storm. If the camera
later delivers a supported codec (reconfigured to H.264), the component
recovers and analysis resumes.

The consequence of an exclusion is precise: the camera still **records and
streams normally** (both paths are codec-agnostic passthrough), but it
produces no detections and no face matches. A motion-mode
camera's `LumaDeltaGate` is starved of decoded keyframes — and **recording
is protected**: the gate fails open rather than holding Idle forever. The
composition root hands every gate the decoder's codec capability,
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

#### Decode observability

`falcon_cv_decode_seconds{backend}` is the per-keyframe decode wall time,
labelled by `KeyframeDecoder::name()` (`openh264`). A camera whose keyframes
will not decode degrades `cv:camera:{id}` once
`detection.decode_failure_threshold` consecutive failures accrue.

### Metrics

| Metric | Type | Labels | Recorded at |
|---|---|---|---|
| `falcon_cv_keyframes_processed_total` | counter | — | keyframe fully handled (`scheduler.rs:321`) |
| `falcon_cv_keyframe_errors_total` | counter | — | keyframe handling failed (`scheduler.rs:243`) |
| `falcon_cv_decode_failures_total` | counter | `camera` | every keyframe-decode failure (`note_decode_failure`; drives `cv:camera:{id}` degradation) |
| `falcon_cv_unsupported_codec_keyframes_total` | counter | `camera`, `codec` | keyframe skipped by the codec gate (`note_unsupported_codec` — backend cannot decode the codec at all, D7; not a decode failure) |
| `falcon_cv_deferred_dropped_total` | counter | `kind` ∈ {`detection`, `face_match`, `face_sighting`}, `reason` ∈ {`overflow`, `expired`} | deferred row dropped — data lost (`deferred.rs`) |
| `falcon_cv_deferred_depth` | gauge | — | current deferred-write queue depth (`deferred.rs`) |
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
  (`1 / detection.analysis_fps`, post-decode / pre-inference — decode itself is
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
- **D6 — Hardware decode.** *(Withdrawn.)* NVDEC, its probe and backend
  selection are deleted (adr/0013); number retired, never reused.
- **D7 — RESOLVED (S63): there is no H.265 analysis decode path, by
  design.** `openh264` is H.264-only and there is no
  mature pure-Rust HEVC decoder, so a CPU fallback required FFI to a C
  library; the resolution takes **zero new dependencies** instead. On a
  CPU-only deployment an H.265 camera records, streams, and is retained
  normally — recording and HLS are codec-agnostic passthrough and never
  decode — but produces **no CV analysis**, and that gap is loud and
  bounded: the codec gate (step 0, "Codec capability") excludes the camera
  exactly once, with one WARN and one `cv:camera:{id}` degradation naming
  the camera, the codec, and the remedy, never a per-keyframe failure
  storm. The deployment reality that decides it: only analysis needs
  pixels, and cameras almost always offer an H.264 substream for it
  (adr/0013). What the no-CPU-path choice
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
  `KeyframeDecoder::supports`, with `openh264` declaring H.264-only, so a
  future decoder that handles HEVC needs no scheduler change. Revisit
  trigger: reopen (as a new D-number) only if a mature **safe-Rust** HEVC
  decoder emerges — and a revisit re-argues FFI from these rejections, not
  from zero.
- **D8 — Hardware decode integration.** *(Withdrawn.)* The `cudarc`
  dependency, the `nvdec` and `cuda` features and the CUDA image are deleted
  (adr/0013); number retired, never reused.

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
## Current deviations

- *(V4 was withdrawn with NVDEC itself (adr/0013). Number retired, never
  reused.)*
- *(V5 was resolved by S63 **by design**, not by code: D7 closed against
  any CPU HEVC decode path, so "the CPU backend does not decode H.265" is
  the design, no longer a deviation. What replaced the old failure mode —
  an H.265 keyframe storming `CvError::NalDecode` into the
  decode-failure threshold — is the codec gate: exclusion once, loudly,
  with `cv:camera:{id}` degraded and skips counted. Number retired, never
  reused.)*
- *(V6 and V7 were discharged by S62 and their backend selection was later
  withdrawn with NVDEC (adr/0013). Numbers retired, never reused.)*
