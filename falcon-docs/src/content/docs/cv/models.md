---
title: "Model store"
status: draft
---

**Owns:** `falcon-cv/src/model_store.rs`
**Related:** [detection.md](detection.md), [face.md](face.md), [pipeline.md](pipeline.md), [../server/wiring.md](../server/wiring.md), [../configuration.md](../configuration.md)

## Purpose

ONNX model weights are the one artefact Falcon executes but does not build:
a corrupted or swapped model file fails silently (bad detections) or worse.
`ModelStore` is the startup gate that resolves every configured model path
and verifies its SHA-256 before any ONNX Runtime session is constructed —
verification failure stops the server rather than letting it run on wrong
weights.

## Design

### API

- **`ModelHandle`** (`model_store.rs:17`): `path: PathBuf`, `size: u64`,
  `sha256: String` (lowercase hex, always computed). Possession of a
  `ModelHandle` is the proof-of-verification token: the ORT constructors
  (`OrtYoloDetector::load`, `ort_yolo.rs:62`; `OrtArcFaceEmbedder::load`,
  `ort_arcface.rs:53`; target `OrtRetinaFaceDetector`) accept a
  `&ModelHandle`, not a raw path.
- **`ModelStore::ensure(path, expected_sha256: Option<&str>) ->
  Result<ModelHandle, CvError>`** (`model_store.rs:30`), the only method:
  1. If `path` does not exist → `CvError::ModelNotFound`
     (`model_store.rs:35`).
  2. Stream the file through `Sha256` in **64 KiB** chunks
     (`model_store.rs:40`), accumulating the byte count; no size limit, no
     full-file buffering.
  3. If `expected_sha256` is `Some`, compare the computed lowercase-hex
     digest against `expected.to_ascii_lowercase()` (`model_store.rs:52`) —
     comparison is case-insensitive on the configured side, exact on the
     computed side. Mismatch → **fail closed** with `CvError::IntegrityFailed
     { path, expected, actual }` (`model_store.rs:55`); the caller
     (composition root) aborts startup.
  4. If `expected_sha256` is `None`, verification is skipped and an info log
     records the computed hash and that no check was configured
     (`model_store.rs:63`); on success with a check, "model integrity
     verified" is logged (`model_store.rs:61`).

### Config surface

Each model has a path key and an optional SHA-256 key (all under
[configuration.md](../configuration.md) ownership; pinned here because
`ensure` is their sole consumer):

| Model | Path key (default) | SHA-256 key | Pinned at |
|---|---|---|---|
| YOLO object detector | `detection.model_path` (`models/yolov8n.onnx`) | `detection.model_sha256` | `falcon-core/src/config.rs:298`, `config.rs:315` |
| Face detector | `face.detector_model_path` (`models/retinaface.onnx`) | `face.detector_model_sha256` | `config.rs:328`, `config.rs:345` |
| Face embedder | `face.embedder_model_path` (`models/arcface.onnx`) | `face.embedder_model_sha256` | `config.rs:331`, `config.rs:347` |

All three SHA-256 keys default to `None` (verification skipped — see D1).

### Position in the wiring (target)

`ModelStore::ensure` is the **single gate** through which the composition
root resolves every ONNX path: for each enabled model, wiring calls `ensure`
with the configured path + optional hash, and only a returned `ModelHandle`
is passed to the corresponding ORT constructor. If `ensure` fails with
`ModelNotFound` the wiring runs without that model, with a loud startup
warning: a missing object detector means no camera is analysed, and a
missing face or audio model falls back to its stub; if it fails with
`IntegrityFailed` startup aborts. That
selection policy is owned by [server/wiring.md](../server/wiring.md); the
contract owned here is that no ORT session is ever built from a path that
did not pass through `ensure`.

## Decisions

- **D1 — The SHA-256 is optional; absence skips verification.** Requiring a
  hash would make the out-of-box experience "download a model, then compute
  and paste its hash" — friction that pushes users to disable detection
  entirely. Instead, a missing hash logs the computed digest
  (`model_store.rs:63`) so operators can copy it into config after first
  boot. **Recommendation: always set `*_sha256` in production.** Rejected:
  mandatory hashes (onboarding friction), and hash-on-first-use pinning
  (TOFU adds state and a false sense of security).
- **D2 — Fail closed on mismatch.** A hash mismatch is never downgraded to a
  warning: wrong weights produce plausible-looking wrong output, which is
  worse than downtime for a surveillance system. Matches architecture D5
  (fail fast, restart whole).
- **D3 — Streaming hash, stateless store.** `ModelStore` is a unit struct
  (`model_store.rs:24`) — no cache, no registry, no download capability.
  Models are provisioned out-of-band onto the local filesystem
  (`falcon-cv` deliberately does not depend on `falcon-storage`,
  [architecture](../architecture.md)). Rejected: fetching models from object
  storage or HTTP at boot (supply-chain surface, and it couples CV to the
  storage stack).

## Assumptions

- **A1** — Model files live on the local filesystem and are readable by the
  server process; provisioning (volume mount, image layer, manual copy) is
  an operations concern ([operations/deployment.md](../operations/deployment.md)).
- **A2** — Model files are immutable while the process runs. `ensure` hashes
  the file and the ORT constructor re-opens it by path
  (`ort_yolo.rs:63`); a file swapped between those two reads defeats
  verification. Deployments must not rewrite model files under a running
  server.
- **A3** — SHA-256 collision resistance is sufficient integrity for this
  threat model (accidental corruption, wrong-file mistakes, casual
  tampering); this is not a signature scheme and does not authenticate the
  model's origin.
- **A4** — The ONNX Runtime shared library is present wherever a model is.
  A verified model is necessary but not sufficient: `ort` is `load-dynamic`
  and *panics* when `libonnxruntime` cannot be resolved, so a model without
  a runtime kills the process rather than degrading it. Every path that
  constructs an ORT-backed component therefore calls
  `falcon_cv::ensure_ort_runtime` first, converting that panic into a
  `CvError::OrtRuntimeMissing` startup abort that names the search path.
  The check is deliberately scoped to model-present paths only — a
  deployment with no models runs no ORT session and must not be made
  to depend on a runtime it never touches. Provisioning the runtime is an
  operations concern like A1
  ([operations/deployment.md](../operations/deployment.md)).

## Current deviations

None.
