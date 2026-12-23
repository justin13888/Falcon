---
title: "Camera compatibility probe"
status: draft
---

**Owns:** `falcon-stream/src/probe.rs`, `falcon-stream/src/probe/*.rs`
**Related:** [../reference/camera-report-v2.md](../reference/camera-report-v2.md) (the `falcon camera doctor` CLI that drives it), [../operations/camera-compatibility.md](../operations/camera-compatibility.md) (the report document the observations feed), [ingest.md](ingest.md) (`CameraIngest`, the frame contract), [onvif.md](onvif.md) (`OnvifClient`), [recording.md](recording.md) (the segment-cut rule the estimate mirrors)

## Purpose

The observation half of `falcon camera doctor`: characterize a live stream
and read a device's ONVIF identity, as plain data. The probe knows nothing
about the report document — assembly, serial hashing, redaction, and exit
codes live in the CLI ([../reference/camera-report-v2.md](../reference/camera-report-v2.md)) — so
both probes are testable hermetically against the synthetic ingest and a
mock ONVIF server.

## Design

### Stream probe

`probe_stream(&dyn CameraIngest, deadline) -> Result<StreamObservation,
StreamError>` (`falcon-stream/src/probe.rs`) drives any ingest — the
production retina ingest or the synthetic one — and reads frames until it
has seen **two keyframes** or the deadline expires, whichever is first
(the two-keyframe stop rule is pinned by
[../server/runtime.md](../server/runtime.md)). The deadline covers the
whole probe including RTSP setup; expiry before any frame is the error it
was, expiry after is a valid (thin) observation.

`StreamObservation` carries: codec; profile + luma bit depth parsed from
the SPS (`probe/sps.rs` — `h264-reader` for H.264, a minimal hand-rolled
Exp-Golomb read of the SPS prefix for H.265, both returning `None` on any
structural surprise rather than guessing); width/height and SDP framerate
from the session parameters; measured framerate and mean bitrate over the
observed span; the keyframe interval in frames and seconds (`None` with
fewer than two keyframes); every keyframe PTS; and the parameter-set
location.

Parameter-set classification (`stream.parameter_sets` in the report) is
evidence-based: in-band sets on any keyframe after the first ⇒ `in_band`;
on the first keyframe only, with a later keyframe observed without them ⇒
`session_start`; never in-band but present in the SDP ⇒ `sdp_only`;
no sets anywhere ⇒ unclassified (`None`). A single-keyframe window cannot
distinguish `in_band` from `session_start` and deliberately falls through
to the SDP evidence rather than over-claim.

### ONVIF probe

`probe_onvif(&mut OnvifClient) -> Result<OnvifObservation, OnvifError>`:
`GetDeviceInformation` is load-bearing — its failure fails the probe,
because without it no `device.*` report field can be populated
([../operations/camera-compatibility.md](../operations/camera-compatibility.md)
anti-fraud rule 2). The auxiliary calls degrade to absent data plus a
machine warning each: `GetCapabilities` (service endpoints,
`onvif_capabilities_unavailable`), `GetScopes` (profile letters,
`onvif_scopes_unavailable`), `GetProfiles` (audio encoder presence and
codec, `onvif_media_profiles_unavailable`).

Profile letters come from the device's `onvif://www.onvif.org/Profile/…`
scopes: `Streaming` maps to `S`, single-letter scopes pass through
uppercased, anything else is skipped — the field reports what the device
answered for, nothing inferred.

## Decisions

- **D1 — Stop at the second keyframe, not the full deadline.** Two
  keyframes fully determine the interval, which is the observation the
  deadline exists to buy; holding the session longer taxes the camera and
  the operator for marginally better bitrate averaging. The deadline is
  the ceiling, not the target.
- **D2 — Parameter-set classification never over-claims.** Each label
  requires evidence that *disproves* the alternatives (see the matrix
  above); ambiguity degrades toward the weaker claim. A wrong `in_band`
  label would tell an operator a mid-stream join is safe when it is not.
- **D3 — `GetDeviceInformation` is the only mandatory ONVIF call.** The
  report's anti-fraud story rests on machine-read device identity;
  capabilities, scopes, and audio are enrichment. Failing the whole probe on a missing
  optional service would reject exactly the quirky-but-working devices
  the compatibility list exists to record.

## Assumptions

- **A1** — The ingest's `is_keyframe` flag is trustworthy
  ([ingest.md](ingest.md) D3 derives it from NAL types, never RTP
  markers).
- **A2** — Real-hardware validation is outstanding, as for the ONVIF
  client itself ([onvif.md](onvif.md) A3): the probe is verified against
  the synthetic ingest, scripted streams, and mock SOAP only.

## Current deviations

None. The module is new in S76 and matches this document.
