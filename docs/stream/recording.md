# Recorder, motion gating, and muxing

**Owns:** `falcon-stream/src/recorder.rs`, `falcon-stream/src/motion.rs`, `falcon-stream/src/muxer.rs`
**Related:** [ingest.md](ingest.md) (frame contract), [supervision.md](supervision.md) (drives `Recorder::run`), [hls.md](hls.md) (consumes segments), [../storage/interface.md](../storage/interface.md) (key scheme, `put`), [../db/repositories.md](../db/repositories.md) (`SegmentRepo`, `RecordingRepo`), [../core/event-bus.md](../core/event-bus.md) (`SegmentWritten`), [../server/wiring.md](../server/wiring.md)

## Purpose

The recorder consumes one camera's frame stream, slices it into
keyframe-aligned segments, gates them on motion, muxes them to fMP4,
uploads them through the `Storage` layer (which encrypts and fans out),
persists a `Segment` row, and announces each segment on the event bus.
This is the durable half of dataflow 1 in
[../architecture.md](../architecture.md).

## Design

### Recorder lifecycle

`Recorder::run(params, frames, cancel)` (`falcon-stream/src/recorder.rs:99-177`)
executes one *recording* — one supervisor connection attempt maps to one
recording row:

1. `RecordingRepo::start(camera_id, now)` creates the row and yields the
   `RecordingId` (`recorder.rs:107-113`).
2. `muxer.init_segment(&params)` is built and, if non-empty, uploaded to
   `{key_prefix}/recording-{rid}/init.m4s` (`recorder.rs:115-118, 179-195`).
3. **Frame loop** — a `tokio::select!` with `biased;` polling
   cancellation *first* so shutdown wins over a busy stream
   (`recorder.rs:123-155`). Per frame:
   - non-video frames are ignored (`recorder.rs:140, 267-269`);
   - the motion gate is consulted; `Skip` drops the frame and increments
     `falcon_recorder_frames_skipped` (`recorder.rs:141-144`);
   - recorded frames increment `falcon_recorder_frames_recorded` and are
     pushed into the `SegmentBuffer`; a returned cut is emitted with the
     next sequence number (`recorder.rs:146-151`).
   Stream end breaks `Ok`; a stream error breaks `Err`.
4. **Final flush** — whatever the buffer holds is emitted as a last
   segment; flush failure only warns (`recorder.rs:158-167`).
5. `RecordingRepo::end(rid, now, status)` with `Completed` on clean
   exit/cancellation, `Failed` on stream error (`recorder.rs:169-175`).

### Cut policy (pinned)

`SegmentBuffer::push` (`recorder.rs:302-364`) decides cuts. **Elapsed time
is PTS delta, not wall clock**: `elapsed = frame.pts − first_pts`
(`recorder.rs:310-314`; D2).

- **Keyframe cut:** once `elapsed >= target_segment_duration` *and* the
  incoming frame is a keyframe, cut **before** that keyframe: the buffered
  frames become the segment, and the buffer is re-seeded with the keyframe
  so the next segment starts on it (`recorder.rs:316-338`).
- **Hard cut:** if `elapsed >= max_segment_duration`, cut anyway (segment
  will not start on a keyframe) and log a `warn!`
  (`recorder.rs:340-360`). Safety net against streams that stop producing
  keyframes.

`RecorderConfig` (`recorder.rs:27-49`):

| Field | Default (`defaults_for_camera`) |
|---|---|
| `target_segment_duration` | 2 s (`recorder.rs:45`) — wiring overrides with `cameras.*.segment_duration_seconds` (`falcon-server/src/wiring.rs:128-132`) |
| `max_segment_duration` | 8 s (`recorder.rs:46`) |
| `key_prefix` | `cameras/{camera_id}/segments` (`recorder.rs:47`) |

### Segment emission ordering (pinned)

`emit_segment` (`recorder.rs:197-264`) performs, strictly in order:

1. `muxer.build_segment(params, frames, duration)`;
2. `storage.put` at `{key_prefix}/recording-{rid}/seg-{seq:08}.m4s`
   (`recorder.rs:210-220`) — the key scheme is owned by
   [../storage/interface.md](../storage/interface.md); recording
   `falcon_recorder_segment_upload_seconds` (histogram, label `muxer`);
3. `SegmentRepo::insert` of the `Segment` row (sequence, `started_at`,
   `duration_seconds`, `size_bytes`, `storage_key`, `content_type`,
   `is_keyframe_aligned`) (`recorder.rs:226-238`);
4. publish `EventPayload::SegmentWritten` on the bus (`recorder.rs:240-251`)
   and increment `falcon_recorder_segments_total` (label `camera`).

**Bytes → row → event** is a decision (D1), not an accident.

Metrics catalog entries: `falcon_recorder_frames_skipped`,
`falcon_recorder_frames_recorded` (`recorder.rs:142, 146`),
`falcon_recorder_segment_upload_seconds` (`recorder.rs:222-224`),
`falcon_recorder_segments_total` (`recorder.rs:253-255`) — see
[../core/observability.md](../core/observability.md).

### Motion gating

`MotionGate` (`falcon-stream/src/motion.rs:23-29`): `decide(&MediaFrame) ->
MotionDecision::{Record, Skip}` plus a stable `name()`. Implementations:

- `AlwaysRecord` (`motion.rs:32-43`) — the neutral gate, `name =
  "always_record"`.
- `PayloadDeltaGate::new(delta_bytes)` (`motion.rs:54-84`) — records a
  frame iff `|len − prev_len| >= delta_bytes`; `name = "payload_delta"`.
  Explicitly a stand-in (`motion.rs:47-53`): it approximates "something
  changed" only because keyframes/inter-frames differ in size.

**Target for now:** the config key `cameras.*.motion_gating`
(`falcon-core/src/config.rs:414-415`) must select the gate in wiring —
`true` → `PayloadDeltaGate`, `false` → `AlwaysRecord` — so the key is not
dead (V2). The *real* gate (SSIM or luma delta on downscaled decoded
keyframes) is future work beyond this design generation, explicitly not
pinned here.

### fMP4 muxing — `SegmentMuxer` and `Mp4SegmentMuxer` (target)

The trait (`falcon-stream/src/muxer.rs:23-46`): `init_segment(&params)`,
`build_segment(&params, &frames, duration)`, `content_type()`, `name()`.
The recorder uses one muxer's `content_type()` for both init and media
uploads.

`Mp4SegmentMuxer` is the production implementation, producing valid
ISO-BMFF from the Annex-B access units — **no transcoding, no external
process** (D3):

- **Init segment** = `ftyp` + `moov`. The `moov` carries one video
  `trak` whose `avc1` sample entry embeds an `avcC`
  (AVCDecoderConfigurationRecord) built from `StreamParameters.sps`/`pps`
  (start codes stripped); track width/height from the SPS. `mvex`/`trex`
  declares the track fragmented. Timescale is **90000** ticks/s.
- **Media segment** = optional `styp` + `moof` + `mdat`.
  - `mfhd.sequence_number` = recorder segment `sequence + 1` (mfhd is
    1-based; the recorder's sequence starts at 0).
  - `tfdt.baseMediaDecodeTime` = first frame's `dts` in 90 kHz ticks,
    relative to the recording's first frame — derived from PTS/DTS the
    ingest already provides, never from wall clock.
  - `trun` per-sample: duration from successive DTS deltas (last sample
    reuses the previous delta), size, composition offset `pts − dts`,
    and sample flags marking keyframes as sync samples.
  - `mdat`: each access unit repackaged **Annex-B → AVCC** — every
    `0x00000001`-prefixed NAL becomes a 4-byte big-endian
    length-prefixed NAL.
- `content_type()` = `"video/mp4"`, `name()` = `"fmp4"`.

`ConcatSegmentMuxer` (`muxer.rs:52-102`) is demoted to a **test fixture**:
init = VPS+SPS+PPS concatenated, media = payload concatenation. It must
declare an honest content type (`application/octet-stream`), not
`video/iso.segment` (V1).

## Decisions

- **D1 — Row before event.** `SegmentRepo::insert` completes before
  `SegmentWritten` is published, so any consumer reacting to the event can
  read the row (architecture D4). Storage `put` precedes both, so a row
  never points at missing bytes; a crash between steps leaves orphaned
  bytes, never a dangling row (see [retention.md](retention.md) and
  [../db/schema.md](../db/schema.md) for tolerance of the converse).
- **D2 — Segment timing from PTS, not wall clock.** `elapsed` is
  `frame.pts − first_pts` (`recorder.rs:310-314`), so segment durations
  reflect media time and stay correct under ingest jitter, test clocks,
  and faster-than-realtime synthetic streams. Rejected: `received_at`
  deltas (jitter-coupled, breaks deterministic tests).
- **D3 — In-process fMP4 muxing; ffmpeg rejected.** Frames already arrive
  as whole access units, and fragmenting into fMP4 is pure byte-shuffling
  (avcC + moof bookkeeping) — no decode/encode is needed. In-process
  muxing means no external binary in the image, no per-camera subprocess
  supervision, and no pipe-buffering failure modes. Rejected alternative:
  shelling out to `ffmpeg` (the old plan still described in
  `muxer.rs:9-12` — superseded by this document, V1).
- **D4 — Cut before the keyframe, re-seed with it.** Every non-hard-cut
  segment begins with a keyframe, which is what makes
  `#EXT-X-INDEPENDENT-SEGMENTS` in [hls.md](hls.md) honest and lets
  players start decoding at any segment boundary.
- **D5 — Motion gate failures are recording failures.** `decide` returns
  `Result`, and an error propagates out of the frame loop (`recorder.rs:141`)
  ending the recording as `Failed`; the supervisor restarts. A gate must
  not silently fail open or closed.

## Assumptions

- **A1** — Ingest PTS is monotone within one `run`
  ([ingest.md](ingest.md) A2); `saturating_sub` merely prevents panics on
  violation.
- **A2** — One `Recorder::run` per connection attempt is acceptable
  recording granularity: reconnects produce new recording rows and new
  init segments.
- **A3** — Segment batches are small enough (~2 s of video) to buffer
  wholly in memory before muxing (`SegmentBuffer` pre-allocates 120
  frames, `recorder.rs:295`).
- **A4** — Audio is out of scope for the recorder: non-video frames are
  dropped (`recorder.rs:140`), even though `MediaFrame` can carry audio.

## Current deviations

- **V1** — No fMP4 muxer exists. `ConcatSegmentMuxer` — byte
  concatenation, not a valid container (`muxer.rs:48-53`) — is wired into
  production (`falcon-server/src/wiring.rs:125`) and falsely claims
  content type `video/iso.segment` (`muxer.rs:95-97`), which the recorder
  persists into every segment row. The module doc still promises an
  ffmpeg-backed muxer (`muxer.rs:9-12`), contradicting D3. This is
  architecture V2's recording half.
- **V2** — `cameras.*.motion_gating` is dead config: wiring hardwires
  `AlwaysRecord` for every camera (`falcon-server/src/wiring.rs:126`) and
  never reads the flag; `PayloadDeltaGate` has no production call site.
- **V3** — `RecorderConfig.target_segment_duration`'s doc-comment says
  "after this much wall-clock has elapsed" (`recorder.rs:30-32`); the
  implementation measures PTS delta per D2. The comment is wrong, not the
  code.
