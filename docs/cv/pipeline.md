# CV pipeline (detection scheduler)

**Owns:** `falcon-cv/src/scheduler.rs`, `falcon-cv/src/decoder.rs`, `falcon-cv/src/deferred.rs`, `falcon-cv/src/error.rs`
**Related:** [detection.md](detection.md), [face.md](face.md), [models.md](models.md), [../stream/keyframes.md](../stream/keyframes.md), [../core/event-bus.md](../core/event-bus.md), [../server/wiring.md](../server/wiring.md), [../configuration.md](../configuration.md), [../db/repositories.md](../db/repositories.md)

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
(`scheduler.rs:123`). `SchedulerKeyframe` (`scheduler.rs:62`) carries
`camera_id: CameraId` and `payload: bytes::Bytes` (an Annex-B framed access
unit). It deliberately **mirrors** the essential fields of
`falcon_stream::KeyframeNotice` rather than importing it (see D1); the
composition root maps one to the other
(`falcon-server/src/wiring.rs:211`).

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
  `falcon-core/src/config.rs:314`). The scheduler keeps a per-camera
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
  (`decoder.rs:15`). See "Decoders" below.
- **Confidence filter (step 3).** Detections below
  `SchedulerConfig::min_confidence` are dropped (`scheduler.rs:179`).
- **Debounce (step 4).** A `parking_lot::Mutex<HashMap<(CameraId, String),
  Instant>>` (`scheduler.rs:79`) records the last emission per (camera, label).
  A detection within `event_debounce` of the previous emission for the same
  key is dropped; otherwise the entry is updated and the event proceeds
  (`scheduler.rs:184`). Monotonic `Instant`, not wall clock.
- **Persist-then-publish (steps 5–6).** The `DetectionEventRow` is inserted
  (`scheduler.rs:208`) *before* the `DetectionEvent` is published on the bus
  (`scheduler.rs:209`) — see D2. `occurred_at` comes from the injected `Clock`
  (`scheduler.rs:202`); `recording_id`/`segment_id` are `None` (keyframes are
  not currently correlated to segments).
- **Face pipeline (step 7).** Runs only when `face_enabled` and all three of
  detector/embedder/matcher were supplied (`scheduler.rs:230`). At most
  `max_faces_per_frame` faces are processed (`scheduler.rs:237`). The face
  crop clamps the bbox to image bounds and falls back to the whole image if
  the clamped box is empty (`scheduler.rs:277`). Each successful match is
  written via `FaceRepo::record_match` (`scheduler.rs:258`) and then published
  as `FaceMatchEvent` (`scheduler.rs:259`) with the identity name resolved
  from the DB (`"unknown"` if the identity row is missing, `scheduler.rs:244`).
  A face-pipeline error is logged and does **not** fail the keyframe
  (`scheduler.rs:164`).

### `SchedulerConfig`

| Field | Default | Config source | Pinned at |
|---|---|---|---|
| `event_debounce` | 10 s | `detection.event_debounce` | `scheduler.rs:52`, `config.rs:318` |
| `min_confidence` | 0.45 | `detection.confidence_threshold` | `scheduler.rs:53`, `config.rs:317` |
| `face_enabled` | `true` | `face.enabled` | `scheduler.rs:54`, `config.rs:344` |
| `max_faces_per_frame` | 8 | — (no config key) | `scheduler.rs:55`, `wiring.rs:194` |
| `sample_interval` | 500 ms | `detection.interval` | `scheduler.rs`, `config.rs:314` |
| `decode_failure_threshold` | 10 | `detection.decode_failure_threshold` | `scheduler.rs` |

### Run loop and cancellation

`DetectionScheduler::run(stream, cancel)` (`scheduler.rs:123`) is a `biased`
`tokio::select!` loop: cancellation wins over the next keyframe; stream end
returns `Ok(())`. A failed keyframe is logged, counted
(`falcon_cv_keyframe_errors_total`, `scheduler.rs:146`), and the loop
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

- **`OpenH264Decoder` (production).** Decodes H.264 Annex-B keyframe access
  units to RGB in-process via the `openh264` crate, reporting failures as
  `CvError::NalDecode`. `name()` = `"openh264"`. A fresh `openh264` decoder is
  created per `decode` call so decoding is stateless and safe to share across
  interleaved cameras (no decoder state leaks between cameras); the CPU-bound
  decode runs on `spawn_blocking`. See D4 for the build/licensing trade-off.
  H.265 remains out of scope until ingest carries it (architecture A2).
- **`ConstantDecoder` (tests only).** Returns a fixed blank RGB image, default
  640×480, `name()` = `"constant"`. Gated behind the `test`/`mocks` cfg so it
  is compiled only for unit tests and never wired in production.

### Metrics

| Metric | Type | Labels | Recorded at |
|---|---|---|---|
| `falcon_cv_keyframes_processed_total` | counter | — | keyframe fully handled (`scheduler.rs:169`) |
| `falcon_cv_keyframe_errors_total` | counter | — | keyframe handling failed (`scheduler.rs:146`) |
| `falcon_cv_decode_failures_total` | counter | `camera` | every keyframe-decode failure (`note_decode_failure`; drives `cv:camera:{id}` degradation) |
| `falcon_cv_deferred_dropped_total` | counter | `kind` ∈ {`detection`, `face_match`}, `reason` ∈ {`overflow`, `expired`} | deferred row dropped — data lost (`deferred.rs`) |
| `falcon_cv_deferred_depth` | gauge | — | current deferred-write queue depth (`deferred.rs`) |
| `falcon_cv_keyframe_total_seconds` | histogram | — | decode + detect + faces wall time (`scheduler.rs:168`) |
| `falcon_cv_detect_seconds` | histogram | `detector` | object-detect inference only (`scheduler.rs:160`) |
| `falcon_cv_detection_events_total` | counter | `label` | per emitted (post-debounce) event (`scheduler.rs:218`) |
| `falcon_cv_face_matches_total` | counter | — | face matches emitted, incremented by count per frame (`scheduler.rs:271`) |

Catalogued in [core/observability.md](../core/observability.md).

### Error taxonomy (`CvError`, `error.rs:8`)

| Variant | Raised by |
|---|---|
| `ModelNotFound { path }` | `ModelStore::ensure` ([models.md](models.md)) |
| `IntegrityFailed { path, expected, actual }` | `ModelStore::ensure` on SHA-256 mismatch |
| `Ort(ort::Error)` | ORT session build/run ([detection.md](detection.md), [face.md](face.md)) |
| `Image(image::ImageError)` | reserved for image codec failures; currently unraised |
| `InvalidDimensions { width, height }` | reserved; currently unraised |
| `NalDecode(&'static str)` | keyframe decoding (`OpenH264Decoder`) |
| `Scheduler(String)` | catch-all: blocking-task panics, unexpected model output shapes |
| `Database(DbError)` | repo calls from the scheduler |
| `Io(std::io::Error)` | model file reads |

## Decisions

- **D1 — Mirror `KeyframeNotice`, don't depend on `falcon-stream`.**
  `SchedulerKeyframe` duplicates the fields the scheduler needs
  (`scheduler.rs:60`) so `falcon-cv` depends only on core + db
  ([architecture](../architecture.md) layering table); the mapping lives in
  the composition root (`wiring.rs:211`). Rejected: depending on
  `falcon-stream` (couples the CV crate to the whole streaming stack and
  invites a dependency cycle once stream wants CV types); moving the notice
  type into `falcon-core` (would drag codec/stream vocabulary into the
  vocabulary crate, against architecture D6).
- **D2 — Insert the row, then publish the event.** The DB row is the durable
  record; the bus is lossy fan-out. Publishing only after a successful insert
  means a subscriber can always re-read what it saw on the bus
  (`scheduler.rs:208-217`; instance of architecture D4).
- **D3 — Two independent rate controls.** The sampling throttle
  (`detection.interval`, pre-decode) bounds *compute*; the per-(camera, label)
  debounce (`detection.event_debounce`, post-inference) bounds *event noise*.
  Debounce alone cannot save CPU because it runs after inference
  (`scheduler.rs:37-39`); throttle alone cannot deduplicate a person standing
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
  moves on (`scheduler.rs:164`). Rejected: failing the keyframe (would count
  successful detections as errors).

## Assumptions

- **A1** — Keyframe payloads are complete Annex-B access units with in-band
  parameter sets (SPS/PPS) sufficient for stateless decode (architecture A2).
  If a camera emits parameter sets out-of-band only,
  `KeyframeNotice.params` exists on the stream side
  (`falcon-stream/src/keyframe.rs:32`) and `SchedulerKeyframe` would grow a
  mirrored field — a doc change here first.
- **A2** — The keyframe feed is a lossy broadcast: when the scheduler lags,
  keyframes are dropped upstream ([stream/keyframes.md](../stream/keyframes.md));
  the pipeline is best-effort analysis, never a recording-path dependency.
- **A3** — Debounce and throttle state is process-local and resets on restart;
  a restart may re-emit an event inside a debounce window. Acceptable: events
  are notifications, not accounting.

## Current deviations

None.
