# HLS assembler and routes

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

`HlsRegistry::router()` mounts (`falcon-stream/src/hls.rs:299-309`):

| Route | Handler returns | Content-Type | Cache-Control |
|---|---|---|---|
| `GET /streams/{camera_id}/master.m3u8` | master playlist | `application/vnd.apple.mpegurl` | `no-cache` (`hls.rs:322-326`) |
| `GET /streams/{camera_id}/playlist.m3u8` | media playlist | `application/vnd.apple.mpegurl` | `no-cache` (`hls.rs:340-344`) |
| `GET /streams/{camera_id}/init.m4s[?rec=<recording_id>]` | init segment bytes | `video/mp4` | `max-age=86400` (`hls.rs:357-361`) |
| `GET /streams/{camera_id}/segments/{filename}` | segment bytes | `video/iso.segment` | `max-age=3600` (`hls.rs:386-390`) |

axum 0.8 disallows a literal suffix after a path parameter, so the
segment route captures `{filename}` and the handler parses the
`<sequence>.m4s` shape itself, 404ing anything else
(`hls.rs:296-298, 378-382`). Unknown camera → 404; storage/DB failure →
500.

### `HlsAssembler` and the window

One assembler per camera (`hls.rs:37-45`), holding `camera_id`,
`target_duration_seconds`, `window_size`, the `Storage`, the
`SegmentRepo`, and an `ArcSwap<WindowState>` (lock-free snapshot swap).
Wiring constructs it with `target_duration_seconds =
ceil(cameras.*.segment_duration_seconds)` and **window size 12**
(`falcon-server/src/wiring.rs:91-97`).

Each `WindowEntry` carries its own `recording_id`, `sequence`,
`duration_seconds`, and `storage_key`. Because segment sequences **restart
at 0 per recording** (recorder rollover, [recording.md](recording.md)), the
window is sorted by `(recording_id, sequence)` — recording ids are UUIDv7
and therefore time-sortable, so this is chronological order and keeps each
recording's segments contiguous (sorting by sequence alone would interleave
recordings after a switch). `WindowState` also carries a
`discontinuity_sequence: u64`.

- **Bootstrap** (`hls.rs:100-125`): `SegmentRepo::list_recent_for_camera`
  fills the window, preserving each segment's `recording_id`; entries are
  sorted `(recording_id, sequence)`; the newest segment's `recording_id`
  becomes "current" and `discontinuity_sequence` starts at 0 (any recording
  boundaries in the window have not yet slid out). Idempotent.
- **`ingest_event`** (`hls.rs:128-149`): ignores other cameras; appends the
  entry (carrying the event's `recording_id`), sorts by
  `(recording_id, sequence)`, then truncates from the front to
  `window_size`; the event's `recording_id` becomes current. Every
  recording-switch boundary that slides out of the front (a dropped entry
  whose `recording_id` differs from the entry that follows it) increments
  `discontinuity_sequence`. Fed by a per-camera task subscribed to the event
  bus (`falcon-server/src/wiring.rs:103-113`).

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

- **`CODECS`** = `avc1.PPCCLL`, where `PP`/`CC`/`LL` are the
  `AVCProfileIndication` / `profile_compatibility` / `AVCLevelIndication`
  bytes of the init segment's `avcC` (equivalently the SPS
  profile_idc / constraint-flags / level_idc). A profile 66 / compat 0xc0 /
  level 31 stream yields `avc1.42c01f`.
- **`BANDWIDTH`** = a resolution-based estimate: `width × height × 2`
  (a lumped ~2 bits-per-pixel factor), floored at 500 kbit/s, using the
  `avc1` sample-entry resolution.

If no init segment is available yet (or a legacy non-fMP4 recording can't be
parsed), a conservative fallback variant (`avc1.42001f`, 2 Mbit/s) is
advertised. `codec_info_from_init` / `codec_info_from_params` /
`avc_codec_string` (`falcon-stream/src/muxer.rs`) implement the rules.

Media (`hls.rs` `media_playlist`), in exact order:

```
#EXTM3U
#EXT-X-VERSION:6
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-TARGETDURATION:<target_duration_seconds, min 1>
#EXT-X-MEDIA-SEQUENCE:<first window entry's sequence, else 0>
#EXT-X-DISCONTINUITY-SEQUENCE:<discontinuity_sequence>
#EXT-X-MAP:URI="init.m4s"            (first recording group)
#EXTINF:<duration %.3f>,
segments/<sequence>.m4s
…
#EXT-X-DISCONTINUITY                 (at every recording switch)
#EXT-X-MAP:URI="init.m4s?rec=<id>"   (new group's init)
#EXTINF:<duration %.3f>,
segments/<sequence>.m4s
…
```

`#EXT-X-DISCONTINUITY-SEQUENCE` (RFC 8216) is placed **after**
`EXT-X-MEDIA-SEQUENCE` and **before** the first `EXT-X-MAP`; it reports how
many recording-switch discontinuities have already slid out of the window.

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
recording, the playlist is **byte-identical** to the pre-discontinuity
format except for the added `#EXT-X-DISCONTINUITY-SEQUENCE:0` line: that lone
recording is the current one, so its MAP is the plain `init.m4s` and no
`#EXT-X-DISCONTINUITY` is emitted.

No `#EXT-X-ENDLIST` — the playlist is live-only (D1).
`INDEPENDENT-SEGMENTS` is honest because the recorder cuts on keyframes
([recording.md](recording.md) D4).

### Segment fetch and the DB fallback

`segment_bytes(sequence)` (`hls.rs:191-216`) resolves the storage key
from the live window; on a miss it scans
`list_recent_for_camera(camera_id, 1024)` — **the fallback is capped at
the most recent 1024 segments** (`hls.rs:218-227`), so a viewer paused
further behind than that (~34 min at 2 s segments) gets 404, not a
DB-wide scan (D3). `StorageError::NotFound` maps to 404.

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
→ 404. The old `rsplit_once("/seg-")` derivation survives only as a fallback
for legacy pre-0004 rows whose `init_storage_key` is `NULL`, keyed off a
window entry belonging to that recording (the oldest entry for the current
recording).

## Decisions

- **D1 — Plain HLS first; LL-HLS is the planned latency path.** Plain HLS
  version 6 shipped first — no partial segments, no
  `#EXT-X-PART`/preload hints, no blocking playlist reload —
  accepting ~2×segment-duration latency until the low-latency extension
  lands. LL-HLS (partial segments + `EXT-X-SERVER-CONTROL` + blocking
  playlist reload on this same assembler, targeting < 2 s glass-to-glass)
  is tracked as [#2](https://github.com/justin13888/Falcon/issues/2); it
  needs a partial-emitting muxer ([recording.md](recording.md)) and HTTP
  long-poll semantics in the playlist handler, which is why it is staged
  rather than concurrent.
- **D2 — Event-driven window over polling.** The window advances on
  `SegmentWritten` events (architecture D4) with the DB only for
  bootstrap and fallback; playlist rendering is a lock-free in-memory
  snapshot and never touches SQLite on the hot path.
- **D3 — Bounded fallback, bounded memory.** A small in-memory window
  (12) plus a capped (1024) DB scan bounds both memory and query cost.
  The consequence — seeks older than the cap 404 — is deliberate: deep
  playback history belongs to the recordings API
  ([../api/graphql.md](../api/graphql.md)), not the live endpoint.
- **D4 — Sequence numbers are the segment URLs.** URLs are
  `segments/{sequence}.m4s`, decoupled from storage keys; only the server
  resolves sequence → storage key. Storage layout can change without
  breaking players mid-session.
- **D5 — HTTP-delivered HLS is the only live transport; WebRTC and LL-DASH
  rejected.** Live streaming stays on plain HTTP objects so the reverse
  proxy, TLS, caching, and network-policy story is identical to every other
  Falcon surface, and every target client (Safari, hls.js, Home Assistant)
  plays it natively. Rejected: WebRTC/WHEP (sub-second latency, but an
  ICE/STUN/DTLS-SRTP stack with per-viewer stateful sessions contradicts
  the single-binary minimal-dependency philosophy and breaks the
  TLS-terminates-upstream model, [api/http](../api/http.md) A1); LL-DASH
  (a second manifest format with weaker home-ecosystem client support than
  LL-HLS on the same assembler). Latency work goes to LL-HLS
  ([#2](https://github.com/justin13888/Falcon/issues/2), D1).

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

## Current deviations

None.
