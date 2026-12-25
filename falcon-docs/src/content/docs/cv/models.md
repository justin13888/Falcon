---
title: "Model store"
status: draft
---

**Owns:** `falcon-vision/src/model_store.rs`, `falcon-cli/src/models.rs`, `deploy/models.manifest.toml`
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
| YOLO object detector | `detection.model_path` (`models/yolo11n.onnx`) | `detection.model_sha256` | `falcon-core/src/config.rs` `DetectionConfig` |
| Face detector | `face.detector_model_path` (`models/scrfd-500m.onnx`) | `face.detector_model_sha256` | `config.rs` `FaceConfig` |
| Face embedder | `face.embedder_model_path` (`models/arcface-mbf.onnx`) | `face.embedder_model_sha256` | `config.rs` `FaceConfig` |
| Plate detector | `plates.detector_model_path` (`models/plate-detector.onnx`) | `plates.detector_model_sha256` | `config.rs` `PlateConfig` |
| Plate reader | `plates.reader_model_path` (`models/plate-reader.onnx`) | `plates.reader_model_sha256` | `config.rs` `PlateConfig` |
| Event search, pictures | `search.image_model_path` (`models/clip-image.onnx`) | `search.image_model_sha256` | `config/search.rs` `SearchConfig` |
| Event search, text | `search.text_model_path` (`models/clip-text.onnx`) | `search.text_model_sha256` | `config/search.rs` `SearchConfig` |
| Event search, vocabulary | `search.vocabulary_path` (`models/clip-vocabulary.txt`) | `search.vocabulary_sha256` | `config/search.rs` `SearchConfig` |
| Event descriptions, pictures | `descriptions.vision_model_path` (`models/smolvlm-vision.onnx`) | `descriptions.vision_model_sha256` | `config/descriptions.rs` `DescriptionConfig` |
| Event descriptions, tokens | `descriptions.embeddings_model_path` (`models/smolvlm-embeddings.onnx`) | `descriptions.embeddings_model_sha256` | `config/descriptions.rs` `DescriptionConfig` |
| Event descriptions, sentence | `descriptions.decoder_model_path` (`models/smolvlm-decoder.onnx`) | `descriptions.decoder_model_sha256` | `config/descriptions.rs` `DescriptionConfig` |
| Event descriptions, vocabulary | `descriptions.vocabulary_path` (`models/smolvlm-vocabulary.json`) | `descriptions.vocabulary_sha256` | `config/descriptions.rs` `DescriptionConfig` |

All SHA-256 keys default to `None` (verification skipped — see D1).

### Pinned models and `falcon models fetch` (adr/0055)

`deploy/models.manifest.toml`, compiled into the binary, pins each default
model: installed file, SHA-256 and size, license, whether it is bundled,
and an upstream release URL with the digest of the bytes there (plus the
zip member and the zip's size when the source is an archive).

| Name | File | Source | License | Bundled |
|---|---|---|---|---|
| `yolo11n` | `yolo11n.onnx` | Ultralytics `assets` v8.3.0, FP32, dynamic batch and side | AGPL-3.0 | yes |
| `scrfd-500m` | `scrfd-500m.onnx` | InsightFace v0.7 `buffalo_sc.zip` `det_500m.onnx` | non-commercial research | no |
| `arcface-mbf` | `arcface-mbf.onnx` | InsightFace v0.7 `buffalo_sc.zip` `w600k_mbf.onnx` | non-commercial research | no |
| `plate-detector` | `plate-detector.onnx` | open-image-models `yolo-v9-t-256-license-plates-end2end.onnx` | MIT | no: plates are off by default |
| `plate-reader` | `plate-reader.onnx` | fast-plate-ocr `cct_xs_v2_global.onnx` | MIT | no: plates are off by default |
| `clip-image` | `clip-image.onnx` | Xenova `clip-vit-base-patch32` `vision_model_fp16.onnx` | MIT | no: search is off by default |
| `clip-text` | `clip-text.onnx` | the same export's `text_model_fp16.onnx` | MIT | no: search is off by default |
| `clip-vocabulary` | `clip-vocabulary.txt` | the same export's `merges.txt` | MIT | no: search is off by default |
| `smolvlm-vision` | `smolvlm-vision.onnx` | Hugging Face `SmolVLM-256M-Instruct` `vision_encoder_quantized.onnx` | Apache-2.0 | no: descriptions are off by default |
| `smolvlm-embeddings` | `smolvlm-embeddings.onnx` | the same export's `embed_tokens_quantized.onnx` | Apache-2.0 | no: descriptions are off by default |
| `smolvlm-decoder` | `smolvlm-decoder.onnx` | the same export's `decoder_model_merged_quantized.onnx` | Apache-2.0 | no: descriptions are off by default |
| `smolvlm-vocabulary` | `smolvlm-vocabulary.json` | the same export's `vocab.json` | Apache-2.0 | no: descriptions are off by default |

How often the plate models are right, and on what they were measured, is in
[ADR 0080](/developer/decisions/0080-read-licence-plates-on-tracked-vehicles-stored/).

`falcon models fetch [--dir models] [--model NAME]... [--all] [--manifest
PATH]` (`falcon-cli/src/models.rs`):

1. No `--model` and no `--all` selects the bundled models, the image's set.
2. A target already holding the pinned digest is reported `verified`;
   nothing is downloaded.
3. Otherwise the source is downloaded (`https`, `http` or `file`), capped at
   the pinned size (the archive's own for an archive), and its digest checked before anything is read from it.
   An archive is downloaded once per run.
4. The model's size and digest are checked, then it is written to a hidden
   `.<file>.partial`, synced and renamed over the target (`installed`, or
   `replaced` when other bytes were there).
5. Any failure exits nonzero; the target keeps whatever it held before.

The INT8 320 detector adr/0012 chose is not published upstream; until
issue 116 pins one, the FP32 `yolo11n` runs at `detection.input_size` 320.

### Position in the wiring (target)

`ModelStore::ensure` is the **single gate** through which the composition
root resolves every ONNX path: for each enabled model, wiring calls `ensure`
with the configured path + optional hash, and only a returned `ModelHandle`
is passed to the corresponding ORT constructor. If `ensure` fails with
`ModelNotFound` the wiring runs without that model, with a loud startup
warning: a missing object detector means no camera is analysed, a missing face model
that no face is matched or enrolled, and a missing audio model falls back to
its stub; if it fails with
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
  worse than downtime for a surveillance system. Boot fails fast
  (architecture D5).
- **D3 — Streaming hash, stateless store.** `ModelStore` is a unit struct
  (`model_store.rs:24`) — no cache, no registry, no download capability.
  Downloading is the operator's explicit `falcon models fetch`, never the
  server's ([architecture](../architecture.md)). Rejected: fetching models
  from object storage or HTTP at boot (supply-chain surface, and network on
  every replica's boot path).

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
