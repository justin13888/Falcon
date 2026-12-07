---
title: "Tested cameras"
status: draft
---

One row per `falcon-camera-report/v2` document: one physical camera, one
firmware version, one `falcon camera doctor` run. The report format is
[camera report v2](../reference/camera-report-v2.md); how a report becomes
a row is [the submission workflow](../operations/camera-compatibility.md#submission-workflow).

Rows come only from submitted reports that `falcon camera verify` accepts,
never from a datasheet, a forum post or a vendor claim. A row whose report
is not attached to the change that added it is removed.

## Table

No camera has been tested yet.

| Manufacturer | Model | Firmware | Serial hash | Codec | Resolution | FPS | Bitrate | Keyframe interval | B-frames | Parameter sets | Transport | Substream | Analysis | Recorded | Inference | ONVIF | Events | Audio | Verdict | Falcon | Codes |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |

## Columns

Each column is copied from one report field; nothing is edited by hand.
`—` stands for a `null` (not measured).

| Column | Report field |
| --- | --- |
| Manufacturer, Model, Firmware | `device.manufacturer`, `device.model`, `device.firmware` |
| Serial hash | `device.serial_hash`, never a cleartext serial |
| Codec | `main.codec` `main.profile` `main.bit_depth`-bit |
| Resolution | `main.width`×`main.height` |
| FPS | `main.framerate` |
| Bitrate | `main.bitrate_kbps` kbit/s |
| Keyframe interval | `main.keyframe_interval_seconds` s (`main.keyframe_interval_frames` frames) |
| B-frames | `main.b_frames` |
| Parameter sets | `main.parameter_sets`: `in_band`, `sdp_only` or `session_start` |
| Transport | `main.transport`: `tcp` or `udp` |
| Substream | `sub.codec` `sub.width`×`sub.height` @ `sub.framerate`; `none` when `sub` is `null` |
| Analysis | `analysis.source` (`substream` or `main_keyframes`) and `analysis.codec`; `—` when `analysis` is `null` |
| Recorded | `record.fragments_verified`/`record.fragments` fragments, `record.unaligned_fragments` unaligned; `—` when `record` is `null` |
| Inference | `inference.detector` on `inference.provider`; `—` when `inference` is `null` |
| ONVIF | `onvif.profiles`; `—` when `onvif.reachable` is `false` |
| Events | `onvif.events` |
| Audio | `onvif.audio_codec`, or `no` when `onvif.audio` is `false` |
| Verdict | `verdict`: `pass`, `warn` or `fail` |
| Falcon | `falcon_version`, `recorded_at` date |
| Codes | `codes` of every `warn` and `fail` entry in `checks` |

`main.url`, `sub.url`, `device.hardware_id`, `onvif.device_service`, the
snapshot size and the motion counts stay in the attached report: they
describe the run, not the camera. There is no notes column: quirks, broken
firmware and non-default `CameraConfig` settings live in the camera report
issue or PR the row came from.

Two columns decide a purchase more than they look:

- **Keyframe interval** above `max_segment_duration` (8 s) records with
  `warn` `keyframe_interval_exceeds_max_segment_duration`. Prefer 2–4 s.
- **Analysis** needs H.264 (adr/0013). An H.265 main stream needs an
  H.264 substream, or analysis is impossible.

## Lab

Lab: TBD. The maintainer's test cameras and the setup they are tested on
are listed here once supplied.
