---
title: "HLS assembler and routes"
status: draft
---

**Owns:** `falcon-stream/src/hls.rs`
**Related:** [recording.md](recording.md) (produces segments), [../core/event-bus.md](../core/event-bus.md) (`SegmentWritten`), [../db/schema.md](../db/schema.md) (segment/recording rows, migration 0004), [../storage/interface.md](../storage/interface.md) (byte fetch), [../api/http.md](../api/http.md) (router merge), [../server/wiring.md](../server/wiring.md)

## Purpose

Serve each camera's live stream over plain HLS by maintaining an
in-memory rolling window of the newest segments per camera, rendered as
an m3u8 playlist whose media URLs are fetched straight from object
storage. The assembler is a pure consumer of `SegmentWritten` events plus
the segments table — it holds no coupling to the recorder.

## Design

### Routes

`HlsRegistry::router()` mounts (`falcon-stream/src/hls.rs:466-476`):

| Route | Handler returns | Content-Type | Cache-Control |
|---|---|---|---|
| `GET /streams/{camera_id}/master.m3u8` | master playlist | `application/vnd.apple.mpegurl` | `no-cache` (`hls.rs:490-491`) |
| `GET /streams/{camera_id}/playlist.m3u8[?_HLS_msn=<n>[&_HLS_part=<n>]]` | live media playlist; blocks until that part exists | `application/vnd.apple.mpegurl` | `no-cache` (`hls.rs:508-509`) |
| `GET /streams/{camera_id}/vod.m3u8?start=<RFC3339>&end=<RFC3339>` | time-range VOD playlist | `application/vnd.apple.mpegurl` | `max-age=60` |
| `GET /streams/{camera_id}/init.m4s[?rec=<recording_id>]` | init segment bytes | `video/mp4` | `max-age=86400` (`hls.rs:546-547`) |
| `GET /streams/{camera_id}/segments/{filename}?rec=<recording_id>` | segment bytes | `video/iso.segment` | `max-age=3600` (`hls.rs:592-593`) |
| `GET /streams/{camera_id}/parts/{filename}?rec=<recording_id>` | partial-segment bytes from the live buffer | `video/iso.segment` | `no-cache` |

axum 0.8 disallows a literal suffix after a path parameter, so the
segment route captures `{filename}` and the handler parses the
`<sequence>.m4s` shape itself, 404ing anything else
(`hls.rs:462-465, 576-580`). The `rec` query parameter is **required**
on the segment route: sequences restart at 0 per recording, so a bare
sequence does not name a segment (D8) — a request without `rec`, with an
unparseable `rec`, or naming a `(recording, sequence)` pair that does not
resolve is a 404. Unknown camera → 404; storage/DB failure → 500.

### Partial segments (LL-HLS)

Low-latency serving is per camera and off unless `cameras.*.llhls = true`
(D1). Everything in this section describes a camera that opted in; one that
did not serves the plain version-6 playlist unchanged, advertises no parts,
and refuses blocking-reload directives with a 400.

On an opted-in camera the recorder cuts each segment into parts of about
`part_duration` ([recording.md](recording.md) "Media segment") and publishes
each one to
this camera's assembler as it is muxed, through the `LivePartSink` trait.
Parts are held in a bounded in-memory buffer — the newest
`PART_RETAIN_SEGMENTS` = 3 segments' worth, which is what a player rewinding
to `PART-HOLD-BACK` reaches for — and are **never written to object
storage**. A part that has aged out is a 404 from the parts route, not a
fetch from storage: the segment carrying the same bytes is already in the
playlist for a client that far behind.

Pinned playlist additions, in emission order:

```
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=<3 × PART-TARGET>
#EXT-X-PART-INF:PART-TARGET=<part_duration>
```

then, interleaved with the window's segments:

```
#EXT-X-PART:DURATION=<d>,URI="parts/<sequence>.<index>.m4s?rec=<recording_id>"[,INDEPENDENT=YES]
```

Every `EXT-X-PART:DURATION` is **≤ the `PART-TARGET` the same playlist
advertises**, which RFC 8216bis §4.4.4.9 requires, and consecutive parts
**tile** their segment — their durations sum to its `EXTINF`, which is how an
LL-HLS player locates the live edge.

Two mechanisms, because one cannot do it alone. The recorder cuts one frame
*early*: a part's span runs to where the next part begins, so ending it once
the span has already reached the target overshoots by a frame interval —
invisible where the interval divides `part_duration` (20, 25, 30 fps against
the 0.5 s default), a violation where it does not (15 fps → 0.533). The
prediction uses the widest interval seen so far in the recording, since a
per-part estimate restarts at zero exactly when a cut is imminent.

But the recorder cannot always reach the target: a camera slower than
`part_duration` cannot cut a part shorter than one frame. So the assembler
advertises `PART-TARGET = max(configured, widest part in the buffer it is
rendering)`, uncapped. It is taken over that same snapshot rather than a
running high-water mark, so it follows the buffer back down;
latching the widest part ever seen let one anomaly pin `PART-TARGET` — and
`PART-HOLD-BACK`, three times it — for the assembler's whole life, telling
players to start minutes behind live and putting every ordinary part under
the spec's 85% floor. Clamping it to `TARGETDURATION` is *not* the answer and
was tried: it renders a `PART-TARGET` below an `EXT-X-PART` on show, breaking
the one invariant the mechanism exists for. Conformance is kept by widening the promise, never by
clamping media out of a part: clamping held the ceiling but dropped the time
between the clamped frame and the next, and parts then stopped tiling.

A **discontinuity** closes the whole **segment**, not just the open part.
There is no media in a hole, so nothing may be billed for it — and a segment
whose `EXTINF` spanned one could not be tiled by parts that excluded it, nor
reconciled with `TARGETDURATION`. Closing there is what
`EXT-X-DISCONTINUITY` is for. The segment ends one typical interval after its
last frame, so the closing part is never zero-length.

Closing the segment does mean a gated camera writes a segment per motion
burst rather than per target interval. That is bounded, not a storm: both
gates hold recording open for `motion_cooldown_seconds` (default 10 s) after
motion stops, so holes are at least a cooldown apart and segments stay near
their target. A camera whose bursts are shorter than its segment target will
write proportionally more, smaller objects.

A hole counts as a discontinuity only when it exceeds both a whole part and
**three times the widest interval seen**, and that yardstick is never updated
from the hole itself. Measuring against the part target alone made a 1 fps
camera on a 0.5 s target treat every frame as a hole; folding the hole's own
length into the estimate made every later frame its own part *and* blinded
the detector to the next, larger hole.

`INDEPENDENT=YES` is emitted only for a part that begins with a keyframe.
Because segments are cut on keyframe boundaries, that is exactly part 0 of a
keyframe-aligned segment; claiming it for any other part would tell a player
it can start decoding where it cannot.

Parts of the segment *still being recorded* are emitted after the last
complete segment's `EXTINF` — that segment has no `EXTINF` yet, and its
parts being fetchable before it does is the entire latency win — followed by
a hint for the part being muxed right now:

```
#EXT-X-PRELOAD-HINT:TYPE=PART,URI="parts/<sequence>.<next index>.m4s?rec=<recording_id>"
```

VOD playlists carry none of this: a completed range has no live edge, and
advertising parts for it would point at a buffer that no longer holds them.

### Blocking playlist reload

`GET playlist.m3u8?_HLS_msn=<n>&_HLS_part=<n>` holds the request until that
part has been published, then renders the playlist. `_HLS_msn` is a media
sequence number in the `EXT-X-MEDIA-SEQUENCE` space; a part of the segment
currently being recorded belongs to `media_sequence_base + entries.len()`,
which is the number a player at the live edge asks for next.

- A request for a position **already past** returns immediately. That is
  what lets a client that fell behind catch up instead of parking.
- `_HLS_part` without `_HLS_msn` is a part index with no segment to index
  into, and RFC 8216bis §6.2.5.2 requires **400 Bad Request** for it.
- `_HLS_msn` beyond the last segment plus two, **and `_HLS_part` beyond the
  parts a segment can hold** (sized from `max_segment_duration`, since a
  segment that misses its keyframe runs past its target and holds
  proportionally more), are each refused with **400**. Both bounds are
  load-bearing rather than pedantic: `/streams/*` is unauthenticated by
  design ([../operations/reverse-proxy.md]), so any directive left unbounded
  lets a client park a connection for the whole cap by naming a position that
  will never arrive. Bounding only the sequence number leaves the same attack
  one query parameter away, since an in-window `_HLS_msn` with an absurd
  `_HLS_part` is just as unreachable.
- A wait is capped at `BLOCKING_RELOAD_TIMEOUT` = 6 s, comfortably under
  three target durations and under any sane proxy read timeout. On expiry
  the answer is **503 Service Unavailable**, not a stale 200: a player handed
  a playlist without the part it asked for cannot tell "not yet" from
  "never", and 503 is the retry signal it is built for.
- A camera with `llhls` off never advertises `CAN-BLOCK-RELOAD`, so a
  directive aimed at one is answered 400 rather than held.

Blocking reload is a **long-poll**, which makes it the one route in Falcon
with a hard requirement of the reverse proxy in front of it: response
buffering must be off, or the proxy holds the playlist until it decides the
response is complete and hands back exactly the latency this removes
([../operations/reverse-proxy.md](../operations/reverse-proxy.md)).

### `HlsAssembler` and the window

One assembler per camera (`hls.rs:49-58`), holding `camera_id`,
`target_duration_seconds`, `window_size`, the `Storage`, the
`SegmentRepo`, and an `ArcSwap<WindowState>` (lock-free snapshot swap).
Wiring constructs it with `target_duration_seconds =
ceil(cameras.*.segment_duration_seconds)` and **window size 12**
(`falcon-server/src/wiring.rs:501-508`).

Each `WindowEntry` carries its own `recording_id`, `sequence`,
`duration_seconds`, and `storage_key`. Because segment sequences **restart
at 0 per recording** (recorder rollover, [recording.md](recording.md)), the
window is sorted by `(recording_id, sequence)` — recording ids are UUIDv7
and therefore time-sortable, so this is chronological order and keeps each
recording's segments contiguous (sorting by sequence alone would interleave
recordings after a switch). `WindowState` also carries a
`discontinuity_sequence: u64` and a `media_sequence_base: u64` — the count
of entries evicted from the front of the window since the window state was
created. Both only ever increase within a process (D8).

- **Bootstrap** (`hls.rs:135-172`): `SegmentRepo::list_recent_for_camera`
  fills the window, preserving each segment's `recording_id`; entries are
  sorted `(recording_id, sequence)`; the newest segment's `recording_id`
  becomes "current" and both `discontinuity_sequence` and
  `media_sequence_base` start at 0 (any recording boundaries in the window
  have not yet slid out, and nothing has been evicted yet). Idempotent.
- **`ingest_event`** (`hls.rs:175-219`): ignores other cameras; appends the
  entry (carrying the event's `recording_id`), sorts by
  `(recording_id, sequence)`, then truncates from the front to
  `window_size`; the event's `recording_id` becomes current. Every entry
  truncated away increments `media_sequence_base`, and every
  recording-switch boundary that slides out of the front (a dropped entry
  whose `recording_id` differs from the entry that follows it) increments
  `discontinuity_sequence`. Fed by a per-camera task subscribed to the event
  bus (`falcon-server/src/wiring.rs:513-532`).

### Playlists (pinned formats)

Master (`hls.rs` `master_playlist`) — a single variant whose `CODECS` and
`BANDWIDTH` are **derived from the camera's actual stream**, not hardcoded:

```
#EXTM3U
#EXT-X-VERSION:6
#EXT-X-STREAM-INF:BANDWIDTH=<estimate>,CODECS="avc1.PPCCLL"
playlist.m3u8
```

The derivation reads the fMP4 **init segment** the recorder produced
(`init_bytes`), since that is the authoritative carrier of the stream's
decoder config and keeps the assembler a pure consumer of what is actually
served ([recording.md](recording.md)):

- **`CODECS`**, H.264 (`avc1` sample entry) = `avc1.PPCCLL`, where
  `PP`/`CC`/`LL` are the `AVCProfileIndication` / `profile_compatibility` /
  `AVCLevelIndication` bytes of the init segment's `avcC` (equivalently the
  SPS profile_idc / constraint-flags / level_idc), lowercase hex. A
  profile 66 / compat 0xc0 / level 31 stream yields `avc1.42c01f`.
- **`CODECS`**, H.265 (`hvc1` sample entry) = an
  `hvc1.` string built per ISO/IEC 14496-15 Annex E.3 from the init
  segment's `hvcC` ([recording.md](recording.md) D10), dot-separated in
  exactly this order:

  1. `general_profile_space` as `''`/`'A'`/`'B'`/`'C'` for 0/1/2/3,
     immediately followed by `general_profile_idc` in **decimal**;
  2. `general_profile_compatibility_flags` as **uppercase hex with
     leading zeros omitted**, written from the **bit-reversed** 32-bit
     value (Annex E.3 reverses the bit order relative to the bitstream);
  3. `'L'` when `general_tier_flag == 0`, `'H'` when 1, immediately
     followed by `general_level_idc` in **decimal** (which is 30 × the
     level number, so level 4.1 is `L123`);
  4. the six `general_constraint_indicator_flags` bytes, each as
     two-digit **uppercase hex**, dot-separated, with **trailing zero
     bytes omitted entirely** (the common case leaves exactly one byte;
     an all-intra x265 encode leaves two, e.g. `.9F.A8`).

  Hex fields are uppercase, matching the spec's examples and the pinned
  fallback constant below. (An earlier revision of this document said
  "lowercase" while its own examples were uppercase; uppercase is the
  resolution. RFC 6381 treats codec strings case-insensitively.)

  Main profile, main tier, level 3.1, `progressive_source` set therefore
  yields **`hvc1.1.6.L93.B0`**; Main 10, level 5.1 yields
  `hvc2`-free `hvc1.2.4.L153.B0`. The codec string must name `hvc1` and
  not `hev1` — the sample entry is `hvc1` and the two are not
  interchangeable to players.
- **`BANDWIDTH`** = a resolution-based estimate: `width × height × 2`
  (a lumped ~2 bits-per-pixel factor), floored at 500 kbit/s, using the
  sample-entry resolution. The factor is **not** halved for H.265 despite
  its better efficiency: `BANDWIDTH` must be an upper bound per RFC 8216
  §4.3.4.2, and cameras commonly run H.265 at H.264-like bitrates.

If no init segment is available yet (or a legacy non-fMP4 recording can't be
parsed), a conservative fallback variant is advertised at 2 Mbit/s, whose
codec string depends on what is known about the stream:
`avc1.42001f` (H.264 baseline, level 3.1) when the codec is H.264 or
unknown, and **`hvc1.1.6.L93.B0`** (HEVC Main, main tier, level 3.1,
`HEVC_FALLBACK_CODEC` in `hls.rs`) when the stream is *known* to be H.265
but no parsable `hvcC` is available. "Known" is decided from the init
segment itself — its sample entry is `hvc1` (`init_video_codec`,
`muxer.rs`) — never from camera config, keeping the assembler a pure
consumer of the served bytes; the muxer's unparsable-SPS placeholder (a
zeroed profile_tier_level in the `hvcC`) is rejected by
`hevc_codec_string` precisely so this fallback engages instead of the lie
`hvc1.0.0.L0`. Unknown never falls back to an HEVC string — advertising
HEVC to a client that cannot decode it is worse than advertising H.264 to
one that can.
`codec_info_from_init` / `avc_codec_string` / `hevc_codec_string` /
`init_video_codec` (`falcon-stream/src/muxer.rs`, HEVC specifics in
`muxer/hevc.rs`) implement the rules (`codec_info_from_params`, the
pre-init params-side derivation, is demoted to a test-only cross-check —
no production path derives codec info without an init segment);
`codec_info_from_init` dispatches on the sample entry's four-character
code (`avc1` vs `hvc1`), so the assembler stays a pure consumer of the
bytes actually served and never needs the camera config to know the codec.

Media (`hls.rs` `media_playlist`), in exact order. The rows marked *(llhls)*
are emitted only for a camera with `cameras.*.llhls` on (D1); with it off the
playlist is exactly what it was before LL-HLS existed:

```
#EXTM3U
#EXT-X-VERSION:6
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-TARGETDURATION:<target_duration_seconds, min 1>
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=<3 × PART-TARGET>   (llhls)
#EXT-X-PART-INF:PART-TARGET=<max(configured, widest part rendered)>           (llhls)
#EXT-X-MEDIA-SEQUENCE:<media_sequence_base>
#EXT-X-DISCONTINUITY-SEQUENCE:<discontinuity_sequence>
#EXT-X-MAP:URI="init.m4s"            (first recording group)
#EXT-X-PART:DURATION=<%.3f>,URI="parts/<seq>.<index>.m4s?rec=<id>"[,INDEPENDENT=YES]  (llhls)
…                                    (the parts of the segment below, in order)
#EXTINF:<duration %.3f>,
segments/<sequence>.m4s?rec=<recording_id>
…
#EXT-X-DISCONTINUITY                 (at every recording switch)
#EXT-X-MAP:URI="init.m4s?rec=<id>"   (new group's init)
#EXTINF:<duration %.3f>,
segments/<sequence>.m4s?rec=<recording_id>
…
#EXT-X-PART:…                        (the open segment's parts, no EXTINF yet) (llhls)
#EXT-X-PRELOAD-HINT:TYPE=PART,URI="parts/<seq>.<next index>.m4s?rec=<id>"      (llhls)
```

The trailing `EXT-X-PART` run and its hint are the segment being muxed right
now, chosen by the segment the newest buffered part belongs to — not by
whatever the live window does not yet cover, which disagrees whenever the
`SegmentWritten` event is late or dropped.

**Every media-segment URI carries its recording** as
`segments/<sequence>.m4s?rec=<recording_id>` — matching the `init.m4s?rec=`
precedent. Segment sequences restart at 0 per recording, so a bare
`segments/<sequence>.m4s` is ambiguous the moment the window spans a
recording switch: the playlist would emit *duplicate* URIs whose bytes
belong to different recordings, and a player would decode one recording's
segments against the other's `#EXT-X-MAP` (D8).

**`#EXT-X-MEDIA-SEQUENCE` is a per-camera monotonic counter**: the number
of entries that have been evicted from the window since the playlist state
was created (`media_sequence_base`). Bootstrap seeds it at 0 and it only
ever increments, satisfying RFC 8216 §6.2.2 (the media sequence number of a
playlist MUST NOT decrease across reloads). Basing it on the first window
entry's per-recording sequence — the previous design — violated that rule:
sequences restart at 0 on a recording switch, so the tag *decreased* when
the window slid across a boundary. Accepted limitation: the counter is
process-local, so a server restart may reset it; players treat that as a
playlist reset and re-sync on the next full reload.

`#EXT-X-DISCONTINUITY-SEQUENCE` (RFC 8216) is placed **after**
`EXT-X-MEDIA-SEQUENCE` and **before** the first `EXT-X-MAP`; it reports how
many recording-switch discontinuities have already slid out of the window.
Its semantics are unchanged by (and consistent with) the eviction counter:
both are seeded at 0 on bootstrap and both only count what has left the
window — `media_sequence_base` counts every evicted entry,
`discontinuity_sequence` counts only the evicted recording-switch
boundaries.

**Discontinuity + per-recording init resolution.** Consecutive window
entries whose `recording_id` differs are separated by a
`#EXT-X-DISCONTINUITY` tag, and an `#EXT-X-MAP` is emitted before the first
segment and again immediately after each discontinuity. Each MAP resolves
the init segment of *its* recording — not one global `init.m4s`, which would
be wrong for older-recording segments still in the window after a switch.
The URI scheme:

- The **current** (newest) recording's MAP is the plain `URI="init.m4s"`, so
  bare `init.m4s` references in HA configs and players keep resolving to the
  live recording (no `?rec=` needed).
- **Older** recordings still in the window use `URI="init.m4s?rec=<id>"`.
  The `init.m4s` handler resolves the `rec` param to a recording row via
  `RecordingRepo::get`, reads its `init_storage_key` (unknown or unparseable
  id → 404; legacy NULL key → the `/seg-` fallback path below, keyed off a
  window entry of that recording); no `rec` param → the current recording.

**Single-recording invariant.** When the window contains exactly one
recording, the playlist matches the pre-discontinuity format except for the
added `#EXT-X-DISCONTINUITY-SEQUENCE:0` line and the `?rec=<recording_id>`
suffix every segment URI now carries (D8): that lone recording is the
current one, so its MAP is the plain `init.m4s` and no
`#EXT-X-DISCONTINUITY` is emitted.

No `#EXT-X-ENDLIST` on the **live** playlist — it is live-only (D1).
`INDEPENDENT-SEGMENTS` is honest because the recorder cuts on keyframes
([recording.md](recording.md) D4).

### Time-range VOD playlists (historical playback)

The live playlist above is **byte-identical** under everything in this
section (regression-pinned by an exact-bytes test across a recording
switch), and its 12-entry in-memory window is untouched; the one shared
internal that changed is the segment-fetch fallback, now a point read
(D3, "Segment fetch" below). Historical playback is a **separate route
with a separate query path**, because a playback timeline asks a different
question — "give me this camera between these two instants" — and answering
it from a rolling live window is not possible at any window size.

`GET /streams/{camera_id}/vod.m3u8?start=<RFC3339>&end=<RFC3339>` renders a
finite playlist over the segments whose `started_at` falls in
`[start, end)`, ordered by `(recording_id, sequence)` exactly as the live
window is (recording ids are UUIDv7 and therefore time-sortable). Both
parameters are required and must parse as RFC 3339 with an explicit offset;
`start >= end` is a 400.

```
#EXTM3U
#EXT-X-VERSION:6
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:<max EXTINF in the range, rounded up, min 1>
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-MAP:URI="init.m4s?rec=<first recording id>"
#EXTINF:<duration %.3f>,
segments/<sequence>.m4s?rec=<recording id>
…
#EXT-X-DISCONTINUITY                        (at every recording boundary)
#EXT-X-MAP:URI="init.m4s?rec=<next id>"
…
#EXT-X-ENDLIST
```

Pinned differences from the live media playlist:

- `#EXT-X-PLAYLIST-TYPE:VOD` and a terminating `#EXT-X-ENDLIST`. The
  playlist is immutable and complete, so a player may seek freely within
  it and will not reload it. Hence `max-age=60` rather than `no-cache` —
  bounded because the newest end of a range can still be filling.
- `#EXT-X-MEDIA-SEQUENCE:0` always. VOD playlists are self-contained;
  media sequence carries no cross-reload meaning here.
- **No `#EXT-X-DISCONTINUITY-SEQUENCE`.** Nothing has slid out — the
  playlist contains every discontinuity it will ever have.
- **Every** `#EXT-X-MAP` carries an explicit `?rec=<id>`, including the
  first. The live playlist's bare `init.m4s` shorthand exists so that
  hand-written HA/player configs resolve to the *current* recording; in a
  VOD playlist "current" is meaningless and the shorthand would silently
  bind historical segments to the live recording's init.
- **Segment URIs carry `?rec=<id>`**, exactly as the live playlist's do
  (D8): sequences restart at 0 per recording ([recording.md](recording.md)),
  so only the `(recording_id, sequence)` pair names a segment. The segment
  handler resolves that pair directly against `SegmentRepo` (the point
  read, "Segment fetch" below), so VOD references resolve at any depth,
  independent of the live window (D6).
- Discontinuity and per-recording `#EXT-X-MAP` placement is **identical to
  the live playlist**: a `#EXT-X-DISCONTINUITY` between consecutive
  entries whose `recording_id` differs, and a fresh `#EXT-X-MAP` before
  the first segment and again immediately after each discontinuity.

**Maximum span.** A single VOD playlist may cover at most
**6 hours** (`VOD_MAX_SPAN_SECONDS = 21_600`; a span exactly at the limit
is accepted). At a 2 s target segment duration that is ~10 800 entries and
a playlist on the order of a megabyte — the practical ceiling before
generation cost and client parse time become the bottleneck. A request
whose `end − start` exceeds it is a **400** with the pinned message
`vod range exceeds maximum span of 21600 seconds`, not a silent
truncation: a player handed a quietly shortened range would render a
timeline that lies about what exists. The timeline UI paginates by issuing
consecutive in-bound ranges. The generator's segment-row query is
additionally capped at `VOD_SEGMENT_LIMIT = 65_536` rows
(`SegmentRepo::list_for_camera_in_window` with that limit, offset 0) — six
in-bound hours at the fastest plausible segment cadence (~0.33 s) still
fit, so the cap is a defense against a pathological duration config, not a
pagination surface.

**Retention gaps are gaps, not errors.** A range may legitimately span
periods with no segments: retention deleted them, including footage its
recording mode or schedule discards ([retention.md](retention.md)), or the camera
was offline. These are indistinguishable from the assembler's side and are
treated identically — the missing time is simply **absent from the
playlist**, and the surrounding segments are separated by a
`#EXT-X-DISCONTINUITY` whenever the gap crosses a recording boundary (which
it almost always does, since an outage ends a recording). The response is
**200 with a valid, possibly short playlist** — never a 404 and never an
error. A range containing **zero** segments likewise returns 200 with a
well-formed empty VOD playlist (headers plus `#EXT-X-ENDLIST`, no
`#EXT-X-MAP`): "nothing was recorded then" is a true and useful answer,
and a 404 would be indistinguishable from "unknown camera", which remains a
genuine 404. Playlists do not carry the gap durations; wall-clock
positioning of a gap on a timeline is the UI's job, driven by the
segment-search GraphQL query ([../api/graphql.md](../api/graphql.md)),
which owns exposing segment time ranges and gaps to the frontend and is
**not** this document's business.

### MP4 clip export

A range is also downloadable as one progressive MP4
(adr/0042-clip-export-as-a-lazily-read-progressive-mp4.pkl), served by the
REST API rather than these routes:

| Operation | Range | Answers |
|---|---|---|
| `GET /api/cameras/{camera_id}/clip?from&to` | ≤ 10 min, scanned inline | `video/mp4` attachment, `Range`/`If-Range`; 503 when 2 scans run |
| `POST /api/cameras/{camera_id}/exports` | ≤ 6 h, queued | 202 job; 503 when 4 already wait |
| `GET /api/exports`, `GET /api/exports/{export_id}` | — | the caller's jobs (an admin's: all) |
| `GET /api/exports/{export_id}/download` | — | as the inline clip; 409 until ready |
| `DELETE /api/exports/{export_id}` | — | 204, cancelling an unfinished job |

`falcon-live/src/export.rs` scans the fragments overlapping the range once,
keeping only their sample tables, and lays out `ftyp + moov + mdat`; a
download re-reads the fragments and copies their samples into place, so no
clip touches disk. Cuts fall on fragment (keyframe) boundaries and gaps
are closed up. A ready job is kept in memory for an hour; jobs do not
survive a restart. The last 4 inline layouts are reused for 10 minutes by
exact range, so a seeking player's Range requests cost one scan. A job or
reused layout holds only its sample tables; each download reads through its
own one-fragment cache, freed when it ends.

From its submission until it finishes, fails or is removed, a job holds its
range so retention cannot delete it mid-scan (adr/0064,
[retention.md](retention.md)). The hold is a 10-minute lease in the
database, renewed every 3 minutes by the queue's worker, so a crash leaves
nothing held. A job whose scan panics is failed, and its footage let go,
when the supervisor restarts the worker. A finished job holds nothing:
footage deleted before its download still fails the download.

### Segment fetch and the DB fallback

`segment_bytes(recording_id, sequence)` resolves the exact
`(recording_id, sequence)` pair by a **point read on the pair's unique
index** (`SegmentRepo::get_by_recording_and_sequence`,
[../db/repositories.md](../db/repositories.md)) to its chunk key and byte
range (adr/0008), then reads that one fragment with
`ChunkStore::read_fragment`: from the spool while the chunk is open (the
live edge), with a ranged read once it is sealed. The point read runs for
every fetch, live window or not, because only the row knows the range. It
must resolve pairs at any depth because VOD playlists reference segments
far older than any live window (D6). D3's bounded-query property is
preserved — the cost is one unique-index lookup regardless of retention
depth. A pair belonging to a **different camera** than the route names is
a 404 (the row's `camera_id` is checked), so one camera's URL space cannot
serve another camera's bytes. No match on the pair → 404; there is no
bare-sequence resolution (D8). `StorageError::NotFound` maps to 404.

### Init segment resolution

The init segment's key comes **from the recording row**: migration 0004
adds `recordings.init_storage_key`, written by the recorder when it
uploads `…/recording-{rid}/init.m4s`, and the assembler resolves init by
looking up a recording via `RecordingRepo::get`
([../db/schema.md](../db/schema.md)) — `init_key_for(recording_id)`. The
window only needs to know *which* recording — which it already tracks per
entry — not how the recorder spells its storage keys. `init.m4s` (no param)
resolves the current recording; `init.m4s?rec=<id>` resolves that specific
recording (the per-recording MAP after a switch); an unknown/unparseable id
→ 404. **Camera ownership is checked on the row, exactly as on the segment
path (D8):** a recording belonging to a different camera than the route
names is a 404 — one camera's URL space must never serve another camera's
bytes, least of all its decoder configuration. The old
`rsplit_once("/seg-")` derivation survives only as a fallback
for legacy pre-0004 rows whose `init_storage_key` is `NULL`, keyed off a
window entry belonging to **that** recording (the oldest entry for the
current recording). When no window entry of the requested recording exists —
or the entry's key lacks the `/seg-` shape the derivation needs — the
answer is 404, never another recording's init: serving a different
recording's decoder configuration with a 200 is strictly worse than an
honest miss.

### Metrics

| Metric | Type | Labels | Recorded at |
|---|---|---|---|
| `falcon_hls_window_segments` | gauge | `camera` | window entry count, set on `bootstrap` and after every `ingest_event` (`hls.rs`) |

Catalogued in [../core/observability.md](../core/observability.md).

## Decisions

- **D1 — LL-HLS is the live path, per camera, opt-in.** *(Superseded by S79.
  The original entry shipped plain HLS first and staged the low-latency
  extension behind a partial-emitting muxer and long-poll playlist
  semantics; both now exist, so the staging is spent rather than reversed.)*

  With `cameras.*.llhls = true` the live playlist advertises
  `EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES` with `PART-HOLD-BACK`,
  `EXT-X-PART-INF:PART-TARGET`, per-part `EXT-X-PART` rows, and an
  `EXT-X-PRELOAD-HINT` for the part being muxed now.

  **Off by default.** Disk is not what justifies the switch — there is no
  disk cost: parts are held in memory and never written to storage, so a
  camera writes exactly one object per chunk either way
  ([../operations/host-setup.md](../operations/host-setup.md) "Write
  budget"). What justifies it is that turning it on changes the *on-disk
  shape* of every segment the camera writes, from one `moof`+`mdat` to a run
  of parts, and Falcon has no browser harness: the playlists are checked
  against the RFC's text and the container against a demuxer, never against
  a real player ([../feature-inventory.md](../feature-inventory.md)). An
  unvalidated format change applied by default lands on footage that is
  already written and cannot be re-recorded, whereas flipping the default
  once a player has confirmed the format costs one line. The reversible
  direction wins.

  With it off the recorder still cuts parts — that is how it muxes — but
  against a part target equal to the segment target, so a segment is normally
  one fragment. Timestamp jitter can still split one, which is why the claim
  here is about the *playlist*, not the bytes: nothing is published, buffered,
  or served, and the playlist is byte-identical to the pre-LL-HLS output.
  `live_playlist_bytes_are_pinned_across_a_recording_switch` pins exactly
  that, and `a_plain_camera_buffers_no_parts` pins the buffer staying empty.

  What it costs when on is RAM — bounded by three segments' parts per camera
  — and the muxing of more, smaller fragments. Both are cheap for a
  passthrough remux.

  Backwards compatibility is not a courtesy here, it is the fallback: every
  tag above is one a player ignores if it does not implement low latency, so
  a plain-HLS client gets the same `EXTINF` rows and the same segment URIs
  it always did. That is what the byte-pinned playlist regression asserts.
  Rejected: on for every camera with no switch (an unvalidated change to the
  shape of footage that cannot be re-recorded, applied by default and without
  a real player having confirmed the format — flipping the default the other
  way once one has costs a line), and byte-range parts addressed into the
  open segment (the segment does not exist as an object until it is
  finalized, so a range request has nothing to range over).
- **D2 — Event-driven window over polling.** The window advances on
  `SegmentWritten` events (architecture D4) with the DB only for
  bootstrap and fallback; playlist rendering is a lock-free in-memory
  snapshot and never touches SQLite on the hot path.
- **D3 — Bounded fallback, bounded memory.** A small in-memory window
  (12) plus a unique-index point read on a window miss bounds both memory
  and query cost. (The fallback was originally a 1024-row scan whose
  cap made deep seeks 404; the `(recording, sequence)` point read that
  arrived with the VOD route is cheaper still and depth-independent, so
  the cap — and its 404 consequence — no longer exists.) Deep playback
  *navigation* still belongs to `vod.m3u8` and the recordings API
  ([../api/graphql.md](../api/graphql.md)), not the live playlist (D6).
- **D4 — Sequence numbers (scoped by recording, D8) are the segment
  URLs.** URLs are `segments/{sequence}.m4s?rec={recording_id}`, decoupled
  from storage keys; only the server resolves `(recording, sequence)` →
  storage key. Storage layout can change without breaking players
  mid-session.
- **D5 — HTTP-delivered HLS is the only live transport; WebRTC and LL-DASH
  rejected.** Live streaming stays on plain HTTP objects so the reverse
  proxy, TLS, caching, and network-policy story is identical to every other
  Falcon surface, and every target client (Safari, hls.js, media players)
  plays it natively. Rejected: WebRTC/WHEP (sub-second latency, but an
  ICE/STUN/DTLS-SRTP stack with per-viewer stateful sessions contradicts
  the single-binary minimal-dependency philosophy and breaks the
  TLS-terminates-upstream model, [api/http](../api/http.md) A1); LL-DASH
  (a second manifest format with weaker home-ecosystem client support than
  LL-HLS on the same assembler). Latency work goes to LL-HLS
  ([#2](https://github.com/justin13888/Falcon/issues/2), D1).
- **D6 — Historical playback is a separate VOD route, not a bigger live
  window.** `vod.m3u8` is a distinct route with its own query path; the
  live window (12) and its capped fallback (1024) are untouched, so D3's
  bounded-memory property holds no matter how deep a timeline seeks. The
  two playlists answer different questions and have opposite lifecycles —
  one is mutable, unbounded in time, and never ends; the other is
  immutable, bounded, and terminated by `#EXT-X-ENDLIST` — and conflating
  them would have meant either an unbounded in-memory window or a
  playlist whose type changes with its parameters. D3's "deep playback
  belongs to the recordings API" still holds for the *live* endpoint;
  `vod.m3u8` is the media-delivery half of that API, with
  [../api/graphql.md](../api/graphql.md) owning the metadata half.
  Rejected: raising `window_size` or the 1024 fallback cap (memory and
  query cost grow with retention, and still no arbitrary time-range
  addressing); a `?from=`/`?to=` parameter on `playlist.m3u8` (one route
  emitting both live and VOD playlist types is a client-visible trap);
  and per-session server-side playback state (contradicts the stateless
  HTTP-objects model, D5).
- **D7 — Codec strings are derived from the init segment's sample entry,
  for every codec.** `codec_info_from_init` dispatches on the
  four-character sample-entry code (`avc1` → `avc1.PPCCLL`, `hvc1` →
  `hvc1.…`) rather than consulting camera configuration, so the advertised
  `CODECS` cannot disagree with the bytes actually served — including
  after a parameter rollover ([recording.md](recording.md) D7) that
  changes profile or level mid-camera. The HEVC fallback string is used
  **only** when the codec is known to be H.265 and the `hvcC` is
  unparsable; an unknown codec always falls back to H.264, because a
  client that cannot decode HEVC will refuse a stream advertised as
  `hvc1` outright, whereas an H.264-advertised HEVC stream at worst fails
  at the same point. Rejected: hardcoding `CODECS` per camera in config
  (drifts silently), and omitting `CODECS` entirely (Safari and several
  HLS clients require it to select a variant before fetching media).
- **D8 — Recording-scoped segment addressing; bare-sequence URIs
  removed.** Live-playlist segment URIs carry `?rec=<recording_id>`, the
  segment handler resolves only the exact `(recording, sequence)` pair,
  and `#EXT-X-MEDIA-SEQUENCE` is the monotonic count of entries evicted
  from the window. The original design pinned bare
  `segments/<sequence>.m4s` URIs while sequences restart at 0 per
  recording, which was defective on two counts once the window spanned a
  recording switch: the playlist emitted *duplicate* URIs (the window
  handler resolved them to the oldest match, making the newer recording's
  segments unreachable, while the DB fallback resolved to the newest — and
  either way a player decoded one recording's segments against the other's
  `#EXT-X-MAP`), and `#EXT-X-MEDIA-SEQUENCE`, taken from the first entry's
  per-recording sequence, *decreased* when the window slid over a
  boundary, violating RFC 8216 §6.2.2. Removing the bare-sequence
  resolution outright (no `rec` → 404) is safe because live playlists are
  server-generated and reloaded every few seconds — no client constructs
  segment URIs by hand, so there is no compatibility concern. Accepted
  limitation: the eviction counter is process-local; a restart resets it,
  and players re-sync on the next full playlist reload. Rejected: keeping
  bare sequences resolved against the current recording (still ambiguous
  for the older recording's window entries); a globally monotonic segment
  sequence per camera (would break the per-recording restart the storage
  key scheme and `mfhd` numbering are built on,
  [recording.md](recording.md)).

## Assumptions

- **A1** — Segment sequences per camera are monotonically increasing
  within a recording; sorting the window by sequence yields playback
  order. (Across recorder restarts the sequence resets with a new
  recording and init segment — see A2.)
- **A2** — A recording switch inside the window is signalled explicitly:
  the playlist emits `#EXT-X-DISCONTINUITY` at the boundary and a fresh
  `#EXT-X-MAP` pointing at the new recording's init segment, so a compliant
  player resets its decoder and reloads the correct init across a
  resolution/profile change. `#EXT-X-DISCONTINUITY-SEQUENCE` keeps players
  consistent once a boundary slides out of the live window (S53).
- **A3** — Segments in the window exist in storage: the recorder uploads
  bytes before row and event ([recording.md](recording.md) D1). Retention
  never deletes segments young enough to be in a live window
  ([retention.md](retention.md)).
- **A4** — Retention may delete segments inside a requested VOD range at
  any time, including between playlist generation and segment fetch. A
  VOD playlist is therefore a snapshot, not a contract: a `404` on an
  individual segment mid-playback is expected behavior for a range near
  the retention horizon, and players tolerate it by skipping.
- **A5** — `segments.started_at` is a reliable wall-clock ordering key for
  time-range queries, and is indexed ([../db/schema.md](../db/schema.md)).
  Ordering *within* the result stays `(recording_id, sequence)` — media
  order — because `started_at` has only per-segment resolution while
  sequence is exact.

## Current deviations

None.
