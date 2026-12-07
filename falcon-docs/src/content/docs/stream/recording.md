---
title: "Recorder, motion gating, and muxing"
status: draft
---

**Owns:** `falcon-stream/src/recorder.rs`, `falcon-stream/src/motion.rs` (+ `motion/luma.rs`, `motion/onvif.rs`, `motion/tests.rs`), `falcon-stream/src/muxer.rs` (+ `muxer/hevc.rs`)
**Related:** [ingest.md](ingest.md) (frame contract), [supervision.md](supervision.md) (drives `Recorder::run`), [hls.md](hls.md) (consumes segments), [../storage/interface.md](../storage/interface.md) (key scheme, `put`), [../db/repositories.md](../db/repositories.md) (`SegmentRepo`, `RecordingRepo`), [../core/event-bus.md](../core/event-bus.md) (`SegmentWritten`), [keyframes.md](keyframes.md) + [../cv/pipeline.md](../cv/pipeline.md) (decoded keyframes the motion gate reuses), [../cv/audio.md](../cv/audio.md) (sound-event classification), [../configuration.md](../configuration.md) (`cameras.<label>.zones`, motion thresholds), [../server/wiring.md](../server/wiring.md)

## Purpose

The recorder consumes one camera's frame stream, slices it into
keyframe-aligned segments, gates them on motion, muxes them to fMP4,
uploads them through the `Storage` layer (which encrypts and fans out),
persists a `Segment` row, and announces each segment on the event bus.
This is the durable half of dataflow 1 in
[../architecture.md](../architecture.md).

## Design

### Recorder lifecycle

`Recorder::run(params, frames, cancel)` (`falcon-stream/src/recorder.rs:103-160`,
frame loop in `record_frames`, `recorder.rs:166-244`)
executes one *recording* — one supervisor connection attempt maps to one
recording row:

1. `RecordingRepo::start(camera_id, now)` creates the row and yields the
   `RecordingId` (`recorder.rs:112-117`).
2. `muxer.init_segment(&params)` is built and, if non-empty, uploaded to
   `{key_prefix}/recording-{rid}/init.m4s` (`recorder.rs:177-181, 294-313`).
3. **Frame loop** — a `tokio::select!` with `biased;` polling
   cancellation *first* so shutdown wins over a busy stream
   (`recorder.rs`). Per frame:
   - **audio frames** are appended to the segment's parallel audio buffer
     (`SegmentBuffer::push_audio`) and skip every step below — they are
     never gated, never counted as recorded video frames, and never
     consulted for a cut ("Audio track"). An audio frame arriving while
     **no video segment is open** (before the recording's first video
     frame) is dropped: audio is carried by video segments, so audio
     without a segment has nowhere durable to go;
   - **parameter rollover check** (video keyframes only): in-band SPS/PPS
     — or VPS/SPS/PPS on H.265 — are extracted
     (`extract_inband_parameter_sets`,
     [ingest.md](ingest.md)) and byte-compared against the current
     `StreamParameters` (`codec_config_eq`). A camera re-sending
     *identical* sets on every IDR never triggers; a *changed*
     configuration (resolution/profile switch) triggers
     `rollover_recording` — see below;
   - the motion gate is consulted, but **every frame is recorded**
     (adr/0044): `Record` marks the segment, and with it its chunk, as
     holding motion; `Skip` only increments
     `falcon_recorder_frames_without_motion_total`. The mark is what the
     retention sweeper's motion mode reads ([retention.md](retention.md));
   - frames increment `falcon_recorder_frames_recorded_total` and are
     pushed into the `SegmentBuffer`; a returned cut is emitted with the
     next sequence number.
   Stream end returns `Ok`; a stream error returns `Err`.
4. **Final flush** — whatever the buffer holds is emitted as a last
   segment; flush failure only warns (`recorder.rs:141-150`).
5. `RecordingRepo::end(rid, now, status)` with `Completed` on clean
   exit/cancellation, `Failed` on any error (`recorder.rs:152-157`).
   Steps 2–3 funnel through `record_frames`, so **every** exit path —
   including motion-gate (D5), muxer, storage, DB, and rollover failures —
   reaches steps 4–5; a recording row can never be leaked `active`
   (a leaked row would claim the camera is recording forever, and its
   last chunk would wait for the chunk sweep instead of the recording's
   end to be sealed).

### Parameter rollover (`rollover_recording`)

A mid-stream codec-configuration change previously produced unplayable
segments: the init segment is built once per recording, and
`build_segment` ignores `params`, so frames encoded under new SPS/PPS
were wrapped in an init that described the old ones. The recorder now
**rolls over to a fresh recording** at the changed keyframe, keeping the
one-init-per-recording model (migration 0004) true:

1. drain + emit the buffered segment into the current recording
   (`SegmentBuffer::drain_before`): the video drains wholesale (it all
   precedes the changed keyframe in stream order), and buffered **audio is
   partitioned at the rollover keyframe's PTS** exactly like a normal cut
   — frames with `pts <` the boundary ride out with the old recording's
   final segment, frames at/past it stay buffered for the new recording's
   first segment ("Audio track": an audio frame belongs to the segment
   containing its `pts`);
2. `RecordingRepo::end(rid, now, Completed)`;
3. adopt the in-band SPS/PPS into `params`, clearing `width`/`height` so
   the muxer re-derives them from the new SPS (`track_dimensions`);
4. `RecordingRepo::start` a new recording, rebuild + upload its init
   segment (`init_segment` also resets the muxer's fragment numbering),
   restart `sequence` at 0;
5. count `falcon_recorder_param_rollovers_total{camera}` and `info!` both
   recording ids.

A failure between steps 2 and 4 (the successor's `start` or init upload)
propagates to `run`'s finalization like any other error, with one
carve-out: the old recording was already honestly ended `Completed` in
step 2, and the finalization **must not re-end it `Failed`** — the
recorder tracks the ended-without-successor window and skips the final
`end` inside it. A failure after step 4's `start` finalizes the NEW
(active) recording `Failed`, as usual.

The RTSP session is never touched — only the recording rolls. HLS follows
automatically via its recording-switch handling ([hls.md](hls.md)): the
media playlist emits `#EXT-X-DISCONTINUITY` and a fresh per-recording
`#EXT-X-MAP` at the boundary, so compliant players reset cleanly across the
resolution/profile change. A camera whose SDP
carried no parameter sets rolls over once on the first in-band keyframe —
that first, init-less recording is finalized immediately in favor of one
with a correct init segment.

### Cut policy (pinned)

`SegmentBuffer::push` (`recorder.rs:421-483`) decides cuts. **Elapsed time
is PTS delta, not wall clock**: `elapsed = frame.pts − first_pts`
(`recorder.rs:428-433`; D2).

- **Keyframe cut:** once `elapsed >= target_segment_duration` *and* the
  incoming frame is a keyframe, cut **before** that keyframe: the buffered
  frames become the segment, and the buffer is re-seeded with the keyframe
  so the next segment starts on it (`recorder.rs:435-457`).
- **Hard cut:** if `elapsed >= max_segment_duration`, cut anyway (segment
  will not start on a keyframe) and log a `warn!`
  (`recorder.rs:459-479`). Safety net against streams that stop producing
  keyframes.

`RecorderConfig` (`recorder.rs:27-54`):

| Field | Default (`defaults_for_camera`) |
|---|---|
| `target_segment_duration` | 2 s (`recorder.rs:49`) — wiring overrides with `cameras.*.segment_duration_seconds` (`falcon-server/src/wiring.rs:543-549`) |
| `max_segment_duration` | 8 s (`recorder.rs:50`) |
| `key_prefix` | `cameras/{camera_id}/segments` (`recorder.rs:51`) |
| `chunk_duration` | 60 s — wiring passes `storage.chunk_duration` |

### Segment emission ordering (pinned)

A segment is stored as one **fragment** of the camera's open **chunk**
(adr/0008, adr/0036; `falcon-record/src/chunking.rs`). `finalize_segment`
performs, strictly in order:

1. `muxer.build_segment(params, frames, duration)`;
2. `ChunkStore::append` to the open chunk's spool entry, opening one first
   (row, then spool entry) at `{key_prefix}/recording-{rid}/chunk-{seq:08}.chunk`
   when none is open or it belongs to another recording; recording
   `falcon_recorder_segment_append_seconds` (histogram, label `muxer`);
3. `SegmentRepo::insert` of the `Segment` row (sequence, `started_at`,
   `duration_seconds`, `size_bytes`, `storage_key` = the chunk,
   `byte_offset`, `content_type`, `is_keyframe_aligned`);
4. publish `EventPayload::SegmentWritten` on the bus and increment
   `falcon_recorder_segments_total` (label `camera`);
5. once the chunk holds `chunk_duration` of media: upload it whole
   (`ChunkStore::seal`, the one backend write and fsync per chunk) and mark
   it `sealed` — `falcon_recorder_chunk_seal_seconds`,
   `falcon_recorder_chunks_sealed_total`.

The open chunk is also sealed at a parameter rollover and when the
recording ends; a chunk never spans recordings. A writer claims its chunk
(`ChunkStore::claim`) before writing the row; a failed seal (a backend or
S3 outage) drops the claim and leaves the chunk open in the spool. The
server's `chunk-sweeper` task reconciles every open chunk no writer
claims each minute (`retry_unowned_chunks`), and boot recovery does the
same for every open chunk before any camera starts
(`falcon-record/src/recovery.rs`): both keep the fragments whose bytes
survived whole, drop the index rows past them, and seal the rest. The
`falcon_chunks_unsealed` gauge counts the chunks a pass could not seal.
Spool entries live under `{spool_dir}/open-chunks/`, the only part boot
recovery lists and prunes.

**Bytes → row → event** is a decision (D1), not an accident.

Metrics catalog entries: `falcon_recorder_frames_without_motion_total`,
`falcon_recorder_frames_recorded_total`,
`falcon_recorder_segment_append_seconds`,
`falcon_recorder_chunk_seal_seconds`, `falcon_recorder_chunks_sealed_total`,
`falcon_recorder_segments_total` — see
[../core/observability.md](../core/observability.md).

### Motion gating

`MotionGate` (`falcon-stream/src/motion.rs:39-43`): `decide(&MediaFrame) ->
MotionDecision::{Record, Skip}` plus a stable `name()`. The verdict marks
chunks; it never drops a frame (adr/0044). Implementations:

- `AlwaysRecord` (`motion.rs:47`) — the neutral gate, `name =
  "always_record"`. Selected when no mode of the camera's
  `cameras.<label>.recording` (its own or a schedule window's) is
  `motion`.
- `LumaDeltaGate` (`motion.rs:213`) — **the production gate**, `name =
  "luma_delta"`. Selected when some mode of `cameras.<label>.recording`
  is `motion`.
  Pinned below.
- `PayloadDeltaGate::new(delta_bytes)` (`motion.rs:69-98`) — records a
  frame iff `|len − prev_len| >= delta_bytes`; `name = "payload_delta"`.
  **Retired to a dev/test stand-in.** It approximates "something changed"
  only because keyframes and inter-frames differ in size, which is a
  property of the encoder, not of the scene: a static view of a parking
  lot and a view of a busy street produce the same verdict. It survives
  only for tests and benchmarks that need a deterministic, decode-free
  gate, and it is **never wired into production**. Selecting it requires
  an explicit `synthetic://` camera or a test harness — no TOML value
  reaches it.

#### `LumaDeltaGate` — downscaled luma delta with SSIM refinement

The gate (`falcon-stream/src/motion.rs`, analysis in `motion/luma.rs`)
runs on **decoded keyframes**, and specifically on the keyframes the CV
pipeline already decodes ([../cv/pipeline.md](../cv/pipeline.md),
[keyframes.md](keyframes.md)): the scheduler decodes every keyframe once
— upstream of its sampling throttle — and hands the `DynamicImage` to
`LumaDeltaGate::observe_keyframe(pts, image)` through the
`DecodedKeyframeSink` bridge ([../server/wiring.md](../server/wiring.md)
`MotionGateDirectory`); the gate never invokes `KeyframeDecoder` itself.
**No additional decode cost is incurred** — this is the whole reason the
design decodes keyframes rather than every frame, and it is why the gate's
decision granularity is one keyframe, not one frame (D8). Between
keyframes the gate holds its last verdict; because the recorder cuts on
keyframe boundaries (D4), a verdict change always lands on a segment
boundary and never splits a segment.

Pipeline per decoded keyframe:

1. **Downscale to luma.** Nearest-sample down to a fixed **320 × 180**
   working buffer, then convert to 8-bit luma (16:9; non-16:9 sources are
   scaled to fit, and the buffer holds only in-frame pixels, so letterbox
   padding never enters any count; a source already smaller than 320 × 180
   is analyzed at its native size rather than upscaled — thresholds are
   fractional, so the smaller denominator is equivalent). Downscale-first
   with nearest sampling is what makes the sink's cost contract true: the
   pass touches one source pixel per analysis pixel — O(57 600) regardless
   of source resolution, genuinely sub-millisecond even at 4 K, where a
   full-resolution luma pass would be ~8.3 M pixels inline on the
   scheduler task. Nearest sampling forgoes averaging's noise smoothing;
   that is `motion_luma_threshold`'s job (step 2), and sampling is fully
   deterministic. 320 × 180 = 57 600 samples is small enough that the
   whole comparison is sub-millisecond and large enough that a person at
   20 m still spans several pixels. The buffer size is fixed, not derived
   from source resolution, so a 4 K camera and a 720p camera share one
   threshold scale.
2. **Per-pixel delta.** Against the previously *retained* working buffer,
   count pixels whose absolute luma difference is
   `>= motion_luma_threshold` (default **12** of 0..255 — above sensor
   noise and gentle auto-exposure drift, below any real subject).
3. **Zone masking.** A pixel contributes only if it lies inside at least
   one zone mask (below). Pixels outside every zone are ignored entirely —
   they are not counted as changed and not counted in the denominator.
4. **Trigger test.** Per zone, `changed_fraction = changed_pixels_in_zone
   / masked_pixels_in_zone`. A zone fires when `changed_fraction >=` that
   zone's sensitivity (default **0.02**, i.e. 2 % of the zone's pixels).
   The frame is a motion candidate if **any** zone fires.
5. **SSIM refinement.** A raw luma delta fires on global illumination
   steps — a light switching on, a cloud, an IR-cut filter flip — which
   are exactly the false positives that fill a disk. Candidates are
   confirmed by computing SSIM over the **8 × 8 windows, restricted to the
   firing zones, that contain at least one changed pixel**; the candidate
   is confirmed only if `mean_ssim < 0.90`. A uniform brightness shift
   changes *every* window while preserving local structure (each scores
   near 1.0), so it is rejected; a subject destroys local structure
   exactly in the windows it touches, which score far below. Restricting
   the mean to changed windows is load-bearing: averaged over *all* of a
   zone's windows, a person spanning 2 % of the frame would be diluted by
   the untouched 98 % to a mean near 1.0 and the gate would never confirm
   localized motion. SSIM is computed only on candidates, so the
   steady-state cost is step 2 alone.
6. **Retain.** The working buffer is retained as the new baseline **on
   every keyframe**, confirmed or not, so slow scene evolution (sun angle,
   parked cars) is absorbed rather than accumulating into a spurious
   trigger.

**Cooldown and hysteresis.** Recording must not flap on and off across a
subject who pauses. The gate is a two-state machine:

- `Idle → Active` on a **confirmed** trigger. The transition is
  retroactive to the triggering keyframe, however late analysis finds it
  (adr/0053). The analysis runs on the CV feed, asynchronous to the
  recorder, and `decide` **never waits** for it: it answers with the
  verdict the gate holds. When analysis then confirms a trigger at a
  keyframe `decide` had already answered `Skip` for, the gate reports
  that PTS (or where its `Skip` answers began, if later) through
  `MotionGate::take_late_motion`. The recorder maps it to wall time
  through the frame it is recording and marks the footage from there:
  the part and segment being cut and the open chunk in memory, and the
  camera's sealed chunks still awaiting their tier that end after it, in
  the database (`ChunkRepo::mark_motion_after`). Each report counts in
  `falcon_recorder_late_motion_total`. Motion reported after its chunk
  was tiered, over 10 minutes late, is lost.
- `Active → Idle` only after `motion_cooldown_seconds` (default **10.0**)
  of *media time* — PTS delta, matching D2, never wall clock — has passed
  with no confirmed trigger. Every confirmed trigger restarts the
  cooldown.
- While `Active`, the confirm threshold is halved (`0.5 ×` each zone's
  sensitivity, and SSIM confirm at `< 0.95`), so sustained but weak motion
  holds recording open. This asymmetry — hard to arm, easy to stay
  armed — is the hysteresis.

A **PTS regression** (reconnect within one supervisor chain, so the same
gate instance sees a fresh media timeline) re-seeds the baseline — the two
timelines' frames must not be diffed — and, when `Active`, restarts the
cooldown window at the new timeline's first analyzed PTS, so a stale
`last_confirmed` PTS from the old timeline can neither wedge the gate open
nor snap it shut.

`MotionDecision::Record` is returned for every frame while `Active`,
including inter-frames the gate never examined; `Skip` for every frame
while `Idle`. Metric: `falcon_motion_state_transitions_total{camera,to}`
(`to ∈ {active, idle}`), and `falcon_motion_changed_fraction{camera,zone}`
as a gauge — one series per configured zone, labelled with the zone's
`name`; a zoneless camera's implicit whole-frame zone is labelled
`zone="frame"`.

#### Fail-open starvation latch (D11)

A gated camera whose analysis feed never delivers a **single** verdict
would hold its initial `Idle` verdict forever and record *nothing* — the
silent zero-footage failure a surveillance recorder must never exhibit.
The gate therefore fails open, on two triggers (`motion.rs`, both
edge-triggered — exactly one `WARN` and one
`falcon_motion_gate_fail_open_total{camera, reason}` increment, plus the
`cv:camera:{id}` degrade the scheduler's codec gate emits independently
([../cv/pipeline.md](../cv/pipeline.md) "Codec capability")):

- **Unsupported codec** (`reason="unsupported_codec"`): the composition
  root hands every gate the selected decode backend's codec capability
  (`AnalysisCapability`, built from `KeyframeDecoder::supports` — the
  camera's codec is known only post-connect, so the check runs in
  `decide` on the first frame, where the codec actually arrives). A frame
  whose codec the backend cannot decode at all (today: H.265 on the CPU
  backend, [../cv/pipeline.md](../cv/pipeline.md) D7) latches the gate
  open immediately — no verdict can ever arrive, so waiting out the
  starvation threshold would only lose the first keyframes' footage.
- **Starvation** (`reason="starvation"`): after
  `STARVATION_FAIL_OPEN_KEYFRAMES` (**10**, pinned in `motion.rs`)
  video keyframes decided before their analysis arrived, with **no
  analysis verdict having ever arrived on this gate**, it latches open. This
  covers every starvation cause — a decoder crash-loop, a
  misconfigured/dead CV pipeline, a codec gap the capability seam missed
  — not just the codec case. A gate that has ever received a verdict is
  *lagging*, not starved: the hold-last-verdict policy above stands
  unchanged and nothing counts toward the latch.

While latched, `decide` returns `Record` for every frame. The latch is **one-way for the gate's lifetime**: a
chain rebuild (`updateCamera`, zone mutations) or restart builds a fresh
gate and re-evaluates. `observe_keyframe` keeps analyzing throughout, but
its verdicts no longer gate recording on a latched camera.

#### ONVIF-triggered force-open

A camera's own motion detector is a genuinely different sensor from Falcon's
luma analysis: it sees the full-rate stream rather than keyframes, it often
uses PIR or vendor rules Falcon cannot reproduce, and — decisively — it works
on cameras Falcon cannot decode at all. With `cameras.<label>.onvif_events`
set, an ONVIF pull-point subscription ([onvif.md](onvif.md) D6) feeds it in,
in one of two shapes chosen by whether a visual gate exists:

| A `motion` mode | Gate the recorder consults | What the subscription does |
|---|---|---|
| yes | `OnvifBackedGate` (composite) | forces `LumaDeltaGate` open for `motion_cooldown_seconds` on a **start** edge, and drives the `OnvifMotionGate` that takes over if the visual gate latches fail-open |
| no | `OnvifMotionGate` | is the gate: records while the device reports motion, plus `motion_cooldown_seconds` after it stops |

Both windows are over frame **arrival**, like the audio one below: the
driver stamps each notification with Falcon's own clock as it is delivered
(never the device's `UtcTime`, which a camera without a working RTC gets
wrong), and `OnvifMotionGate` keeps the device's edges as windows from a
start edge to its stop edge plus `motion_cooldown_seconds`. A frame records
when its `received_at` falls inside one, however late the recorder decides
it, so a recorder lagging ingest still marks exactly the footage that
arrived during the motion and its cooldown. The gate also times each
motion on the monotonic clock, so a wall clock stepping back while motion
is live splits the window rather than losing it: the part before the step
covers as long as the motion lasted from its start, and the motion goes
on from where it opened on the stepped clock, through the cooldown. A
step during a cooldown already running can still cut it short. Fail-open is the exception: it
describes the feed now, so while it holds every frame records whatever its
arrival.

Only the **start** edge forces the visual gate open. A device saying "motion
ended" must never *close* a gate Falcon's own analysis is still holding open
— the override is one-way by construction, exactly as the audio one is, and
two sensors disagreeing has to resolve toward recording.

`OnvifBackedGate` runs the visual gate first even when it expects it to be
blind, because that call is what detects and latches an undecodable codec and
emits the operator-facing warning; only then does it hand the verdict to the
device. This is a **runtime** handover rather than a wiring-time choice
between two gates, because a camera's codec is not known until after connect
(D11). Its effect is the case D11 could previously only fail open on: an
H.265 camera on a CPU-only host goes from recording 24/7 to gating on what
the camera reports.

`OnvifMotionGate` starts fail-open and returns there whenever the feed is
lost, so a subscription that has not been established yet, or has died,
records rather than holds `Skip`. Unlike D11's latch it **recovers** when the
feed returns: D11 covers a permanent condition decided once at startup (a
codec this backend will never decode), while a subscription is transient by
nature and a camera reboot must not disable gating for the process lifetime.

The fail-open is lifted by the **first delivered notification**, not by the
subscription establishing. An established subscription proves only that the
device's Events *service* answered; it says nothing about whether its motion
*rule* is enabled, and a camera in its factory state subscribes cleanly and
then publishes nothing forever. Closing the gate on subscription alone
therefore recorded nothing at all — silently, indefinitely, and on exactly
the H.265-on-a-CPU-host camera this feature exists to improve.

Silence after that first notification is left alone, deliberately. A still
scene and a detector that was switched off are indistinguishable from here,
so treating silence as a fault would force continuous recording on precisely
the quiet scenes gating exists to skip. What a subscribed-but-silent camera
gets instead is a `warn` after three minutes and a
`falcon_onvif_silent_subscriptions_total` increment, naming the likely cause
— the gate is already safely open, and the operator is the one who can tell
a quiet driveway from a disabled rule.

#### Audio-triggered force-open

`LumaDeltaGate::force_open(at, cooldown)` (`motion.rs`) is the gate's one
override input — the receiving end of [audio-triggered
recording](../cv/audio.md): the audio analyzer calls it (through the
composition root's `MotionGateDirectory`, which implements falcon-cv's
`RecordingTrigger`) when a qualifying sound event fires, and *when* a sound
qualifies is owned entirely by [cv/audio](../cv/audio.md). Pinned
semantics:

- **For a frame that arrived inside the window, `decide` returns `Record`
  unconditionally** — every frame kind, keyframe or not, with **no visual
  consultation**. The window is `[at, at + cooldown)` over frame
  **arrival** (`received_at`, stamped at ingest), with `at` the instant the
  analyzer emitted the event on the same wall clock. Not media time,
  because the triggering sound carries no PTS on this camera's video
  timeline; and not the instant of the decision, which trails arrival by
  however far the recorder lags ingest, up to the whole write queue
  (adr/0053) — keyed on that, a lag past the cooldown left the tail of the
  window unmarked and marked frames from before the sound.
- **One-way and non-blocking.** `force_open` stores a window under the
  state lock and returns; it cannot close the gate, cannot block a
  `decide`, and cannot fail (D5 does not apply — there is no error path).
  A classifier failure therefore can never stop a recording
  ([cv/audio](../cv/audio.md) D3).
- **Re-arm extends.** A further call adds its own window, merged with one
  it overlaps; it never shortens or erases a window a lagging recorder has
  yet to reach. Windows the recorder is a minute past, having decided a
  frame inside or just before them, are pruned; a frame
  more than a minute behind the newest decided is the wall clock stepping
  back, and restarts that horizon from it, so windows opened on the
  stepped clock still match. At most 64 are held: past that the two oldest merge into the span covering
  both, recording more rather than less.
- **Outside every window the visual decision stands, with no state carried
  over.** The luma analysis (`observe_keyframe`) keeps running throughout
  the window, so after it the gate is exactly where visual motion alone
  would have put it — an `Active` gate stays `Active` on its own cooldown,
  an `Idle` gate resumes skipping.
- `AlwaysRecord` cameras have no gate registered in the directory; the
  trigger is a no-op there because they already record unconditionally.

#### Per-camera polygon zones

A camera's motion zones are a **named list of polygons in normalized
frame coordinates**, each with its own sensitivity. Coordinates are
`[0.0, 1.0]` on both axes, origin top-left, so a zone is independent of
the camera's resolution and survives a resolution change or a parameter
rollover without editing.

```toml
[cameras.driveway]
# … id, name, url, …
recording = { mode = "motion" }
motion_sensitivity = 0.02          # camera default, used by unzoned frames
motion_luma_threshold = 12
motion_cooldown_seconds = 10.0

[[cameras.driveway.zones]]
name = "driveway"
polygon = [[0.05, 0.55], [0.95, 0.55], [0.95, 0.98], [0.05, 0.98]]
sensitivity = 0.015

[[cameras.driveway.zones]]
name = "front-door"
polygon = [[0.40, 0.20], [0.62, 0.20], [0.62, 0.70], [0.40, 0.70]]
sensitivity = 0.04                 # smaller region, less tolerant of noise
```

- **Semantics.** A pixel is evaluated iff it falls inside at least one
  zone. Pixels outside **every** zone are ignored — that is the point of
  zones: the sidewalk, the neighbour's window, and the tree that moves in
  wind are excluded, not merely down-weighted. Overlapping zones are
  legal; a pixel in two zones contributes to both zones' fractions
  independently, and either firing is sufficient.
- **Empty list = whole frame.** `zones` absent or `[]` means one implicit
  zone covering the entire frame at `motion_sensitivity`. This is the
  default and requires no configuration; zones are opt-in refinement.
- **Rasterized once at config load, never per frame.** Each polygon is
  rasterized to a 320 × 180 bitmask (even-odd fill, sampled at pixel
  centers) at config load, and the per-zone masked-pixel count is
  precomputed as the fraction denominator. The per-keyframe hot path does
  a bitmask test and an integer increment — no point-in-polygon test ever
  runs per pixel per frame. Masks are immutable for the process lifetime
  of a config generation; a config reload rebuilds them. The one
  edge-triggered exception: a camera analyzed below the standard
  resolution (a source smaller than 320 × 180, or a resolution rollover)
  re-rasterizes the masks once at the actual analysis dimensions —
  normalized coordinates keep meaning the same fraction of the frame —
  and steady state still never rebuilds.
- **Validation** (at load, in the `deny_unknown_fields` spirit): `name`
  non-empty and unique within the camera; `polygon` at least 3 vertices,
  every coordinate in `[0.0, 1.0]`; `sensitivity` in `(0.0, 1.0]`. A
  polygon whose rasterized mask is empty — degenerate or sub-pixel — is a
  load error, not a silently dead zone, because a zone that can never fire
  means a camera that never records.
- **One zone source: the camera's row.** Zones live in
  `cameras.zones_json` (adr/0046, adr/0047), written by `PUT
  /api/cameras/{id}/zones` or `falcon config import`; `NULL` means no
  zones (the implicit whole-frame zone). The normalized-coordinate model
  means the editor writes exactly the values a human writes in an import
  file, and both pass the **same validation** (this section's rules, the
  empty-mask load-error rule included) before anything is stored. A zone
  write takes effect on the running camera through the reconciler's
  rebuild path — a recording boundary, like any camera edit
  ([../server/wiring.md](../server/wiring.md) runtime lifecycle) — no
  restart involved.

Wiring (`falcon-server/src/wiring.rs` `select_motion_gate`) maps
`cameras.<label>.recording` (`uses_motion`): a `motion` mode → `LumaDeltaGate` built from the
camera's thresholds and its zones (`resolve_motion_zones` fills each
zone's inherited sensitivity) plus the selected decode backend's
`AnalysisCapability` (the fail-open latch's codec input, D11), otherwise
`AlwaysRecord`. Every chain build reads the camera's zones, masks and
`recording_json` settings from its row through the reconciler
([../server/wiring.md](../server/wiring.md)); a camera with no recording
settings records continuously.
A camera created at runtime carries no config zones and records
continuously: a zone mutation on it persists but is inert until a
`motion` mode is set through `PUT /api/cameras/{id}/recording`.

### fMP4 muxing — `SegmentMuxer` and `Mp4SegmentMuxer`

The trait (`falcon-stream/src/muxer.rs:30-51`): `init_segment(&params)`,
`build_segment(&params, &frames, duration)`, `content_type()`, `name()`.
The recorder uses one muxer's `content_type()` for both init and media
uploads.

`Mp4SegmentMuxer` is the production implementation, producing valid
ISO-BMFF from the Annex-B access units — **no transcoding, no external
process** (D3). Every codec listed below is **remuxed, never converted**:
the elementary stream bytes that leave the muxer are the bytes the camera
produced. See D6 — that is a permanent property of this component, and
nothing in the H.265 or audio design below relaxes it.

- **Init segment** = `ftyp` + `moov`. The `moov` carries a video `trak`
  and, when the camera supplies audio, a second audio `trak` (see "Audio
  track" below). `mvex`/`trex` declares each track fragmented. Timescale
  for the video track is **90000** ticks/s.
  - **H.264 video track**: an `avc1` sample entry embedding an `avcC`
    (AVCDecoderConfigurationRecord) built from
    `StreamParameters.sps`/`pps` (start codes stripped); track
    width/height from the SPS.
  - **H.265 video track**: an `hvc1` sample entry embedding an `hvcC`
    (HEVCDecoderConfigurationRecord, ISO/IEC 14496-15 §8.3.3.1) built
    from `StreamParameters.vps`/`sps`/`pps` (start codes stripped); track
    width/height from the SPS's `pic_width_in_luma_samples` /
    `pic_height_in_luma_samples` less any conformance-window offsets.
    The `hvcC` header fields — `general_profile_space`,
    `general_tier_flag`, `general_profile_idc`,
    `general_profile_compatibility_flags`,
    `general_constraint_indicator_flags`, `general_level_idc`,
    `chroma_format_idc`, `bit_depth_luma_minus8`,
    `bit_depth_chroma_minus8` — are read from the SPS's
    `profile_tier_level` structure, not guessed.
    `lengthSizeMinusOne = 3` (4-byte NAL lengths, matching the H.264
    path). The record's remaining fields are pinned to "unknown/
    unspecified": `min_spatial_segmentation_idc = 0`,
    `parallelismType = 0`, `avgFrameRate = 0`, `constantFrameRate = 0`;
    `numTemporalLayers` and `temporalIdNested` come from the SPS
    (`sps_max_sub_layers_minus1 + 1`, `sps_temporal_id_nesting_flag`).
    An **unparsable SPS** zeroes the profile_tier_level fields rather
    than failing the mux (garbage in, valid boxes out); the codec-string
    derivation in [hls.md](hls.md) rejects that placeholder so the lie
    `hvc1.0.0.L0` is never advertised. The parameter sets are emitted as
    **one array per non-empty class** — three for a complete
    configuration — in `numOfArrays` order VPS (32), SPS (33), PPS (34),
    each with `array_completeness = 1` since `hvc1` (not `hev1`) promises
    no in-band parameter sets. Selection is deliberate: `hvc1` is what
    Safari and hls.js require for fMP4 HLS. The H.265 `ftyp` advertises
    no codec brand (`isom`/`iso5`/`iso6`/`mp41` only — ISO/IEC 14496-15
    defines no `hvc1` *file brand*; the fourcc is a sample entry), where
    the H.264 path keeps its `avc1` structural brand.
  - The sample-entry choice follows `StreamParameters.video_codec`;
    `codec_info_from_init` in [hls.md](hls.md) reads it back out.
- **Media segment** = optional `styp` + one or more `moof` + `mdat` pairs.
  A segment is cut into **parts** of about `part_duration`
  ([hls.md](hls.md) `EXT-X-PART`), and the object the recorder stores is the
  **byte-exact concatenation of those parts in order** — the first part carries the segment's `styp`, later
  parts are bare `moof`+`mdat`. A segment short enough to fit in one part is
  the degenerate case and is byte-identical to the pre-LL-HLS output.
  - `mfhd.sequence_number` comes from **one monotonic per-recording fragment
    counter**, incremented once per part, that `init_segment` resets to 0 at
    the start of each recording (mfhd is 1-based, so the first fragment is
    1). *(Generalized from the earlier pin, `recorder segment sequence + 1`,
    when segments gained parts: with one part per segment the two are the
    same number, and with several the counter keeps climbing rather than
    repeating within a segment.)* The `SegmentMuxer` trait still does not
    pass the recorder's sequence to the muxer, which is why the counter is
    the muxer's own (`muxer.rs`).
  - `tfdt.baseMediaDecodeTime` = first frame's `dts` in 90 kHz ticks,
    relative to the recording's first frame — derived from PTS/DTS the
    ingest already provides, never from wall clock.
  - `trun` per-sample: duration from successive DTS deltas (last sample
    reuses the previous delta), size, composition offset `pts − dts`,
    and sample flags marking keyframes as sync samples.
  - `mdat`: each access unit repackaged **Annex-B → length-prefixed** —
    every `0x00000001`-prefixed NAL becomes a 4-byte big-endian
    length-prefixed NAL. This conversion is **codec-independent**: it
    walks start codes and rewrites prefixes without interpreting NAL
    payloads, so the identical routine serves H.264 (AVCC) and H.265
    (HVCC). Only the *filtering* differs — on the H.265 path the
    parameter-set NALs (types 32/33/34) and AUD (35) are dropped from
    `mdat` because `hvc1` with `array_completeness = 1` promises they
    live only in the `hvcC`. The H.264 path filters **nothing**: in-band
    SPS/PPS repeats stay in `mdat` byte-for-byte (players tolerate them
    under `avc1` in practice), and its output is pinned **byte-identical**
    to the pre-H.265 muxer by a checked-in golden regression test
    (`muxer.rs` `h264_output_is_byte_identical_to_pre_hevc_golden`). No
    bit of the slice data is touched on either codec.
- `content_type()` = `"video/mp4"`, `name()` = `"fmp4"`.

### Audio track

When the camera supplies audio ([ingest.md](ingest.md) "Audio demux";
`StreamParameters.audio` is `Some`), the init segment carries a **second
`trak`** (track id **2**, `next_track_ID` 3, a second `trex` in `mvex`)
and each media segment carrying audio frames carries a second `traf` in
the same `moof`. Audio is **passthrough only** — the same prohibition D6
places on video applies unchanged to audio; Falcon never transcodes AAC to
Opus, never re-samples, and never mixes.

- **Sample entries** (pinned; `write_audio_sample_entry`, `muxer.rs`):
  - `mp4a` with an `esds` for `AudioCodec::Aac`: ES_Descriptor (ES_ID 0)
    > DecoderConfigDescriptor (ObjectTypeIndication `0x40`, streamType 5,
    buffer/bitrates 0 = unknown) > DecoderSpecificInfo carrying the
    AudioSpecificConfig **verbatim from the SDP fmtp `config`** >
    SLConfigDescriptor predefined 2. Single-byte descriptor lengths — an
    ASC is a handful of bytes.
  - `Opus` with a `dOps` box for `AudioCodec::Opus`: Version 0,
    OutputChannelCount from the session, **PreSkip 0** (the RTP
    passthrough cannot see the encoder's lookahead, and 0 never discards
    audible samples), InputSampleRate 48000, OutputGain 0,
    ChannelMappingFamily 0.
  - `ulaw` / `alaw` for `AudioCodec::Pcm` (G.711 payload types 0 and 8,
    per `AudioParameters.law`), with the legacy AudioSampleEntry
    `samplesize` field set to **8** (bits per companded sample); `mp4a`
    and `Opus` keep the conventional 16.
- **16.16 range guard.** The audio sample entry's `samplerate` field (and
  the video `tkhd` width/height) is 16.16 fixed-point: values ≥ 65536
  would silently wrap in the `<< 16` and the init segment would lie to
  every player. `init_segment` refuses such stream-supplied parameters
  with a typed `StreamError::UnrepresentableParameter` before writing any
  box — surveillance audio is 8–48 kHz in practice, so the refusal is a
  misconfiguration report, not a capability loss.
- **Timescale** is the audio stream's own sample rate — 48000 for Opus,
  the AAC stream's rate for `mp4a`, 8000 for G.711 — **not** 90000. The
  two tracks legitimately run on different timescales; `tfdt` values are
  each expressed in their own track's units, both derived from the same
  ingest PTS origin (the muxer keeps the recording origin in nanoseconds
  precisely so the audio conversion doesn't inherit 90 kHz rounding), so
  they stay aligned without a shared clock.
- **Interleaving (pinned).** Per-fragment runs, not per-sample: one
  `moof` holds the video `traf` then the audio `traf`, and the shared
  `mdat` holds the video run's bytes followed by the audio run's bytes,
  each `trun.data_offset` pointing at its own run (default-base-is-moof).
  Audio frames are carried **verbatim** — no length prefixes, no
  reframing; `trun` sample sizes delimit them. The audio `trun` is
  version 0 with data-offset + sample-duration + sample-size only: no
  per-sample flags (every audio sample is a sync sample under the `trex`
  defaults) and no composition offsets (audio pts == dts).
- **Sample durations (pinned).** Successive DTS deltas in the audio
  timescale; the **last** sample takes the codec's nominal frame duration
  (AAC: the ASC frame length, 1024 or 960; Opus: 20 ms; G.711: one tick
  per payload byte — 8-bit mono samples at the track timescale).
- **Segment boundaries are cut by video, always.** The cut policy above is
  unchanged: `SegmentBuffer` decides cuts on **video keyframes and video
  PTS only**, and audio frames never influence `elapsed`, never trigger a
  cut, and never satisfy the keyframe condition. Audio frames accumulate
  in a parallel buffer and, at the cut, whichever audio frames fall in the
  emitted segment's PTS span are carried in that segment's audio `traf`.
  An audio frame straddling the boundary belongs to the segment
  containing its `pts`. The consequence is accepted: audio track
  boundaries are not sample-exact against video track boundaries, so a
  segment's audio may lead or lag its video by up to one audio frame
  (~21 ms for 1024-sample AAC at 48 kHz, ~20 ms for Opus). Players
  resynchronize from `tfdt`; this is well inside lip-sync tolerance
  (D9).
- **A batch with no audio frames emits no audio `traf`** — a zero-sample
  `trun` is structurally invalid, and a missing fragment resynchronizes
  from the next `tfdt`. A **camera with no audio produces exactly today's
  output** — one video `trak`, one `traf`, byte-identical to the
  audio-free format (regression-pinned by the golden byte-identity test).
  The audio track is not synthesized, not silent-padded, and not declared
  empty.
- Audio *content* analysis — sound-event classification for alarms,
  glass-break, and speech — is not the recorder's business. It consumes
  the same audio frames on a separate tee and lives in
  [audio events](../cv/audio.md); the PCM utilities it needs are in
  `falcon-cv/src/pcm.rs`.

`ConcatSegmentMuxer` is demoted to a **test fixture**: init = VPS+SPS+PPS
concatenated, media = payload concatenation. It declares an honest content
type (`application/octet-stream`) and is never wired into production.

## Decisions

- **D1 — Row before event.** `SegmentRepo::insert` completes before
  `SegmentWritten` is published, so any consumer reacting to the event can
  read the row (architecture D4). Storage `put` precedes both, so a row
  never points at missing bytes; a crash between steps leaves orphaned
  bytes, never a dangling row (see [retention.md](retention.md) and
  [../db/schema.md](../db/schema.md) for tolerance of the converse).
- **D2 — Segment timing from PTS, not wall clock.** `elapsed` is
  `frame.pts − first_pts` (`recorder.rs:428-433`), so segment durations
  reflect media time and stay correct under ingest jitter, test clocks,
  and faster-than-realtime synthetic streams. Rejected: `received_at`
  deltas (jitter-coupled, breaks deterministic tests).
- **D3 — In-process fMP4 muxing; ffmpeg rejected.** Frames already arrive
  as whole access units, and fragmenting into fMP4 is pure byte-shuffling
  (avcC + moof bookkeeping) — no decode/encode is needed. In-process
  muxing means no external binary in the image, no per-camera subprocess
  supervision, and no pipe-buffering failure modes. Rejected alternative:
  shelling out to `ffmpeg`.
- **D4 — Cut before the keyframe, re-seed with it.** Every non-hard-cut
  segment begins with a keyframe, which is what makes
  `#EXT-X-INDEPENDENT-SEGMENTS` in [hls.md](hls.md) honest and lets
  players start decoding at any segment boundary.
- **D5 — Motion gate failures are recording failures.** `decide` returns
  `Result`, and an error propagates out of the frame loop (`recorder.rs:221`)
  ending the recording as `Failed`; the supervisor restarts. A gate must
  not silently fail open or closed.
- **D7 — Parameter change rolls the recording, not the muxer state.** The
  alternative — re-emitting an init segment *inside* one recording — would
  break the migration-0004 model (one `init_storage_key` per recording
  row) and every consumer that resolves init from the recording
  ([hls.md](hls.md), GraphQL). Rolling over reuses the existing,
  already-correct reconnect path end-to-end: recording rows, init
  resolution, HLS switching. Byte-exact comparison (never
  presence-triggered) makes the common camera behavior of re-sending
  identical SPS/PPS on every IDR a no-op.
- **D6 — No transcoding, no hardware video codecs — a permanent non-goal,
  not a phase.** Falcon records exactly the bitstream the camera produced
  (D3 covers the in-process remux). Transcoding is the single largest
  source of 24/7 fragility in NVR software — GPU driver matrices
  (NVENC/Quick Sync/VAAPI), codec licensing, quality loss, unbounded CPU —
  and it is unnecessary: multi-bitrate is the camera substream's job, and
  every target client decodes H.264 natively. Consequences: hardware
  encode/decode integration is out of scope (adr/0013), and codec support grows by *passthrough* only — H.265 remux
  ([#3](https://github.com/justin13888/Falcon/issues/3)) shipped exactly
  that way (S61).
  Rejected: transcode-to-proxy-stream pipelines (Frigate-style ffmpeg
  fan-out) and GPU-accelerated re-encode.

  > **D6 is not reopened by anything in this document.** H.265 support is
  > `hvcC` construction plus a start-code-to-length-prefix rewrite — byte
  > shuffling over an unmodified elementary stream, exactly as D3
  > describes for H.264. Audio support is `mp4a`/`Opus`/`ulaw` sample
  > entries over unmodified coded audio frames. `LumaDeltaGate` *decodes*
  > keyframes, and CV decodes keyframes, but decoding for analysis is not
  > transcoding: no decoded pixel is ever re-encoded, and no decoded
  > output reaches storage or a player. Falcon has no encoder, in software
  > or in hardware, and will not acquire one.

- **D8 — The motion gate rides the CV keyframe decode; it never decodes
  its own.** `LumaDeltaGate` consumes the `DynamicImage` the CV pipeline
  already produced from the keyframe tee, which makes motion gating
  effectively free where CV is enabled and bounds its cost at one
  downscale + one 57 600-sample diff where CV is not. The consequence is
  accepted deliberately: motion decisions have **keyframe granularity**,
  not frame granularity. That is not a limitation in practice — the
  recorder cuts on keyframes anyway (D4), so a finer verdict could not
  produce a finer segment. Rejected: decoding every frame (orders of
  magnitude more CPU for a decision that cannot be acted on at that
  resolution); motion vectors extracted from the compressed bitstream
  (encoder-specific, absent or unreliable on many cameras, and a
  bitstream parser far more fragile than a luma diff); and per-camera
  background-subtraction models (MOG2-style — more tuning surface, worse
  behavior on the IR-cut transitions this gate must survive).
- **D9 — Video keyframes remain the sole cut authority; audio is
  carried, not consulted.** Segment boundaries are decided by video PTS
  and video keyframes only. Letting audio influence cuts would mean either
  cutting on audio-frame boundaries (breaking `INDEPENDENT-SEGMENTS` and
  D4) or seeking a common boundary (which does not generally exist, since
  audio and video frame rates are unrelated). The accepted cost is
  sub-frame audio/video boundary skew per segment, resolved by players
  from `tfdt`. Rejected: resampling audio to align frame boundaries with
  video (transcoding, forbidden by D6) and a separate audio-only segment
  timeline (a second playlist, a second retention policy, and a
  synchronization problem moved rather than solved).
- **D10 — `hvc1`, not `hev1`, and parameter sets only in `hvcC`.** The
  H.265 sample entry is `hvc1` with `array_completeness = 1` and VPS/SPS/PPS
  stripped from `mdat`. `hev1` (in-band parameter sets permitted) is
  broadly rejected by Safari for fMP4 HLS, and Falcon's recording model
  already guarantees a stable configuration per recording — a *changed*
  configuration rolls the recording (D7) rather than appearing in-band —
  so the stricter box is the honest one. Rejected: `hev1` with in-band
  sets (worse client support, and it would let a silent mid-stream
  parameter change produce a segment that disagrees with its own init).
- **D11 — The motion gate fails open when analysis starves; a gated
  camera always records.** Recording is the product's core promise, and a
  motion-mode camera whose `LumaDeltaGate` never receives a
  decoded-keyframe verdict — an un-analyzable codec on the selected
  decode backend ([../cv/pipeline.md](../cv/pipeline.md) D7), a
  crash-looping decoder, a dead CV feed — used to hold `Idle` forever and
  silently produce **zero footage**: the exact fail-silent mode the
  project's philosophy names as the worst one. The gate now latches
  permanently open (the "Fail-open starvation latch" above): immediately
  when the frame's codec is outside the wiring-supplied
  `AnalysisCapability`, else after `STARVATION_FAIL_OPEN_KEYFRAMES = 10`
  keyframes decided before their analysis with no verdict ever — long
  enough (seconds of stream at realistic GOPs) that a slow-starting CV
  feed never trips it, short enough that pre-latch skipped footage is
  negligible. **Fail-open beats fail-silent for a surveillance
  recorder**: the failure cost of recording continuously is disk; the
  failure cost of never recording is the recording that was the point.
  The latch is loud — one WARN naming camera, codec/cause, backend, and
  consequence ("motion gating disabled; recording continuously"), one
  `falcon_motion_gate_fail_open_total{camera, reason}` increment, and the
  scheduler's `cv:camera:{id}` degrade — and one-way per gate instance
  (a rebuild/restart re-evaluates; a flapping latch would be worse than a
  sticky one). Rejected: failing the recording (D5 governs gate *errors*;
  starvation is the absence of input, and killing the recording converts
  no-footage into a supervisor flap with the same no footage); silently
  holding `Idle` (the defect); forcing `AlwaysRecord` at wiring time only
  (the codec is unknown until connect, and a wiring-only check misses
  every non-codec starvation cause).

## Assumptions

- **A1** — Ingest PTS is monotone within one `run`
  ([ingest.md](ingest.md) A2); `saturating_sub` merely prevents panics on
  violation.
- **A2** — One `Recorder::run` per connection attempt is acceptable
  recording granularity: reconnects produce new recording rows and new
  init segments.
- **A3** — Segment batches are small enough (~2 s of video) to buffer
  wholly in memory before muxing (`SegmentBuffer` pre-allocates 120
  frames, `recorder.rs:414`).
- **A4** — **Audio is in scope for the recorder.** A camera's audio is
  recorded alongside its video as a second fMP4 track, passthrough only,
  and audio frames arrive on the same `FrameStream` as video
  ([ingest.md](ingest.md) A6). The recorder assumes audio is optional and
  possibly absent for the whole lifetime of a camera, and that its
  presence changes nothing about segment timing (D9).
- **A5** — Audio frames arrive interleaved with video on one
  `FrameStream`, and an audio frame's `pts` shares the video stream's
  origin, so "the audio frames belonging to this segment" is decidable by
  PTS comparison alone without a second clock or a correlation step.
- **A6** — A decoded keyframe is available to the motion gate whenever
  a `motion` mode, at a rate at least equal to the recorder's
  keyframe rate (less broadcast-ring loss, which the gate tolerates and
  which is counted and health-signalled,
  [keyframes.md](keyframes.md)). CV sampling
  ([../cv/pipeline.md](../cv/pipeline.md) `sample_interval`) can never
  starve the gate: the scheduler decodes **before** it samples, so the
  throttle gates inference only, and the gate is fed from the pre-throttle
  decode of every delivered keyframe. A motion-mode camera is
  therefore always teed, and the scheduler runs (as the decode pump, with
  the inert stub detector) even when detection and face recognition are
  both disabled ([../server/wiring.md](../server/wiring.md)). When this
  assumption breaks anyway — the backend cannot decode the camera's codec
  at all, the decoder crash-loops, the feed dies — the fail-open latch
  (D11) is the guard: the gate records continuously instead of never.

## Current deviations

None.
