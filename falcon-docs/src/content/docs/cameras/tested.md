---
title: "Tested cameras"
status: draft
---

**Owns:** the tested-camera data table (no source files)
**Related:** [../operations/camera-compatibility.md](../operations/camera-compatibility.md) (report format, hashing, anti-fraud rules, submission workflow), [../operations/host-setup.md](../operations/host-setup.md) (how codec and keyframe interval affect sizing), [../stream/ingest.md](../stream/ingest.md)

## Purpose

The data table. Every row corresponds to one `falcon camera-test` report
against one physical camera on one firmware version.

**Entries are added only through the verified submission workflow** in
[camera-compatibility.md](../operations/camera-compatibility.md): run the
CLI, attach the JSON to a pull request, a reviewer checks it against the
field contract and the consistency rules. Rows are never hand-authored
from a datasheet, a forum post, or a vendor claim, and a row without a
corresponding report in its merge commit is removed.

## Status

**There are no verified entries yet — and submissions are open.** The
tooling side is complete: the ONVIF client, the `falcon camera-test`
subcommand, the `falcon-camera-report/v1` schema, and the
`--verify` validator all exist
([camera-compatibility.md](../operations/camera-compatibility.md),
[../server/runtime.md](../server/runtime.md)). Rows appear only as
reports from real hardware are submitted and reviewed; none are seeded
from datasheets or simulations. The single row below is an
**illustrative example showing the column format — it is not a real
device and no such camera has been tested.**

## Table

| Manufacturer | Model | Firmware | Serial hash | Codec / profile | Resolution | FPS | Keyframe interval | Transport | Params | ONVIF profiles | PTZ | Audio | Status | Falcon version | Notes |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| _ExampleCorp_ ⚠️ **EXAMPLE ROW — NOT A REAL DEVICE** | _EC-2000_ | _V5.7.3_ | _3f2a91c4e7b05d18_ | _h264 / High 8-bit_ | _2560×1440_ | _20_ | _2.0 s (40 f)_ | _tcp_ | _in_band_ | _S, T_ | _no_ | _aac_ | _ok_ | _0.4.1_ | _Illustrative only. Shows the shape a merged row takes; delete on first real submission._ |

### Column meanings

Every column maps to a field of the `falcon-camera-report/v1` document
([camera-compatibility.md](../operations/camera-compatibility.md)):

| Column | Report field |
|---|---|
| Manufacturer, Model, Firmware | `device.manufacturer`, `.model`, `.firmware` (ONVIF `GetDeviceInformation`) |
| Serial hash | `device.serial_hash` — truncated domain-separated SHA-256; **never a cleartext serial** |
| Codec / profile | `stream.codec`, `stream.profile`, `stream.bit_depth` |
| Resolution, FPS | `stream.width`×`stream.height`, `stream.framerate` |
| Keyframe interval | `stream.keyframe_interval_seconds` (`stream.keyframe_interval_frames`) |
| Transport | `stream.transport` — the transport that actually worked |
| Params | `stream.parameter_sets` — `in_band` \| `sdp_only` \| `session_start` |
| ONVIF profiles | `onvif.profiles` |
| PTZ, Audio | `onvif.ptz`, `onvif.audio_codec` (or `no`) |
| Status | `result.status` — `ok` \| `degraded` \| `failed` |
| Falcon version | `falcon_version` that produced the report |
| Notes | `result.warnings` plus submitter prose |

Reading the table for a purchase decision, two columns carry more weight
than they look like they do:

- **Keyframe interval** above `max_segment_duration` (8 s) means Falcon
  cuts segments without a keyframe ([../stream/recording.md](../stream/recording.md)).
  Such cameras record, with a `degraded` status and a warning; prefer
  2–4 s if the camera lets you configure it.
- **Codec / profile** of `h264 / High10` forfeits NVDEC hardware decode
  entirely ([../cv/pipeline.md](../cv/pipeline.md)) and pushes CV decode
  onto the CPU, which is what bounds cameras per node
  ([../operations/host-setup.md](../operations/host-setup.md)).

## Current deviations

- **V1 — The table has no real entries.** No longer blocked on tooling:
  `falcon camera-test` and the report schema landed with S76
  ([camera-compatibility.md](../operations/camera-compatibility.md) V4 is
  the same residual, seen from the program side), and submissions are
  open. The table stays empty until the first report from a genuinely
  tested physical camera merges — entries are never fabricated, so this
  deviation is discharged by community hardware evidence, not by code.
  The example row is a format placeholder and must be deleted when the
  first verified submission merges.
