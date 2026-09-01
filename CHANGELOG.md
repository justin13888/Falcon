# Changelog

Notable changes to Falcon. Format based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); this project
follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html) and is
**pre-1.0**, so breaking changes may land in a minor release.

Falcon's design record lives in [`docs/`](docs/README.md) and its work
ledger in [`SLICES.md`](SLICES.md). This file is neither: it is the
operator-facing summary of what changed between releases, and it says what
does *not* work as plainly as what does.

## [Unreleased]

Nothing released yet — see below for what exists on `master`.

## History before the first release

Falcon has not cut a release. Development ran as nine numbered phases of
work slices (`S1`–`S77`, all landed), recorded in
[`SLICES.md`](SLICES.md). Summarised, in the order they were built:

- **Phases 1–2** — consistency, dead-code removal, and the correctness and
  API-contract fixes underneath everything else: real supervision, persisted
  event identity, a uniform pagination policy, real readiness checks, and
  per-camera retention.
- **Phase 3** — the production capabilities: RTSP ingest over `retina`, a
  hand-written fMP4 muxer, the keyframe tee, real H.264 keyframe decode, and
  model-gated ONNX object detection and face recognition.
- **Phase 4** — the shared test fixture crate, the stable toolchain pin, and
  deployment hygiene.
- **Phase 5** — productionization: failure hardening (disk watermark, boot
  integrity check), metrics completeness, operator runbooks, an ops UI, the
  benchmark harness, and MQTT with Home Assistant discovery.
- **Phase 6** — streaming robustness: per-camera keyframe broadcasters with
  a lag signal, explicit RTSP timeouts, tolerance for corrupt access units,
  mid-stream parameter-set rollover, a bounded deferred-write queue,
  fsync-on-close, orphaned-object reconciliation, and emergency eviction
  under disk pressure.
- **Phase 7** — reliability: a `healthcheck` subcommand and container
  liveness probing, SQLite `synchronous=FULL`, trusted-proxy client IP
  resolution with auth-failure telemetry, and a rate-limiting reverse proxy
  in the dev stack.
- **Phase 8** — media capability: H.265 ingest and passthrough remux, the
  decode-backend abstraction, motion gating v2 (decoded luma delta) with
  polygon zones, audio demux and passthrough recording, and sound-event
  classification.
- **Phase 9** — product surface: historical playback with VOD playlists and
  a timeline query, runtime camera lifecycle, the first-party web frontend
  with browser PKCE login, the ONVIF Profile S client, PTZ, and the
  `camera-test` compatibility program.

### Known not to work

Stated here rather than left to be discovered:

- **Hardware decode does not function.** The NVDEC seam, startup probe,
  backend selection, metrics and CUDA image all ship, but the decode session
  has no engine, so every deployment decodes on CPU
  ([cv/pipeline](docs/cv/pipeline.md) V4). Consequently **H.265 cameras are
  excluded from all CV analysis** — they record and stream normally.
- **Detection is inert without models.** Falcon ships no ONNX files; absent
  one, the affected detector falls back to a stub and warns loudly at
  startup ([cv/models](docs/cv/models.md)).
- **The tested-camera table is empty.** The tooling shipped; the reports
  have not ([cameras/tested](docs/cameras/tested.md)). PTZ and ONVIF have
  not been verified against real hardware.
- **Live latency is plain HLS**, not low-latency HLS.
- **Notification delivery is a pinned non-goal**, not a gap: Falcon emits
  events over MQTT and GraphQL subscriptions and delegates delivery to an
  automation platform ([philosophy](docs/philosophy.md) T1). A deployment
  without one gets events, not alerts.

[Unreleased]: https://github.com/justin13888/Falcon/compare/master...HEAD
