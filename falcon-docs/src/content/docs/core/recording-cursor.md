---
title: "Recording cursors"
status: draft
---

**Owns:** `falcon-core/src/recording_cursor.rs`
**Related:** [architecture](../architecture.md) (dataflows and D4), [cv/pipeline](../cv/pipeline.md) (the reader), [stream/recording](../stream/recording.md) (the writer), [db/schema](../db/schema.md) (the columns this fills)

## Purpose

Detection, face and audio events are produced by the analysis path, which is
deliberately decoupled from recording. That decoupling had a cost nobody had
paid down: an analyzer had no way to name the footage a keyframe came from,
so every event was written with `recording_id = NULL, segment_id = NULL` and
the GraphQL fields exposing them could never be anything else. An operator
could see that a person was detected and could not get to the video.

This component is the minimal, one-way edge that closes that gap: the
recorder publishes where it is, the analyzers read it.

## Design

`RecordingPosition { recording_id, segment_id }` is where a camera's
recording currently is. `RecordingCursors` is a per-camera map of them,
shared by cloning; the composition root builds exactly one
(`falcon-server/src/wiring.rs`) and hands clones to both sides.

| Operation | Caller | Meaning |
|---|---|---|
| `open(camera, recording, segment)` | recorder | a recording started or rolled over; `segment` is the first segment's pre-allocated id |
| `advance(camera, recording, next)` | recorder | returns the id of the segment just cut and publishes `next` as the one now accumulating |
| `get(camera)` | analyzers | the position to stamp on an event, or `None` |
| `close(camera)` | recorder | the recording ended; stop reporting |

Storage is a `HashMap` behind a `parking_lot::RwLock`. The critical section
is a lookup and a copy; reads happen once per *emitted event*, not per frame.

### Why the segment id is allocated early

A keyframe is analyzed while the segment containing it is still buffering —
its row does not exist yet and will not until the cut. So the recorder
allocates each segment's `SegmentId` when the segment **starts
accumulating**, publishes it here, and later writes the row under that same
id. The analyzer therefore names the segment that will contain the frame.

`advance` returns the *finished* id and publishes the *next* one in a single
critical section, so a reader between two cuts always observes the segment
that is accumulating, never the one just finalized.

## Decisions

- **D1 — The edge is read-only and non-blocking.** Nothing an analyzer does
  can influence recording, and neither side can stall the other: no channel,
  no await, no shared lock held across I/O. This is what keeps
  [architecture](../architecture.md) D4's "recording never waits for
  analysis" true while adding an edge between the two dataflows. Rejected:
  passing the position through the keyframe notice (it would have to be
  sampled at tee time rather than at emit time, and the tee is on the
  recording path); querying the database at emit time (the row for the
  in-progress segment does not exist yet, so the newest events — the ones
  that matter — would be exactly the unlinked ones).
- **D2 — Absence is always a legal answer.** A camera that is not recording,
  a camera whose recording just ended, or a process with no cursors wired
  yields `None`, and the event is written unlinked exactly as before.
  Linkage is an enrichment, never a precondition, so no analysis path can
  fail because a recording path did. Rejected: blocking or retrying until a
  position exists.
- **D3 — Opt-in at the construction site.** `Recorder::with_cursors`,
  `DetectionScheduler::with_recording_cursors`,
  `AudioAnalyzer::with_recording_cursors` — builder methods rather than
  constructor arguments. Every existing caller, tests included, stays
  correct without them, which is the property that makes this an enrichment
  rather than a coupling.
- **D4 — A published segment id is a hint, not a guarantee.** It names a row
  that does not exist yet and might never: the process can die, or a cut can
  be discarded. Consumers resolve it and tolerate absence. This is why the
  columns carry no foreign keys ([db/schema](../db/schema.md)) — the same
  two-plane reasoning that already governs metadata and bytes, and the
  reason retention can delete a segment while the events naming it remain.

## Assumptions

- **A1** — One recorder writes a given camera at a time, so a camera's
  position has a single writer. Concurrent recorders for one camera would
  interleave positions; the supervisor model makes that impossible.
- **A2** — Reads are rare relative to frames — once per emitted event, after
  debounce — so an uncontended `RwLock` is the right shape and no
  lock-free structure is warranted.

## Current deviations

None.
