---
title: "HLS live view and playback"
status: draft
---

**Owns:** `falcon-live/src/hls.rs`, `falcon-live/src/live.rs`, `falcon-live/src/live/`, `falcon-live/src/recorded.rs`, `falcon-live/src/cache.rs`, `falcon-server/src/live_path.rs`
**Decisions:** adr/0068 (live path, tokens, LL-HLS default), adr/0008 (chunks), adr/0042 (clip export)
**Related:** [recording.md](recording.md) (stored segments), [../api/auth.md](../api/auth.md) (stream tokens), [../operations/reverse-proxy.md](../operations/reverse-proxy.md), [../operations/testing.md](../operations/testing.md) (live latency)

## Purpose

Two things are served as fMP4 HLS, and they share only the muxer. **Live
view** is a camera's newest seconds, muxed from ingest's frames and held in
memory. **Playback** is recorded footage, read from storage.

## Routes

Under `/streams/{camera_id}`. Every request needs `?token=`
([../api/auth.md](../api/auth.md) "Stream tokens"); playlists repeat it on
each URI they name. `{stream}` is `sub` or `main`. Ask
`GET /api/cameras/{camera_id}/live?stream=` for the URLs.

| Route | Returns | Cache-Control |
|---|---|---|
| `live/{stream}/master.m3u8` | master playlist | `no-store` |
| `live/{stream}/playlist.m3u8[?_HLS_msn=<n>[&_HLS_part=<n>]]` | live media playlist | `no-store` |
| `live/{stream}/init/{epoch}.mp4` | init segment | `no-store` |
| `live/{stream}/segments/{msn}.m4s` | complete segment | `no-store` |
| `live/{stream}/parts/{msn}.{index}.m4s` | LL-HLS part | `no-store` |
| `vod.m3u8?start=<RFC3339>&end=<RFC3339>` | time-range VOD playlist | `private, max-age=60` |
| `init.m4s?rec=<recording_id>` | a recording's init segment | `private, max-age=86400` |
| `segments/{sequence}.m4s?rec=<recording_id>` | recorded segment | `private, max-age=3600` |

An unknown camera, stream or segment is a 404.

## Live

```
ingest ──▶ LiveFeed ──▶ LiveMuxer ──▶ LiveStream ──▶ HTTP routes
  │        (try_send)    (a task)      (memory)
  └─▶ recorder, analysis
```

- `LiveTeeIngest` copies each frame to a `LiveFeed` (a `LiveFrameSink`)
  without waiting. A full feed drops frames up to the next keyframe and
  counts `falcon_live_feed_overruns_total`; recording never notices.
- **Substream**: always muxed when analysis reads it. Otherwise its session
  is opened for viewers alone.
- **Main**: muxed only while watched. HLS has no connection to close, so a
  stream counts as watched until 30 s after its last request.
- The first request of an idle stream waits up to 15 s for a keyframe, then
  answers 503 with `Retry-After`.
- A stream lists 6 complete segments and keeps 12, so a segment stays
  fetchable after leaving the playlist. Past 64 MiB the oldest go early,
  down to 2.
- An **epoch** is one decoder initialization. A reconnect, a codec change or
  an idle stream starting again opens a new one, separated by
  `EXT-X-DISCONTINUITY` and a new `EXT-X-MAP`. The frames still buffered
  under the old one end its last segment.
- Media sequence numbers and epoch ids start at the wall clock's second, so
  they rise over a restart too, and no live URL names other bytes unless that
  clock is set back.

### Low latency

`cameras.*.llhls` is on by default (adr/0068). A segment is cut into parts of
about `part_duration_seconds`, and the playlist adds:

```
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=<3 × PART-TARGET>
#EXT-X-PART-INF:PART-TARGET=<max(configured, widest part listed)>
#EXT-X-PART:DURATION=<d>,URI="parts/<msn>.<index>.m4s"[,INDEPENDENT=YES]
#EXT-X-PRELOAD-HINT:TYPE=PART,URI="parts/<msn>.<next index>.m4s"
```

- Parts are listed for the open segment and the last 3 complete ones.
  `INDEPENDENT` marks a part that begins with a keyframe.
- No part exceeds `PART-TARGET`, and parts tile their segment: their
  durations sum to its `EXTINF`. The cutter ends a part one frame early
  rather than late. A camera slower than the target cannot, so the
  advertised target widens instead.
- A hole in the timestamps ends the segment. It counts as a hole when longer
  than both a part and three times the widest frame interval seen.

With `llhls` off the stream is plain HLS: no parts, and a player starts three
segments behind.

**Blocking reload.** `_HLS_msn` and `_HLS_part` hold the request until the
playlist has that position, for up to 6 s, then 503. A position already
past answers at once. 400: `_HLS_part` alone, a position beyond the next
segment or beyond the parts a segment can hold, or either on plain HLS. A
hinted part is held for the same way.

### Master playlist

One variant, whose `CODECS` and `BANDWIDTH` are read from the init segment
being served (D7):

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
`codec_info_from_init` (`falcon-media/src/muxer.rs`, HEVC specifics in
`muxer/hevc.rs`) dispatches on the sample entry, `avc1` or `hvc1`.

## Playback

### Time-range VOD playlists

`GET /streams/{camera_id}/vod.m3u8?start=<RFC3339>&end=<RFC3339>` renders a
finite playlist over the segments whose `started_at` falls in
`[start, end)`, ordered by `(recording_id, sequence)` (recording ids are
UUIDv7 and therefore time-sortable). Both parameters are required and must
parse as RFC 3339 with an explicit offset; `start >= end` is a 400.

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
- **Every** `#EXT-X-MAP` and segment URI carries `?rec=<id>`: sequences
  restart at 0 per recording, so only the pair names a segment (D8).
- A `#EXT-X-DISCONTINUITY` and a fresh `#EXT-X-MAP` separate consecutive
  entries of different recordings.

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
genuine 404. Playlists do not carry the gap
durations; the timeline API does.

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

A fragment retention deleted is left out. One whose chunk is still open and
is not in this server's spool is another server's to read (adr/0075): the
clip answers 503, which a server sharing its database turns into the
recorder's answer, and a job fails with that reason.

A job given `timelapse` (`speed`, or `duration_seconds`) makes a timelapse
instead (adr/0071): the video track's keyframes alone, copied unchanged and
placed on a 25-slots-a-second grid at their sped-up times, a keyframe whose
slot is taken left out (`falcon-live/src/export/remux/timelapse.rs`).

From its submission until it finishes, fails or is removed, a job holds its
range so retention cannot delete it mid-scan (adr/0064,
[retention.md](retention.md)). The hold is a 10-minute lease in the
database, renewed every 3 minutes by the queue's worker, so a crash leaves
nothing held. A job whose scan panics is failed, and its footage let go,
when the supervisor restarts the worker. A finished job holds nothing:
footage deleted before its download still fails the download.

### Segment fetch

`(recording, sequence)` is looked up by its unique index on every fetch: the
row knows the byte range (adr/0008), whose camera it is, and that retention
still keeps it. Another camera's segment, or no match, is a 404. The bytes
come from the **fragment cache** or are read by `ChunkStore::read_fragment`,
from the spool while the chunk is open and with a ranged read once sealed.

The cache is an LRU of decrypted fragments, 64 MiB for all cameras together,
in memory only. It makes viewers of the same footage, and a player seeking
back, cost one read and one decryption.

### Init segments

The key comes from the recording's `init_storage_key`. A recording of another
camera, or one without a key, is a 404, never another recording's init.

## Metrics

`falcon_live_feed_overruns_total`, `falcon_hls_playlist_timeouts_total`,
`falcon_fragment_cache_requests_total`, `falcon_fragment_cache_bytes`: see
[../core/observability.md](../core/observability.md).

## Decisions

The live path, its tokens and defaults are adr/0068. D1 to D5 went with the
live window over recorded segments.

- **D6 — Playback is its own route.** A live playlist never ends and a VOD
  playlist is complete; one route answering both would change type with its
  parameters.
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
- **D8 — Recorded segments are addressed by recording.** Sequences restart at
  0 per recording, so a bare sequence is ambiguous. `rec` is required.

## Assumptions

- **A1** — Retention may delete segments inside a VOD range between playlist
  and fetch. A 404 mid-playback near the retention horizon is expected, and
  players skip it.
- **A2** — `segments.started_at` is a reliable wall-clock key for range
  queries. Order within the result is `(recording_id, sequence)`.
