---
title: "Sound event classification"
status: draft
---

**Owns:** `falcon-cv/src/audio.rs`, `falcon-cv/src/ort_yamnet.rs`, `falcon-cv/src/pcm.rs`, `falcon-cv/tests/ort_yamnet_inference.rs`
**Related:** [pipeline.md](pipeline.md), [detection.md](detection.md), [models.md](models.md), [face.md](face.md), [../stream/ingest.md](../stream/ingest.md), [../stream/recording.md](../stream/recording.md), [../core/event-bus.md](../core/event-bus.md), [../db/schema.md](../db/schema.md), [../server/wiring.md](../server/wiring.md), [../configuration.md](../configuration.md)

## Purpose

Cameras that carry a microphone hear things the sensor cannot see: a window
breaking behind a wall, a smoke alarm, a siren, a raised voice in a room whose
pixels are not moving. This component classifies sound events from camera audio
into a small taxonomy, emits them as database rows plus event-bus events
alongside visual detections, and — critically — can force the recorder's motion
gate open so a sound that matters starts recording even when the frame is
visually static. It is optional, off by default, and structurally isolated from
the recording path.

## Design

### Class taxonomy

Falcon's own vocabulary is deliberately tiny — four classes, pinned, stable as
an API contract (they appear in event rows and GraphQL filters):

| Class | Meaning |
|---|---|
| `sharp_sound` | impulsive high-energy transient — bang, impact, gunshot-like |
| `alarm` | alarm, siren, smoke detector, car alarm |
| `glass_break` | breaking glass, shatter |
| `speech` | human speech present (presence only — no transcription, no speaker ID) |

`speech` is presence detection only. Falcon does not transcribe audio and does
not identify speakers; see D6.

### Types

- **`AudioClass`**: the four-variant enum above. `as_str()` yields the
  snake_case names, which are what persist and what publish. The enum is
  **canonical in `falcon-core`** (`event_bus.rs`, next to `CameraState` —
  the `audio_event` bus payload carries it, and `falcon-core` sits below
  every consumer); `audio.rs` re-exports it as part of this crate's audio
  surface, so classifier code says `falcon_cv::AudioClass` and nothing
  maintains a parallel enum.
- **`SoundEvent`** (`audio.rs`): `class: AudioClass`, `confidence: f32`,
  `offset: Duration` — the offset of the classified window's start within the
  analyzed buffer. Mirrors the shape of `Detection`
  ([detection.md](detection.md)).

### The `AudioClassifier` trait (`audio.rs`)

Mirrors `ObjectDetector` ([detection.md](detection.md)) and `FaceDetector`
([face.md](face.md)) exactly in shape, so the same mock/stub/ORT layering
applies:

| Method | Contract |
|---|---|
| `async classify(&self, camera_id: CameraId, pcm: &[f32]) -> Result<Vec<SoundEvent>, CvError>` | inference over one mono 16 kHz f32 PCM buffer from `camera_id` (the fairness key a batching impl shares runs across); results already filtered by the impl's own confidence threshold |
| `classes(&self) -> &[AudioClass]` | stable list of every class the impl can emit |
| `name(&self) -> &'static str` | stable metrics label (`falcon_cv_audio_classify_seconds{classifier=…}`) |

A `MockAudioClassifier` is generated under the `mocks` feature, matching the
other traits in this crate.

### Audio framing (pinned)

The classifier's input contract is fixed; every stage below exists to satisfy
it.

| Parameter | Value |
|---|---|
| Sample rate | **16 000 Hz** (YAMNet's required rate) |
| Channels | **1** (mono) |
| Sample format | `f32`, normalized to `[-1.0, 1.0]` |
| Window length | **0.96 s** = 15 360 samples |
| Hop | **0.48 s** = 7 680 samples (50 % overlap) |
| Analysis buffer | **4.8 s** = 76 800 samples, i.e. 9 windows per inference call |

Windows overlap by 50 % so a short transient straddling a window boundary is
fully contained in at least one window — a glass break is ~200 ms and would
otherwise be split. `classify` scores every window in the buffer and returns
one `SoundEvent` per (class, window) pair that clears the threshold; the
scheduler-side debounce below collapses the resulting bursts.

### PCM extraction (`pcm.rs`) — implemented (S67)

Ingest delivers **encoded** audio access units over RTSP alongside video —
AAC-LC in practice, G.711 on older cameras
([stream/ingest.md](../stream/ingest.md)). Getting to PCM is therefore a
**decode**, and it is the second decoder in the process after the keyframe
decoder ([pipeline.md](pipeline.md)).

Pipeline, in order (each stage is a `pcm.rs` type or function; the
`AudioAnalyzer` in `audio.rs` chains them per camera, building the chain
lazily from the first frame's codec parameters):

1. **Decode** to interleaved PCM: `AacPcmDecoder` (AAC-LC via `symphonia`,
   configured from the AudioSpecificConfig ingest captured) and
   `decode_g711` (µ-law/A-law companding expansion — a fixed formula,
   no dependency). Decode failures map to `CvError::NalDecode` (Errors,
   below).
2. **Downmix** to mono by unweighted channel average (`downmix_mono`,
   `sum / channels`). Camera audio is near-universally mono already;
   stereo cameras are typically a single capsule duplicated, so an average
   is correct and cheap.
3. **Resample** to 16 kHz (`MonoResampler`). Cameras commonly deliver
   8 kHz, 16 kHz, or 48 kHz; only 16 kHz passes through untouched.
   Resampling uses a windowed-sinc (`rubato`, pure Rust, default sinc
   parameters, fixed-input 1024-frame chunks) — nearest-sample decimation
   aliases badly and alarms are narrowband tones, exactly the signal
   aliasing destroys.
4. **Normalize** to `f32` in `[-1.0, 1.0]`. Fused into step 1: symphonia's
   `f32` output and the G.711 expansion are already full-scale-normalized.
   No AGC, no dynamic range compression: YAMNet was trained on unprocessed
   AudioSet audio, and gain-riding would flatten the loudness cue that
   distinguishes an impulsive `sharp_sound` from ambient noise.
5. **Accumulate** into the 4.8 s analysis buffer (`AnalysisAccumulator`);
   a full buffer triggers one `classify` call. A camera whose audio stalls
   mid-buffer never classifies a partial buffer — it simply produces no
   events until audio resumes.

**Dependency-minimalism tension (T2), resolved for AAC, open for Opus.**
`symphonia` (AAC-LC decode) and `rubato` (windowed-sinc resample) are now
workspace dependencies: both are pure Rust with no C linkage, keep
`unsafe_code = "forbid"` intact, and add no build-system surface — clean T2
cases (genuinely hard domains, per T3/D1). **Opus is the gap, twice over:**
`symphonia`'s Opus support is not production-grade (the mature options are
FFI — `audiopus` / `libopus`), *and* the pinned `retina` 0.4 series cannot
even depacketize an Opus RTP stream ([stream/ingest.md](../stream/ingest.md)
"Audio demux"), so no Opus frame reaches this component today. If Opus
support is needed, argue the FFI dependency on its own merits and amend T2
in [philosophy.md](../philosophy.md) in the same PR. A camera whose audio
codec is unsupported logs one WARN at stream start and has audio analysis
disabled for that camera — it never fails the camera, and it never touches
recording (D3).

### `OrtYamnetClassifier` — the production implementation

Constructed via `OrtYamnetClassifier::load(&ModelHandle, YamnetConfig)`, taking
a `&ModelHandle` rather than a path so integrity is verified before any session
is built — the [models.md](models.md) contract, identical to
`OrtYoloDetector::load` and `OrtArcFaceEmbedder::load`.

`YamnetConfig` defaults:

| Parameter | Default | Meaning |
|---|---|---|
| `sample_rate` | 16 000 | input rate the model requires |
| `window_samples` | 15 360 | 0.96 s |
| `hop_samples` | 7 680 | 0.48 s |
| `confidence_threshold` | 0.60 | min mapped-class score to emit a `SoundEvent` |

- **Input tensor:** `(1, 15360)` f32 raw waveform in `[-1, 1]`. No mel
  spectrogram is computed in Falcon — the standard YAMNet ONNX export embeds
  its own log-mel front end (64 mel bands, 25 ms frame, 10 ms hop), so
  duplicating it here would double-transform the signal.
- **Output tensor:** `(1, 521)` per-class scores over the AudioSet ontology.
- **Concurrency and batching:** one `parking_lot::Mutex<Session>`. In
  production the classifier sits behind `AudioBatchScheduler`
  (`audio/batch.rs`): the analyzer classifies buffers concurrently, and one
  dedicated thread takes their windows round-robin across cameras (one window
  per camera per turn) into runs of up to `audio.max_batch` windows. A model
  whose input has a dynamic batch dimension scores a batch in one
  `(N, 15360)` run; any other model, or one whose batched run fails, scores
  one window per run. Either way each window scores as it would alone. A
  camera holds at most two pending buffers; a third sheds its oldest buffer
  not yet started. A panicking scorer fails only its batch's buffers.
- **Mapping (521 → 4):** each Falcon class owns a fixed set of AudioSet class
  indices; the class score is the **maximum** over its member indices (not the
  sum — AudioSet labels within a group are highly correlated, and summing
  manufactures confidence). Indices outside every group are discarded. The
  mapping table lives next to the code in `ort_yamnet.rs` as a pinned constant
  (`YAMNET_CLASS_GROUPS`), in the same spirit as `COCO_CLASSES`
  ([detection.md](detection.md)):
  `alarm` ← *Alarm* (382), *Siren* (390), *Civil defense siren* (391),
  *Smoke detector, smoke alarm* (393), *Fire alarm* (394), *Car alarm* (304);
  `glass_break` ← *Glass* (435), *Shatter* (437);
  `sharp_sound` ← *Gunshot, gunfire* (421), *Explosion* (420), *Bang* (460),
  *Slam* (352), *Thump, thud* (454), *Breaking* (464);
  `speech` ← *Speech* (0), *Child speech* (1), *Conversation* (2),
  *Shout* (6), *Screaming* (11). Note the released `yamnet_class_map.csv`
  carries **no separate male/female speech classes** — the parent *Speech*
  class covers them, so the group pins the five rows the class map actually
  ships.

`classes()` returns all four; `name()` is `"ort-yamnet"`.

### Model licensing and provenance (reviewed — cleared)

The pinned default model clears redistribution review for an AGPL-3.0-only
service. Reviewed 2026-08 against primary sources; this review is a **blocking
gate** for any model-shipping or download path, and must be re-run before any
other model (PANNs, AST — D5) displaces YAMNet.

| Question | Finding |
|---|---|
| Model | **YAMNet** — Google, TensorFlow Model Garden (`research/audioset/yamnet`), MobileNetV1, 521 AudioSet classes |
| Weights license | **Apache-2.0.** The Model Garden repo `LICENSE` is Apache-2.0 and explicitly covers `/research`; `yamnet.py` carries the Apache-2.0 header; the model's author confirms the released checkpoint is distributed under the repo license. The TF Hub / Kaggle model card names no separate license and defers to the Model Garden. |
| ONNX conversion | **Does not change the license.** A converted ONNX artefact is a derivative work of the Apache-2.0 weights and remains Apache-2.0. Redistributing one carries the §4 obligations (ship the license text, preserve notices) — obligations, not restrictions. |
| Training data | Google's **AudioSet**: human-labeled 10 s YouTube segments. Google distributes only the label CSVs (**CC BY 4.0**) and pre-extracted 128-D features — never the underlying YouTube audio, which Falcon likewise never touches. The trained weights are released by the same party that holds them under Apache-2.0, so no training-data term passes through to the model artefact. |
| Ontology caveat | The AudioSet **ontology JSON is CC BY-SA 4.0** — the one share-alike license in the picture, and Creative Commons declares BY-SA 4.0 one-way compatible with GPLv3 only, **not** AGPL-3.0. The 521→4 mapping constant therefore derives its indices and class names from `yamnet_class_map.csv`, which ships **inside the Model Garden under Apache-2.0** — never from the ontology JSON. |
| AGPL-3.0 posture | Apache-2.0 is one-way compatible with the GPLv3 family. An Apache-2.0 model consumed by — or distributed beside — an AGPL-3.0-only service raises no conflict. |

What Falcon actually distributes: **no model bytes at all.** Neither the
repository nor the container image carries weights ([models.md](models.md) D3,
A1 — provisioning is out-of-band onto the local filesystem); Falcon ships only
the Apache-2.0-derived mapping constant and documentation pointing operators at
the canonical upstream artefact
([operations/deployment.md](../operations/deployment.md)). If a release
pipeline ever bundles the ONNX file into an image or a download, the
Apache-2.0 license text ships alongside it — packaging work, not a
compatibility question.

Sources (primary):
[tensorflow/models `LICENSE`](https://github.com/tensorflow/models/blob/master/LICENSE)
(Apache-2.0, covering `/research`);
[YAMNet README](https://github.com/tensorflow/models/blob/master/research/audioset/yamnet/README.md)
(model, AudioSet-YouTube training corpus, `yamnet_class_map.csv`);
[AudioSet download page](https://research.google.com/audioset/download.html)
(label CSVs CC BY 4.0; features, not audio, are distributed);
[AudioSet ontology repo](https://github.com/audioset/ontology)
(ontology CC BY-SA 4.0);
[audioset-users: "YAMNET LICENSE"](https://groups.google.com/g/audioset-users/c/Ly4guQnlv_o)
(author confirmation the released checkpoint is Apache-2.0).

### `StubAudioClassifier`

Returns a canned `Vec<SoundEvent>` ignoring the PCM; `classes()` returns all
four, `name()` = `"stub"`. Role: tests, plus the wiring fallback when
`audio.enabled = true` but no model file resolves — in that fallback the server
logs a loud startup warning that audio classification is inert, and the
`audio-analyzer` task runs but produces no sound events and never triggers
recording. This differs from object detection, where a missing model selects
no detector and disables analysis outright
([detection.md](detection.md#missing-model-disables-analysis)). The selection
logic (ModelStore check → `OrtYamnetClassifier`, else stub + warning) is owned
by the Audio classifier row of
[server/wiring.md](../server/wiring.md#the-implementation-selection-matrix);
the contract on this side is that
`OrtYamnetClassifier::load` accepts any verified `ModelHandle` and fails with
`CvError` (never panics) on a bad model.

### Per-camera flow

The steps below run in the **`AudioAnalyzer`** (`audio.rs`) — one supervised
consumer task for the whole camera set ([../server/wiring.md](../server/wiring.md)),
fed by each camera chain's audio tee (`tee_audio`,
[../stream/recording.md](../stream/recording.md) "Audio track") over one
bounded channel. The tee's hand-off is a non-blocking `try_send`, so a slow
or dead analyzer sheds analysis copies and never backpressures recording
(D3); per-camera decode state lives inside the analyzer, keyed by camera.

```
camera audio access units (AAC/G.711, from ingest)
   │ 1. decode → downmix mono → resample 16 kHz → f32 normalize   (pcm.rs)
   ▼
4.8 s analysis buffer (76 800 samples)
   │ 2. AudioClassifier::classify                       ── falcon_cv_audio_classify_seconds
   ▼
sound events (9 windows × 4 classes, thresholded)
   │ 3. drop confidence < audio.confidence_threshold
   │ 4. per-(camera, class) debounce (monotonic Instant) ── skip if within audio.event_debounce
   ▼
   5. persist the event row   THEN
   6. EventBus::publish                                 ── falcon_cv_audio_events_total
   │
   ▼ (if audio.trigger_recording)
   7. open the motion gate for audio.trigger_cooldown
```

**Threshold (step 3)** and **debounce (step 4)** mirror the visual pipeline's
two-control design exactly ([pipeline.md](pipeline.md) D3). The debounce key is
`(CameraId, AudioClass)` in a `parking_lot::Mutex<HashMap<_, Instant>>`,
monotonic `Instant`, default `audio.event_debounce` = 30 s — longer than
detection's 10 s because a siren is continuous for minutes and would otherwise
emit on every window. **Persist-then-publish (steps 5–6)** follows
[pipeline.md](pipeline.md) D2: the row is the durable record, the bus is lossy
fan-out.

There is no audio equivalent of the sampling throttle: audio is continuous and
the buffer length already fixes the inference rate at one call per 4.8 s per
camera.

### Audio-triggered recording

A classified sound event can start a recording that visual motion would not.
When `audio.trigger_recording` is `true` and an emitted event's class is in
`audio.trigger_classes` (default: `sharp_sound`, `alarm`, `glass_break` —
**not** `speech`, which is far too common to gate recording on), the camera's
motion gate is **forced open** for `audio.trigger_cooldown` (default 30 s) from
the event instant: every frame that reached ingest inside that window records
unconditionally, however late the recorder decides it. A further qualifying
event adds its own window, extending one it overlaps and never erasing one.
Outside every window the gate makes its normal visual decision with no state
carried over.

The mechanism is a one-way, non-blocking signal *into* the gate — the audio
path can open the gate and can do nothing else. It cannot close it, cannot
block it, and cannot fail it. The gate's own interface for accepting this
override, and its precedence against visual motion, are owned by
[recording](../stream/recording.md) (motion gate v2); this document owns only
*when* Falcon decides a sound is worth recording. The 30 s default is chosen so
a glass break at t=0 captures the entry that follows it; it is deliberately
longer than `audio.event_debounce`'s protection window is short.

### Persistence and events

Each emitted sound event both persists and publishes. What the event carries:

| Field | Meaning |
|---|---|
| `camera_id: CameraId` | the camera whose audio produced it |
| `class: AudioClass` | one of the four pinned classes |
| `confidence: f32` | mapped-class score, `[0, 1]` |
| `occurred_at` | wall-clock instant from the injected `Clock`, at the classified window's start |

The **storage** shape (table, indices, FK posture) is owned by
[schema](../db/schema.md) and the **API** shape (query, filter, subscription
payload) by [api/graphql](../api/graphql.md); this document deliberately fixes
only the payload's semantic content. The event-bus variant is registered in
[event bus](../core/event-bus.md)'s payload taxonomy, whose serde form is
external contract.

Write failures follow the existing `DeferredWriteQueue` posture
([pipeline.md](pipeline.md)): the row is enqueued for retry, the event
publishes immediately regardless, and drops are loud. The analyzer's queue
holds the same `cv:persistence` `HealthSignal` instance as the CV queue,
under its own `audio-writes` cause
([event bus](../core/event-bus.md) sharing rule).

### Health

A camera streaming **corrupt AAC** (mis-signalled config, chronic access-
unit damage) mirrors the keyframe decode-failure posture
([pipeline.md](pipeline.md)) instead of warning per frame forever: each
per-frame decode failure counts
`falcon_cv_audio_decode_failures_total{camera}` and bumps a per-camera
consecutive counter; at the threshold the camera's `cv:camera:{id}`
component degrades — on the SAME shared signal the detection scheduler
writes, under the `audio-decode` cause
([event bus](../core/event-bus.md)) — and the first successful decode
recovers it. The threshold deliberately reuses
`detection.decode_failure_threshold` (default 10; `0` disables the signal,
failures still count): "how many consecutive decode failures make a camera
health-visible" is one operator decision, not a per-media-type knob.
G.711 decode is total and never participates. Build-time chain failures
(an unsupported AudioSpecificConfig) remain the separate one-WARN
disable — that camera's analysis never ran, which D4's startup-warning
posture already covers.

### Metrics

Names follow [core/observability.md](../core/observability.md) conventions
(`falcon_<component>_<what>[_total|_seconds]`, low-cardinality labels):

| Metric | Type | Labels | Recorded at |
|---|---|---|---|
| `falcon_cv_audio_classify_seconds` | histogram | `classifier` | one `AudioClassifier::classify` call |
| `falcon_cv_audio_events_total` | counter | `class` ∈ the four pinned classes | per emitted (post-debounce) event |
| `falcon_cv_audio_decode_failures_total` | counter | `camera` | audio access unit failed to decode to PCM |
| `falcon_cv_audio_triggers_total` | counter | `camera` | motion gate forced open by a sound event |
| `falcon_cv_audio_batch_seconds` | histogram | `scorer` | one batched YAMNet run |
| `falcon_cv_audio_batch_windows` | histogram | — | windows in one batched run |
| `falcon_cv_audio_batch_failures_total` | counter | — | a batched run failed |
| `falcon_cv_audio_buffers_shed_total` | counter | — | a buffer dropped: its camera had too many pending |

All eight must be added to the workspace catalog in
[core/observability.md](../core/observability.md) — that table is
authoritative, and a metric absent from it does not ship (observability D4).

### Errors

Audio reuses the existing `CvError` taxonomy ([pipeline.md](pipeline.md)) with
no new variants: `ModelNotFound` / `IntegrityFailed` from `ModelStore::ensure`,
`Ort` from session build/run, `Scheduler` for unexpected output shapes and
blocking-task panics, `Database` for repo calls. PCM decode failures map to
`CvError::NalDecode` — the variant's payload is `&'static str` and its meaning
is already "a media access unit would not decode", which covers audio without
inventing a parallel variant.

## Decisions

- **D1 — ONNX via `ort`, like every other model in this crate.** Audio takes
  the standing inference choice ([detection.md](detection.md) D6, philosophy
  T3) rather than opening a second runtime: one session-management pattern
  (`Mutex<Session>` + `spawn_blocking`), one integrity gate (`ModelStore`), one
  set of failure modes. A second inference
  runtime for one model would be the exact relitigation T3 forbids. Rejected:
  a dedicated audio DSP/ML crate (new runtime, new failure modes, no reuse of
  the `ModelHandle` contract); hand-rolled DSP heuristics such as an energy
  transient detector (cheap, but cannot tell a slammed door from a gunshot, and
  a false-alarm-prone trigger that forces recording open is worse than no
  trigger).
- **D2 — Per-(camera, class) debounce, not global and not per-camera.**
  Debouncing per camera alone would let a continuous siren suppress a
  simultaneous glass break; debouncing globally would let one noisy camera mute
  every other camera. The key is `(CameraId, AudioClass)` — the same shape as
  the detection scheduler's `(CameraId, label)` key, deliberately, so operators
  reason about one debounce model. Rejected: no debounce (a 4-minute alarm
  emits ~500 events); a rate limiter (smooths but still emits, when the
  intent is exactly one event per episode).
- **D3 — Audio classification is structurally separate from the recording
  path.** The classifier consumes a copy of the audio stream and its only
  output into recording is the one-way "open the gate" signal. A classifier
  panic, a model that fails to load, an unsupported codec, or a stalled
  inference can never stop, delay, or fail a recording — recording is the
  product, analysis is best-effort ([pipeline.md](pipeline.md) A2, architecture
  A2). Concretely: the trigger is non-blocking and fire-and-forget, and a
  classifier error is logged and counted, never propagated to the recorder.
  Rejected: running classification inline in the recorder's frame loop (cheaper
  plumbing, but couples 24/7 recording durability to a model's behaviour —
  precisely the coupling [stream/recording.md](../stream/recording.md) D5's
  fail-the-recording posture makes dangerous).
- **D4 — Stub when unconfigured, warn loudly, never fail startup.** If
  `audio.enabled = true` and the model path does not resolve, wiring installs
  `StubAudioClassifier` and logs a prominent warning. Object detection no
  longer uses a stub here: its missing model disables analysis
  ([detection.md](detection.md#missing-model-disables-analysis)). Audio still
  wires its tees and its one `audio-analyzer` task around the stub, which
  produces no events. Rejected: aborting startup (a missing *optional*
  analysis model should never take down recording); silently disabling (the
  operator enabled it and would never learn it was inert).
- **D5 — YAMNet as the default model, mapped down to four classes.** YAMNet is
  the best-supported general audio event classifier with a clean ONNX export
  path, a documented 521-class AudioSet ontology, and a fixed, simple input
  contract (16 kHz mono waveform, 0.96 s frames). Falcon exposes four classes
  rather than 521 because an NVR's job is alerting, and 521 client-facing class
  names is an unusable API and unbounded metric cardinality. Evaluated
  alternatives: **PANNs** (higher AudioSet mAP, substantially larger models and
  heavier compute for classes Falcon collapses anyway); **AST** (transformer,
  strong accuracy, largest and slowest of the three, and Falcon runs this on
  the same CPU already doing YOLO inference). Neither wins decisively at
  home/SMB scale, so YAMNet ships as the pinned default (T4) and the trait
  makes swapping it a new impl, not a config knob.
- **D6 — Presence only: no transcription, no speaker identification.** The
  `speech` class reports that speech is present and nothing about its content
  or its speaker. Recording conversation content is a materially different
  privacy and legal posture from recording that a sound occurred, and it is
  adjacent scope Falcon does not grow (T1). Rejected: ASR integration; speaker
  embedding/matching by analogy to [face.md](face.md).
- **D7 — Off by default.** `audio.enabled` defaults to `false`. Most cameras
  have no microphone; audio recording is legally restricted in many
  jurisdictions in ways video is not; and the feature costs a model download,
  a decode, and continuous inference per camera. An operator opts in
  deliberately. This is the rare case where the T4 opinionated default is
  "off": the right default depends on hardware and law, neither of which
  Falcon can observe.

## Assumptions

- **A1** — Cameras that carry audio carry it over the same RTSP session as
  video, as a separate track, in AAC-LC or Opus. Falcon does not open a second
  connection, poll a vendor audio endpoint, or accept audio from any source
  other than the camera's RTSP stream (T1: standard protocols in).
- **A2** — Many cameras have **no microphone at all**, and many deployments
  must not record audio for legal reasons. The subsystem is therefore optional
  end to end: off by default (D7), per-camera capable of being absent without
  error, and never a dependency of the recording or visual-analysis paths.
- **A3** — Camera audio is unprocessed, near-field-to-mid-field, and often
  noisy (wind, rain, traffic, encoder artefacts at low bitrates). Confidence
  thresholds are tuned for **precision over recall** because a false
  `glass_break` forces recording open and alerts a human; a missed one costs
  a clip that visual motion very likely captured anyway.
- **A4** — Audio and video timestamps within a camera's RTSP session are
  mutually consistent to within a second — enough to correlate a sound event
  with the footage around it. This component does not attempt
  sample-accurate A/V synchronization; recording's audio track has its own,
  stricter alignment story ([stream/recording.md](../stream/recording.md)
  "Audio track", D9) that classification does not depend on.
- **A5** — Metric label cardinality stays bounded: `class` is the four pinned
  classes and `camera` is the configured camera set (observability A3).

## Current deviations

None. The ingest and PCM prerequisites shipped with S67 (audio demux and
passthrough recording); the classifier subsystem — `AudioClassifier` /
`OrtYamnetClassifier` / `StubAudioClassifier`, the `AudioAnalyzer`,
persistence, the bus payload and API surface, audio-triggered recording,
and the four audio metrics — shipped with S68. *(V1–V8 discharged; numbers
retired, never reused. V9, the model licensing gate, was discharged by S66
— see "Model licensing and provenance".)*
