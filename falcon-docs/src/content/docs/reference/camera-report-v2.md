---
title: "Camera report v2"
status: draft
---

`falcon camera doctor` runs one camera through Falcon's own pipeline and
writes a `falcon-camera-report/v2` document. `falcon camera verify
<report.json>` checks one. Decision: [ADR 0048](/developer/decisions/0048-camera-doctor-and-the-camera-report-v2/).

## Running it

```bash
CAM_PW=… falcon camera doctor \
  --url rtsp://cam.local/Streaming/Channels/101 \
  --sub-url rtsp://cam.local/Streaming/Channels/102 \
  --user admin --password-env CAM_PW \
  --output report.json
```

| Flag | Default | Meaning |
| --- | --- | --- |
| `--url` | required | Main (recorded) stream. Inline `user:pass@` (percent-encoded) signs in to RTSP and ONVIF. |
| `--sub-url` | none | Analysis substream. Without it, main-stream keyframes are analysed, as the server does. |
| `--user`, `--password-env` | none | RTSP and ONVIF credentials; the password is read from the named variable. They win over inline ones. With neither, ONVIF is probed anonymously, and a device that requires a login warns `onvif_unreachable`. |
| `--transport` | `tcp` | `tcp` or `udp`. |
| `--timeout` | 15 | Seconds for each stream to open and characterise itself. |
| `--record-seconds` | 30 | Seconds recorded through the recorder; `0` skips the stage. |
| `--analysis-seconds` | 5 | Seconds of the analysis source decoded. |
| `--model` | none | YOLO ONNX model for one inference pass. Needs ONNX Runtime, which the static binary cannot load. |
| `--onvif`, `--no-onvif` | `http://{host}/onvif/device_service` | ONVIF device service, or skip ONVIF. |
| `--events-seconds` | 5 | Seconds a pull-point subscription is held. |
| `--snapshot` | none | Where to write the JPEG still. It is never part of the report. |
| `--output` | stdout | Where to write the report. |

No Falcon configuration file is read. Logs go to stderr.

Exit status: `0` pass, `3` warn, `2` fail, `1` usage error. The report is
written for all three verdicts.

The static `x86_64`/`aarch64` musl `falcon` from each release runs it;
`mise run build:static` builds one locally.

## Stages

1. Main and substream: RTSP DESCRIBE/SETUP/PLAY, codec, profile, frame
   rate, bitrate, keyframe interval and where parameter sets travel.
2. Record: the server's recorder writes the main stream into a chunk store
   and fragment index in a temporary directory. Every fragment is read back
   through the index and demuxed; for H.264 the first keyframe-aligned
   fragment is decoded. B-frames are detected on the same frames.
3. Analysis, at the same time: the analysis source is decoded on the CPU,
   sampled at 5 fps for motion regions, and its last picture encoded as a
   JPEG still.
4. Inference: one pass over the motion regions of an analysed picture, or
   the whole picture when it had none.
5. ONVIF: `GetDeviceInformation`, capabilities, scopes and profiles, then a
   pull-point subscription.

## Verdict

Each check is `pass`, `warn`, `fail` or `skip`. `fail`: Falcon cannot
record the camera. `warn`: it records with something degraded. `skip`: the
check did not run and does not count. The verdict is the worst check.

| Check | Fails or warns with |
| --- | --- |
| `rtsp_main` | fail `rtsp_main_failed` |
| `codec` | warn `framerate_unknown`, `parameter_sets_unclassified`, `h264_high_bit_depth` |
| `gop` | fail `no_keyframes`; warn `keyframe_interval_unknown`, `keyframe_interval_exceeds_max_segment_duration` (> 8 s) |
| `b_frames` | warn `b_frames_present` |
| `rtsp_sub` | warn `substream_missing`, `rtsp_sub_failed` |
| `analysis_source` | warn `substream_not_h264`, `analysis_on_main_keyframes`, `analysis_impossible_main_h265`, `analysis_source_unavailable` |
| `record` | fail `no_fragments_recorded`, `init_segment_unreadable`, `fragments_unreadable`, `recorded_footage_undecodable`, `record_failed`, `record_setup_failed`; warn `fragments_not_keyframe_aligned` |
| `decode` | warn `decode_failed`, `decode_errors`, `analysis_source_failed` |
| `motion` | warn `motion_not_evaluated` |
| `inference` | warn `inference_runtime_unavailable`, `model_unreadable`, `model_load_failed`, `inference_failed`; skip `no_model` |
| `snapshot` | warn `snapshot_unavailable` |
| `onvif_device` | warn `onvif_unreachable` or an auxiliary-call warning; skip `onvif_skipped` |
| `onvif_events` | warn `onvif_events_unsupported`, `onvif_events_failed` |

Analysis needs H.264 (adr/0013): an HEVC main stream with an H.264
substream passes; an HEVC substream, or an HEVC main stream with none,
warns that analysis is impossible.

## Document

```json
{
  "schema": "falcon-camera-report/v2",
  "falcon_version": "0.1.0",
  "recorded_at": "2026-12-07T12:00:00Z",
  "verdict": "warn",
  "device": { "manufacturer": "…", "model": "…", "firmware": "…", "hardware_id": "…", "serial_hash": "873d556a879fd0dc" },
  "main": { "url": "rtsp://<redacted>/Streaming/Channels/101", "transport": "tcp", "reachable": true,
            "codec": "h265", "profile": "Main", "bit_depth": 8, "width": 2560, "height": 1440,
            "framerate": 20.0, "bitrate_kbps": 4096, "keyframe_interval_frames": 40,
            "keyframe_interval_seconds": 2.0, "parameter_sets": "in_band", "b_frames": false },
  "sub": { "url": "rtsp://<redacted>/Streaming/Channels/102", "…": "same fields; b_frames is null" },
  "record": { "requested_seconds": 30, "media_seconds": 30.0, "frames": 600, "keyframes": 15,
              "recordings": 1, "fragments": 15, "chunks": 1, "init_ok": true, "fragments_verified": 15,
              "samples": 600, "unaligned_fragments": 0, "decoded_pictures": null },
  "analysis": { "source": "substream", "codec": "h264", "frames_fed": 75, "frames_decoded": 75,
                "decode_errors": 0, "width": 640, "height": 360, "frames_sampled": 25,
                "motion_frames": 3, "max_regions": 1,
                "snapshot": { "width": 640, "height": 360, "jpeg_bytes": 21034 } },
  "inference": null,
  "onvif": { "reachable": true, "device_service": "http://<redacted>/onvif/device_service",
             "profiles": ["S", "T"], "audio": false, "audio_codec": null,
             "events": true, "motion_notifications": 0 },
  "checks": [ { "id": "rtsp_main", "status": "pass", "codes": [], "detail": null }, "…13 in all" ]
}
```

- Every field is always present; unknown fields are refused.
- `null` means not measured: an unreachable stream, a stage that did not
  run, ONVIF not reached. `record`, `analysis` and `inference` are `null`
  unless their stage finished.
- `checks` holds each of the 13 checks once, in the table's order.
  `detail` is the redacted underlying error.

## Redaction

Always on. Nothing in a report identifies the site or unlocks the camera:

- URLs keep scheme and path: `rtsp://<redacted>/path`, with
  `?<redacted>` for a query.
- Every host, `host:port`, user name, password and query the run saw,
  raw and percent-decoded, is replaced with `<redacted>` in error details.
  So is every endpoint an ONVIF device advertised (service XAddrs, the
  pull point), and what an error can quote that the run never learnt: the
  authority and query of any URL in it (and that host wherever else the
  detail names it), and every IPv4 and IPv6 literal, the operator's own
  address in an RTSP error included.
- Serials are published only as `serial_hash`: the first 16 hex digits of
  `SHA-256("falcon-camera-serial-v1" ‖ manufacturer ‖ 0x00 ‖ model ‖ 0x00 ‖ serial)`,
  unchanged from v1.
- The JPEG still is written only to `--snapshot`; the report holds its
  size alone.

## Verify

`falcon camera verify` refuses a document whose schema, field set or
enums differ, whose verdict does not follow from its checks, that misses
or repeats a check, carries an unredacted URL or a serial in place of its
hash, has device fields that disagree with `onvif.reachable`, or whose
keyframe interval disagrees with its frame count and frame rate.
