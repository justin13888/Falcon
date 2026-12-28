---
title: "Testing"
status: draft
---

`mise run test` runs everything that needs no outside service but one: the
PostgreSQL tests start a server in Docker or Podman.

- **Hermetic.** nextest runs each test in its own process. Rely on no shared
  state, no order and no residue. Never hide a flake behind a retry.
- **A bug fix starts with a test that fails.**
- **A feature asserts its decisions**, with property tests where a rule holds
  over a range.
- **In memory** where possible: `Pool::connect_in_memory_for_tests()` for the
  database, `OpendalStorage::memory()` for footage, `testkit::TestClock` for
  time.
- **Mocks** of a crate's traits are behind its `mocks` feature.
- Fixtures that several crates need are in `testkit`: a fake RTSP camera, an OIDC
  issuer, PostgreSQL, configuration builders.
- Examples under `examples/` show what would surprise somebody new.

## Fuzzing

`mise run fuzz` feeds broken input to everything of ours that reads what a
camera sends: H.264 and H.265 parameter sets and frames, AAC configuration,
and ONVIF answers. It runs every night. `fuzz/seeds/` has real input to start
from. **Turn a crash it finds into a unit test**, then fix it.

A new parser of camera data needs a target in `fuzz/fuzz_targets/`. RTSP and
SDP are read by `retina`, and video is decoded by OpenH264; neither is fuzzed
here.

## End to end

Not part of `mise run check`. CI runs them on `master` or for a release.

| Task | Proves | Needs |
| --- | --- | --- |
| `e2e:live` | live view is within 2 s of the camera for 95% of frames | a browser, which it installs |
| `e2e:mediamtx` | `falcon camera doctor` judges real RTSP streams right | ffmpeg |
| `e2e:compose` | the web app on the compose stack, from setup to an export | Docker or Podman |
| `e2e:kind` | the Helm chart installs, and records | Docker |
| `bench:cpu-budget` | [the sizing target](benchmarks.md) | ffmpeg, taskset, ONNX Runtime |

## CI

| When | Runs |
| --- | --- |
| Pull request | what `mise run check` does and the web app's screens (`mise run ui:e2e`), skipping what the change cannot reach |
| `master` | that in full, plus every feature combination, coverage, the image, the chart and `cargo-deny` |
| Release pull request | that, plus arm64 images, the CPU budget and the end-to-end tests |
| Every night | benchmarks, and 10 minutes of each fuzz target |

`mise run features:check` and `mise run coverage` run the slow parts locally.
