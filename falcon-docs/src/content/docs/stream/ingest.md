---
title: "Camera ingest"
status: draft
---

**Owns:** `falcon-stream/src/frame.rs`, `falcon-stream/src/ingest.rs` (+ `ingest/h265.rs`, `ingest/tests.rs`), `falcon-stream/src/error.rs`
**Related:** [supervision.md](supervision.md) (reconnect loop), [recording.md](recording.md) (frame consumer), [keyframes.md](keyframes.md) (tee), [../configuration.md](../configuration.md) (`cameras.*`), [../server/wiring.md](../server/wiring.md) (ingest selection), [onvif.md](onvif.md) (camera control plane)

## Purpose

Ingest turns one camera into a stream of media frames. It defines the frame
contract everything downstream (recorder, muxer, keyframe tee, CV) relies
on, the `CameraIngest` trait that hides the transport, and the
`StreamError` taxonomy for the whole `falcon-stream` crate.

## Design

### The frame contract — `MediaFrame`

For video, one `MediaFrame` is one **access unit** — the bytes of a single
H.264/H.265 access unit in **Annex-B form**, every NAL prefixed by the
4-byte start code `0x00000001` (`falcon-stream/src/frame.rs:9-25`).

| Field | Type | Meaning |
|---|---|---|
| `payload` | `Bytes` | Annex-B access unit (video) or one coded audio frame |
| `kind` | `FrameKind` | `Video(VideoCodec)` or `Audio(AudioCodec)` |
| `pts` | `Duration` | presentation timestamp relative to stream start |
| `dts` | `Duration` | decode timestamp; equal to `pts` without B-frames |
| `is_keyframe` | `bool` | video keyframe: IDR for H.264, IRAP for H.265 |
| `received_at` | `Timestamp` | wall-clock receive time, set by the ingest source |

Codec enums (`frame.rs`): `VideoCodec::{H264, H265}` (with
`as_str()` → `"h264"` / `"h265"`) and `AudioCodec::{Aac, Opus, Pcm}` with
`PcmLaw::{Ulaw, Alaw}`. All serde-serialize in `snake_case`.

### `StreamParameters`

Session metadata captured at setup time (`frame.rs`): optional
`video_codec`, `sps` / `pps` / `vps` NAL lists (each NAL Annex-B framed,
VPS is H.265-only), optional `width` / `height`, an optional
`framerate` that is **informational only** — segments are cut on keyframe
boundaries, never by frame count; the framerate feeds GraphQL
`Camera.info` — and an optional `audio: Option<AudioParameters>` (codec,
sample rate, channel count, the AAC AudioSpecificConfig verbatim, the AAC
frame length, the G.711 law) describing the session's audio stream when one
was SETUP; `None` for the majority audio-less camera. The muxer needs the
SPS/PPS(/VPS) to build the fMP4 init segment and `audio` to build the
audio sample entry — see [recording.md](recording.md).

### `CameraIngest` and `FrameStream`

```rust
pub type FrameStream =
    Pin<Box<dyn Stream<Item = Result<MediaFrame, StreamError>> + Send>>;

#[async_trait]
pub trait CameraIngest: Send + Sync + 'static {
    fn camera_id(&self) -> CameraId;
    async fn start(&self) -> Result<(StreamParameters, FrameStream), StreamError>;
}
```

(`falcon-stream/src/ingest.rs:23-40`.) Implementations are constructed
lazily: the constructor records URL + credentials, `start` opens the
connection, and the stream ends when the upstream disconnects. This lets
the [supervisor](supervision.md) call `start` again to reconnect without
re-resolving config. **Reconnection is not the ingest's job** — an ingest
implementation never retries internally; it fails or ends its stream and
the supervisor loops. A `mockall` mock (`MockCameraIngest`) is generated
under the `mocks` feature (`ingest.rs:31`).

### `RetinaCameraIngest` — RTSP ingest

The production ingest for `rtsp://` cameras
(`falcon-stream/src/ingest.rs`), built on the `retina` crate
(declared at `falcon-stream/Cargo.toml:34`, workspace pin `retina = "0.4"`
at root `Cargo.toml:73`). The pinned `0.4` series (0.4.13 in the lockfile)
ships its RFC 7798 HEVC depacketizer behind the default-on `h265` cargo
feature, so H.265 needs no extra dependency or feature wiring.

- **Construction.** `RetinaCameraIngest::new(camera_id, &CameraConfig)`
  captures the URL, credentials, and transport; no I/O happens until
  `start`. Credentials come from `CameraConfig.username` plus
  `CameraConfig.password`, which the server's reconciler unseals from the
  camera's row (adr/0046) — the password never sits in TOML or in clear at
  rest. Without one, the environment variable named by
  `CameraConfig.password_env` is read (a camera declared in a file);
  a missing/unreadable variable is a `StreamError::Ingest` at `start`
  time.
  One deliberate bypass exists: `with_inline_credentials(username,
  password)` takes a password verbatim, for `falcon camera doctor` only —
  its documented `--url rtsp://user:pass@…` form carries credentials the
  operator already typed on the command line, and retina rejects userinfo
  in the URL itself ([../reference/camera-report-v2.md](../reference/camera-report-v2.md)).
  Config-driven ingest never uses it.
- **Session setup.** `start` runs DESCRIBE/SETUP/PLAY against the camera,
  selecting the first video stream whose SDP media format is `H264`
  (`RTP/AVP` payload per RFC 6184) or `H265` (RFC 7798) — the two are
  equally preferred, and the first video stream in SDP order wins. RTP
  transport is TCP (interleaved) or UDP per `cameras.*.transport`
  (`RtspTransport::{Tcp, Udp}`, default `Tcp` —
  `falcon-core/src/config.rs:437-443`). If audio demux is opted in
  (`with_audio(true)`) and the SDP also offers an audio stream in a
  supported format, it is SETUP alongside the video stream on the same
  session (see "Audio demux" below).
- **Parameter extraction.** Both codecs go through the decoder-
  configuration record retina builds from the SDP fmtp parameters and
  exposes as the video parameters' `extra_data`. For H.264, SPS/PPS NALs
  are read from the `AVCDecoderConfigurationRecord` and re-framed with
  `0x00000001` start codes into `StreamParameters.sps`/`pps`;
  width/height/framerate are parsed from the SPS via `h264-reader`
  (declared at `falcon-stream/Cargo.toml:35`, workspace pin
  `h264-reader = "0.7"` at root `Cargo.toml:74`) and fill the optional
  fields. For H.265, retina base64-decodes the `sprop-vps` / `sprop-sps` /
  `sprop-pps` fmtp parameters (RFC 7798 §7.2) into an
  `HEVCDecoderConfigurationRecord` (ISO/IEC 14496-15 §8.3.3.1), from which
  `ingest/h265.rs` reads the VPS (NAL-type-32) / SPS (33) / PPS (34)
  arrays and re-frames them the same way into
  `StreamParameters.vps`/`sps`/`pps`; width, height, and framerate come
  from the SPS's `pic_width_in_luma_samples` /
  `pic_height_in_luma_samples` (adjusted by `conf_win_*_offset` when
  `conformance_window_flag` is set) and the VUI
  `vui_time_scale / vui_num_units_in_tick`, all as parsed by retina.
- **Demux.** Each retina video frame is emitted as one `MediaFrame`:
  NALs repackaged to Annex-B, `pts`/`dts` normalized to `Duration`s
  relative to the first frame, `received_at = Timestamp::now()`.
  `is_keyframe` for H.264 is decided from the NAL unit types in the
  access unit via `h264-reader` (contains an IDR slice, NAL type 5), not
  from RTP marker heuristics. For H.265 the same rule reads the 2-byte
  NAL header's 6-bit `nal_unit_type` (bits 1..6 of the first byte) and
  marks the access unit a keyframe when it contains an **IRAP** NAL —
  type **16..=23** inclusive (`BLA_W_LP`..`RSV_IRAP_VCL23`, covering
  `IDR_W_RADL` 19, `IDR_N_LP` 20, and `CRA_NUT` 21).

### H.265 (HEVC) demux

H.265 is a first-class codec on the ingest path, not a stretch goal: it is
the default encode on most cameras shipping today. It is carried through
the exact same `MediaFrame` contract as H.264 — whole Annex-B access units
(D1) — so nothing downstream branches on codec except where the byte
format genuinely differs (`hvcC` construction in
[recording.md](recording.md), `hvc1.*` codec strings in [hls.md](hls.md)).

- **RTP depacketization (RFC 7798).** Retina reassembles the three HEVC
  payload structures before Falcon sees a frame (A1): **single NAL unit**
  packets (payload type 0..47), **aggregation packets** (AP, type 48 —
  one RTP payload carrying several NALs, each length-prefixed with a
  2-byte size), and **fragmentation units** (FU, type 49 — one NAL split
  across packets, reassembled from the FU header's `S`/`E` bits, with the
  original `nal_unit_type` restored from the FU header's low 6 bits into
  a rebuilt 2-byte NAL header). PACI packets (type 50) are not expected
  from Profile S cameras and are skipped like any unrecognized NAL.
- **Parameter sets.** H.265 carries **three** sets, not two:
  VPS (`nal_unit_type` 32), SPS (33), PPS (34).
  `StreamParameters.vps` exists for exactly this and is populated only on
  the H.265 path (`frame.rs:61-76`). All three are required before the
  muxer can build an init segment; a session offering only SPS/PPS waits
  for the in-band VPS on the first IRAP.
- **In-band parameter extraction.** `extract_inband_parameter_sets` takes
  the stream codec and collects VPS/SPS/PPS by H.265 NAL type, in the same
  4-byte-start-code-trimmed framed form, so the recorder's byte-exact
  rollover comparison ([recording.md](recording.md)) works identically
  for both codecs — the result is one `ParameterSets` (`vps`/`sps`/`pps`
  NAL lists; `vps` always empty on H.264), which
  `StreamParameters::codec_config_eq` compares field-wise, VPS included.
  As on the H.264 path it returns `None` unless the full set for the
  stream's codec is present — for H.265 that means all of VPS, SPS, and
  PPS.

H.265 support is **passthrough only**. Falcon never decodes-and-re-encodes
an H.265 stream into H.264 for compatibility; see
[recording.md](recording.md) D6.

### Audio demux

Audio demux is implemented in `RetinaCameraIngest` behind an explicit
opt-in: `with_audio(true)` (S67). The knob exists because audio capture is
legally restricted in many jurisdictions in ways video is not
([../cv/audio.md](../cv/audio.md) D7); the composition root wires it from
`audio.enabled` ([../configuration.md](../configuration.md) `[audio]`,
[../server/wiring.md](../server/wiring.md)) — with the default
`audio.enabled = false`, production sessions stay video-only.
Audio frames flow through the **same `MediaFrame` contract** as video —
one `MediaFrame` per coded audio frame, same `pts`/`dts`/`received_at`
fields, on the same `FrameStream` — so consumers select on `kind` rather
than on a second channel. `is_keyframe` is always `false` for audio: it
has no meaning, and the recorder's cut policy must never key on an audio
frame ([recording.md](recording.md)).

| Codec | RTP payload format | Payload carried in `MediaFrame.payload` |
|---|---|---|
| `AudioCodec::Aac` | RFC 3640 (`mpeg4-generic`, AAC-hbr mode) | one raw AAC access unit, AU-header section stripped, **no ADTS header** |
| `AudioCodec::Pcm` | RFC 3551 payload types 0 (G.711 µ-law, SDP `PCMU`) and 8 (A-law, `PCMA`) | one packet of 8-bit companded samples |
| `AudioCodec::Opus` | RFC 7587 — **recognized but not SETUP** (see below) | one Opus packet as it appeared on the wire (muxer contract only) |

`select_audio_stream` picks the first SDP audio stream in a supported
format; the demux loop turns each retina `AudioFrame` into a
`FrameKind::Audio` `MediaFrame`, normalized against the **same pts origin
as video** — retina aligns the two streams' elapsed clocks from the PLAY
response's RTP-Info `rtptime` under its default timestamp policy, so
"which segment does this audio frame belong to" is a plain PTS comparison
([recording.md](recording.md) A5).

- **AAC.** The fmtp `config` parameter carries the AudioSpecificConfig,
  from which retina reads the sample rate and frame length and Falcon
  additionally parses the channel count (`parse_asc_channels`, falling
  back to the SDP rtpmap channels); the ASC bytes are carried verbatim in
  `AudioParameters.audio_specific_config` for the muxer's `esds`/`mp4a`
  sample entry. RFC 3640 interleaving is not supported —
  `sizeLength=13;indexLength=3;indexDeltaLength=3`
  (the AAC-hbr profile every Profile S camera emits) is the only mode
  retina's depacketizer accepts; anything else means the audio stream is
  ignored with a warn and the video stream proceeds normally.
- **PCM.** G.711 at 8000 Hz, mono, carried unmodified;
  `AudioParameters.law` records µ-law vs A-law for the `ulaw`/`alaw`
  sample entry.
- **Opus is a pinned gap, not a supported codec.** The pinned `retina`
  0.4 series (D2) ships **no RFC 7587 Opus depacketizer**, and SETting UP
  a stream retina cannot depacketize would fail the *whole session* at
  `demuxed()` — killing video for the sake of audio. An SDP offering Opus
  audio is therefore skipped at SETUP with a warn naming the codec, and
  the session continues video-only. `AudioCodec::Opus` and the muxer's
  `Opus`/`dOps` sample entry are implemented and tested (the fMP4 side is
  ready), so Opus ingest becomes a depacketizer-only change when retina
  grows one; hand-demuxing raw RTP alongside retina's demuxed session is
  rejected (it would mean abandoning `demuxed()` and re-implementing the
  video path's reassembly).
- **Failure is never fatal to video.** An unsupported or malformed audio
  stream is dropped at SETUP time with a single `warn!` naming the codec,
  and an audio SETUP error or timeout likewise degrades to video-only; a
  camera with no audio is the normal case, not an error.
- **Timeouts.** Each RTSP setup phase (DESCRIBE, SETUP, PLAY) runs under
  its own `ingest.connect_timeout` budget, and the demux loop bounds the
  silence between frames with `ingest.read_timeout`
  ([../configuration.md](../configuration.md) `[ingest]`) — a camera that
  holds the TCP session open but never answers (or stops sending) fails
  the attempt instead of hanging it. Expiry yields
  `StreamError::Timeout { phase, after }`, counts
  `falcon_ingest_timeouts_total{camera, phase}`, and `warn!`s naming the
  tuning keys; the supervisor treats it like any other error (backoff +
  reconnect). Dropping the timed-out `next()` future is safe — retina's
  stream is poll-based and re-pollable.
- **In-band parameter extraction.** `extract_inband_parameter_sets`
  (crate-internal) collects the stream codec's parameter-set NALs from an
  Annex-B access unit — SPS/PPS for H.264, VPS/SPS/PPS for H.265 (see
  "H.265 (HEVC) demux" above) — in the same framed form
  `StreamParameters` carries, trimming 4-byte start-code residue so byte
  comparison against SDP-derived sets is exact; the recorder uses it to
  detect mid-stream configuration changes ([recording.md](recording.md)
  parameter rollover). Returns `None` unless every kind the codec
  requires is present — partial sets aren't a comparable configuration.
- **Invalid-frame gate.** A malformed access unit (`avc_to_annex_b`
  failure: bad NAL length, trailing bytes) is **skipped**, not fatal:
  each skip counts `falcon_ingest_invalid_frames_total{camera}` and
  `warn!`s with the consecutive count. Only
  `ingest.max_consecutive_invalid_frames` failures *in a row* (default
  30 — a dead stream, not a glitch) tear the session down by yielding the
  `InvalidFrame` error, handing the supervisor an ordinary
  reconnect-with-backoff. Any valid frame resets the run
  (`InvalidFrameGate`). Session/demux errors remain immediately fatal —
  the gate covers payload corruption only, so the recorder's contract
  (any yielded `Err` ends the recording) is unchanged: skippable errors
  never reach it.
- **Errors.** Classification prefers structure over prose
  (`map_stream_error`): the error's `source()` chain is walked for an
  `std::io::Error` first (→ `Disconnected`, with the io `ErrorKind` in
  the message); only when no io source exists does it fall back to
  substring-matching the rendered message
  (`message_indicates_disconnect`). Everything else maps to
  `StreamError::Rtsp`; clean teardown by the camera ends the stream
  (`None`). The supervisor treats all of these as "reconnect with
  backoff" — the split is diagnostic only.

### Talk-back (adr/0082)

`Speaker` (`falcon-ingest/src/talkback.rs`) sends audio to a camera, for
[`POST /api/cameras/{id}/talk`](../api/http.md#talk-back-adr0082). It is not
part of ingest: every utterance opens an RTSP session of its own, with the
camera's credentials, and ends it.

- `DESCRIBE` asks for `www.onvif.org/ver20/backchannel`. The first
  `a=sendonly` audio stream that takes G.711 at 8 kHz is set up, alone and
  over TCP whatever the camera's `transport`. Opening the session has
  `ingest.connect_timeout` in all.
- Samples are companded to µ-law or A-law and sent as 20 ms RTP packets in
  real time, then a quarter second of silence, so that a camera which
  buffers finishes the last word.
- The session's teardown is waited for, up to 2 s, before the next talker
  may start. That holds for a talk that is cut short or never begins, so an
  immediate retry after hanging up can be answered 409.

`testkit::SpeakerCamera` is the camera the tests talk to. **No real one has
been tried.**

### `SyntheticCameraIngest` — dev/test tooling

An in-memory generator, **not a production ingest**: it exists for tests,
`dev-noauth` runs, and benchmarks. It is selected only by an explicit
`synthetic://` camera URL ([../server/wiring.md](../server/wiring.md)
matrix — never as a fallback for an unknown scheme), and its cadence is
tuned by the URL's `fps`/`keyframe_every` query parameters, validated at
config load ([../configuration.md](../configuration.md)
`[cameras.<label>]`). Exact behavior (`ingest.rs`):

| Knob | Default |
|---|---|
| `keyframe_every` | 30 (frame `seq % n == 0` is a keyframe; clamped ≥ 1) |
| `frame_interval` | 33 ms |
| `total_frames` | `u32::MAX` (builder `with_total_frames` for finite tests) |
| reported size | 640×480, `framerate = 1000/interval_ms` |

`start` reports hardcoded H.264 parameters (one canned SPS and PPS NAL,
`ingest.rs:104-116`) and spawns a task feeding an
`mpsc::channel` of **capacity 64** (`ingest.rs:118`). Each payload is 11
bytes: `0x00000001` start code, ASCII `NAL`, then the 4-byte big-endian
sequence number (`synthetic_nal`, `ingest.rs:150-156`). `pts = dts` =
`seq × frame_interval`: media time, as a camera's RTP clock gives it, so
a loaded host that overshoots the pacing sleep delays delivery but never
moves a frame's PTS.

### `StreamError` taxonomy

All of `falcon-stream` shares one error enum
(`falcon-stream/src/error.rs:6-34`):

| Variant | Meaning / source |
|---|---|
| `Ingest(String)` | camera ingest failed (connect, auth, demux setup) |
| `Muxer(String)` | segment muxing failed |
| `Storage(StorageError)` | `#[from]` — see [../storage/interface.md](../storage/interface.md) |
| `Database(DbError)` | `#[from]` — see [../db/repositories.md](../db/repositories.md) |
| `Io(std::io::Error)` | `#[from]` |
| `Disconnected(String)` | camera dropped mid-stream (supervisor retries) |
| `Timeout { phase, after }` | an `[ingest]` timeout expired (`describe`/`setup`/`play`/`read`); supervisor retries with backoff |
| `InvalidFrame(&'static str)` | malformed access unit |
| `Rtsp(String)` | retina RTSP session error |
| `Shutdown` | cooperative shutdown; supervisor exits cleanly on it |

## Decisions

- **D1 — Annex-B access units at the trait boundary.** Every ingest
  yields whole Annex-B access units, whatever the wire format was. One
  canonical form keeps the recorder, tee, muxer, and CV decoder free of
  per-transport parsing; the fMP4 muxer does the single
  Annex-B→length-prefixed (AVCC/HVCC) conversion at the edge
  ([recording.md](recording.md) D-numbers).
  Rejected: passing raw RTP or length-prefixed NALs through and letting
  each consumer normalize.
- **D2 — `retina` for RTSP, in-process.** Pure-Rust RTSP/RTP client, no
  ffmpeg/gstreamer subprocess or C linkage for the ingest hop. Rejected:
  spawning `ffmpeg -i rtsp://…` per camera (opaque failure modes, per-camera
  process management, harder credential handling).
- **D3 — Keyframe detection by NAL type.** `is_keyframe` is derived from
  the access unit's NAL types (IDR/IRAP) via `h264-reader`, because the
  recorder's cut policy and the CV pipeline both key on it; guessing from
  frame size or RTP markers is unreliable. The rule is codec-symmetric:
  H.264 IDR (NAL type 5) and H.265 IRAP (NAL types 16..=23) are detected
  by the same mechanism, so `is_keyframe` means the same thing on both
  codecs and no consumer branches on codec to interpret it.
- **D4 — Reconnection lives in the supervisor.** `start` is one attempt;
  the ingest never loops. Backoff, health states, and restart metrics are
  the supervisor's ([supervision.md](supervision.md)), so every ingest
  implementation gets them for free.
- **D6 — Skip corrupt frames, bounded.** One corrupt access unit costs
  one frame if skipped, but a reconnect + recording rollover if fatal —
  so isolated corruption (RTP loss on UDP, camera encoder glitches) is
  absorbed. The bound exists because a stream yielding *only* garbage is
  indistinguishable from a broken session and must restart; consecutive
  (not cumulative) counting means a camera with occasional glitches never
  accumulates toward teardown. Rejected: unconditional skip (a
  permanently corrupt stream would record nothing forever while looking
  Healthy).
- **D5 — One error enum for the media pipeline.** `StreamError` spans
  ingest, muxing, storage, and DB rather than per-module enums; the
  supervisor only distinguishes `Shutdown` from everything else, so finer
  granularity would be ceremony. Scope note: this covers the frame path.
  The ONVIF control plane has different consumers with the opposite need
  (granular, typed failures) and its own `OnvifError`
  ([onvif.md](onvif.md) D4). Convention context:
  [../core/errors.md](../core/errors.md).
- **D7 — HTTP/MJPEG ingest is a permanent non-goal.** Falcon ingests
  `rtsp://` (production) and `synthetic://` (dev/test) and nothing else.
  Two independent reasons, either sufficient. First, ONVIF Profile S is
  the camera-integration boundary ([../architecture.md](../architecture.md)
  D7), and Profile S delivers media over RTSP — a camera Falcon is
  designed to support always exposes an RTSP URL, so an HTTP snapshot or
  `multipart/x-mixed-replace` MJPEG endpoint is never the *only* way in.
  Second, MJPEG is a sequence of independent JPEGs with no inter-frame
  prediction and no ISO-BMFF-fragmentable elementary stream; recording it
  as fMP4 or serving it over HLS would require transcoding to H.264,
  which [recording.md](recording.md) D6 forbids permanently. Supporting
  MJPEG therefore cannot be done without reopening a decision that is
  closed. This documents existing behavior rather than changing it:
  [../configuration.md](../configuration.md) already rejects `http://` and
  `https://` camera URLs at config load with the pinned message
  `camera.url scheme must be rtsp or synthetic`. Rejected: an
  MJPEG-to-H.264 transcoding shim for legacy cameras, and a
  snapshot-polling "pseudo-stream" ingest (no keyframe semantics, no PTS,
  and it would make `is_keyframe` and the cut policy meaningless).

## Assumptions

- **A1** — Cameras deliver whole access units per frame timestamp;
  fragmented NALs are reassembled by retina before Falcon sees them
  (architecture A2). This covers both RFC 6184 (H.264 STAP-A/FU-A) and
  RFC 7798 (H.265 AP/FU) packetization — Falcon never sees an RTP packet
  boundary on either codec.
- **A2** — `pts`/`dts` from an ingest are monotone non-decreasing within
  one `start`; the recorder's PTS-based segment timing depends on it
  ([recording.md](recording.md)).
- **A3** — A server camera's credentials are unsealed from its row
  before its chain starts; a missing master key leaves the camera
  `unhealthy`, never connecting anonymously.
- **A4** — `received_at` uses wall clock directly (`Timestamp::now()`), not the
  injected `Clock`; frame arrival times are not test-controlled
  (architecture A4 covers where determinism is required).
- **A5** — Camera video is H.264 or H.265, and both are equally
  supported; no ingest path, consumer, or config key assumes H.264. A
  camera offering neither (MJPEG-only, MPEG-4 Part 2, proprietary) is out
  of scope by D7 and fails at session setup rather than being adapted.
- **A6** — Audio, when present, is one stream per camera in one of AAC,
  Opus, or G.711 PCM, and is optional: every downstream component must
  behave correctly for a camera that never yields an audio frame, because
  that is the majority case (and, with Opus, the pinned-retina case — see
  "Audio demux").
- **A7** — A camera's audio codec and parameters are fixed for the
  lifetime of one `start`. Mid-stream audio reconfiguration is not
  detected and not rolled over; only *video* parameter changes trigger the
  recorder's rollover ([recording.md](recording.md)).

## Current deviations

None.
