---
title: "Object detection"
status: draft
---

**Owns:** `falcon-cv/src/detector.rs`, `falcon-cv/src/ort_yolo.rs`, `falcon-cv/src/coco.rs`, `falcon-cv/src/image_ops.rs`, `falcon-cv/tests/ort_yolo_inference.rs`
**Related:** [pipeline.md](pipeline.md), [models.md](models.md), [face.md](face.md), [../server/wiring.md](../server/wiring.md), [../configuration.md](../configuration.md)

## Purpose

Defines the object-detection contract consumed by the
[detection scheduler](pipeline.md) — the `ObjectDetector` trait, its geometry
and label vocabulary — and the production implementation: a YOLOv8 ONNX model
run through ONNX Runtime (`ort`), including the exact pre/post-processing that
makes its outputs comparable across exports.

## Design

### Geometry and result types

- **`BoundingBox`** (`detector.rs:11`): axis-aligned box in **source-image
  pixel coordinates, origin top-left**, invariant `xmin <= xmax`,
  `ymin <= ymax`. `as_array()` yields `[xmin, ymin, xmax, ymax]`
  (`detector.rs:20`) — the layout persisted in event rows and sent over
  GraphQL. `iou()` returns intersection-over-union, `0.0` when the union is
  empty (`detector.rs:31`).
- **`Detection`** (`detector.rs:44`): `label: String`, `confidence: f32`,
  `bbox: BoundingBox`.

### The `ObjectDetector` trait (`detector.rs:52`)

| Method | Contract |
|---|---|
| `async detect(image) -> Result<Vec<Detection>, CvError>` | inference on one RGB frame; results already filtered by the impl's own confidence threshold |
| `labels() -> &[&'static str]` | stable list of every label the impl can emit (logging/introspection) |
| `name() -> &'static str` | stable metrics label (`falcon_cv_detect_seconds{detector=…}`) |

A `MockObjectDetector` is generated under the `mocks` feature
(`detector.rs:50`).

### Label vocabulary (`coco.rs`)

`COCO_CLASSES` (`coco.rs:4`) pins the 80 COCO class names in YOLOv8/YOLOX
output order (`person` = index 0 … `toothbrush` = index 79).
`label_for_class(idx)` returns `"unknown"` for out-of-range indices
(`coco.rs:90`). `categorize(label)` maps labels onto `LabelCategory`
(`coco.rs:96`) for API-side filtering:

| Category | Labels |
|---|---|
| `Person` | `person` |
| `Vehicle` | `bicycle`, `car`, `motorcycle`, `airplane`, `bus`, `train`, `truck`, `boat` |
| `Animal` | `bird`, `cat`, `dog`, `horse`, `sheep`, `cow`, `elephant`, `bear`, `zebra`, `giraffe` |
| `Other` | everything else, including `"unknown"` |

### `OrtYoloDetector` — the production implementation

Constructed via `OrtYoloDetector::load(&ModelHandle, YoloConfig)`
(`ort_yolo.rs:62`); the `ModelHandle` must come from
`ModelStore::ensure` ([models.md](models.md)) so integrity is checked before
a session is built. `YoloConfig` defaults (`ort_yolo.rs:36`):

| Parameter | Default | Meaning |
|---|---|---|
| `input_size` | 640 | square network input side |
| `confidence_threshold` | 0.45 | min best-class score to keep a raw prediction (`ort_yolo.rs:164`) |
| `iou_threshold` | 0.5 | per-class NMS suppression threshold (`ort_yolo.rs:199`) |
| `max_detections` | 300 | global cap after NMS, highest confidence first (`ort_yolo.rs:212`) |

**Preprocessing** (`image_ops.rs`):

1. Letterbox to `640×640` (`image_ops.rs:14`): `scale = min(640/w, 640/h)`
   (`image_ops.rs:16`), resize with the `Triangle` filter
   (`image_ops.rs:19`), paste centered onto a canvas filled with
   `Rgb(114, 114, 114)` (`image_ops.rs:21`), pads `pad_x = (640-new_w)/2`,
   `pad_y = (640-new_h)/2` (`image_ops.rs:22`).
2. Tensorize to `(1, 3, 640, 640)` f32, RGB channel order, CHW layout,
   values normalized to `[0, 1]` by `x/255` (`image_ops.rs:36`).

**Inference & concurrency:** the ONNX session lives in a
`parking_lot::Mutex<Session>` shared via `Arc` (`ort_yolo.rs:47`); each
`detect` call clones the handle and runs inference inside
`tokio::task::spawn_blocking` (`ort_yolo.rs:82`) — see D1. A panic in the
blocking task surfaces as `CvError::Scheduler` (`ort_yolo.rs:96`).

**Postprocessing** (`ort_yolo.rs:110`):

- Output shape is auto-detected as `(1, 84, 8400)` *or* `(1, 8400, 84)`
  (`ort_yolo.rs:129`); any other shape is a `CvError::Scheduler` error. The
  84 attributes are `cx, cy, w, h` + 80 class scores (no separate
  objectness).
- Per prediction: take the arg-max class score over the 80 classes
  (`ort_yolo.rs:157`); drop if below `confidence_threshold`; convert center
  format to corners `xmin = cx - w/2` … (`ort_yolo.rs:167`).
- Un-letterbox each box back to source coordinates:
  `(v - pad)/scale`, then clamp each coordinate to `[0, src_dim - 1]`
  (`image_ops.rs:63`, clamps at `image_ops.rs:73`).
- **Per-class NMS**: group by label, sort descending by confidence, greedily
  drop any candidate whose IoU with an already-kept box of the same class is
  `>= iou_threshold` (`ort_yolo.rs:184`).
- Sort the surviving set by confidence and truncate to `max_detections`
  (`ort_yolo.rs:207`).

`labels()` returns `COCO_CLASSES`; `name()` is `"ort-yolo"`
(`ort_yolo.rs:100`).

### `StubObjectDetector`

Returns a canned `Vec<Detection>` ignoring the image (`detector.rs:71`);
`labels()` = `["person", "car", "dog"]`, `name()` = `"stub"`. Role: tests,
and the empty detector of the motion gates' keyframe decode pump, which runs
no analysis. It is **never** a fallback for a missing model.

### Missing model disables analysis

When `detection.enabled = true` but `detection.model_path` does not exist
(`CvError::ModelNotFound`), wiring selects no detector: there is no analysis
rig, so no camera is analysed, and no detection or face events are produced.
The server logs one loud startup `WARN` (`OBJECT DETECTION DISABLED`) naming
the missing path. Recording, live view and motion-gated recording are
unaffected. An integrity failure (`IntegrityFailed`) still aborts startup
([models.md](models.md)). The selection logic is owned by the Object
detector row of
[server/wiring.md](../server/wiring.md#the-implementation-selection-matrix);
the contract on this side is that `OrtYoloDetector::load` accepts any
verified `ModelHandle` and fails with `CvError` (never panics) on a bad
model.

## Decisions

- **D1 — Single in-flight inference per detector.** The session sits behind a
  `Mutex` and calls serialize (`ort_yolo.rs:47`, `ort_yolo.rs:83`); the lock
  is held inside `spawn_blocking` so the async runtime is never blocked.
  Keyframe cadence (~1 per camera per few hundred ms) makes serialized
  inference sufficient, and it bounds memory (one set of activations).
  Rejected: a session pool (needless memory at this scale) and `ort`'s
  concurrent-run API (harder to reason about CPU contention with the
  recorder).
- **D2 — Letterbox with Ultralytics constants.** `Rgb(114,114,114)` fill and
  centered padding replicate the YOLOv8 training-time preprocessing, keeping
  accuracy parity with reference implementations. Rejected: stretch-resize
  (distorts aspect ratio, measurably hurts detection).
- **D3 — Auto-detect output layout.** YOLOv8 ONNX exports differ in whether
  attributes or predictions come second; detecting `(1,84,8400)` vs
  `(1,8400,84)` at run time (`ort_yolo.rs:129`) lets users drop in any
  standard export without a config knob. Rejected: a config flag (one more
  thing to get wrong).
- **D4 — Per-class NMS.** Suppression only applies within a label
  (`ort_yolo.rs:184`), so an overlapping person and dog both survive.
  Rejected: class-agnostic NMS (suppresses legitimate co-located objects).
- **D5 — Detector-level threshold mirrors the scheduler default.** Both the
  detector (`ort_yolo.rs:39`) and the scheduler's `min_confidence`
  (`config.rs:317`) default to 0.45; the detector filter cuts postprocessing
  cost, the scheduler filter is the configurable policy gate
  ([pipeline.md](pipeline.md)).
- **D6 — ONNX Runtime (`ort`) as the inference engine.** ONNX is the
  framework-agnostic interchange format, so users drop in any standard
  export (YOLO, RetinaFace, ArcFace and successors) without Falcon caring
  what trained it; `ort` gives CPU-first inference (A2).
  Rejected: `tract`/`candle` (pure Rust, but narrower operator coverage and
  no GPU story matching `ort`); libtorch/TensorFlow bindings (heavyweight
  C++ runtimes, framework lock-in for models Falcon doesn't train).
- **D7 — The default *weights* are an open question, and deliberately not
  settled here.** D6 pins the runtime and A1 pins the head layout; neither
  pins which trained model Falcon ships or recommends, and that gap is
  intentional rather than an oversight. Falcon is AGPL-3.0, and the obvious
  candidates carry licensing constraints that have not been checked against
  redistribution: Ultralytics YOLOv8 is AGPL-3.0 with a separate commercial
  path, and YOLO-NAS ships under its own restrictive terms. Apache-2.0
  alternatives (YOLOX, RT-DETR, D-FINE) satisfy A1's head layout or need
  only a new detector impl. Because D6 makes the engine model-agnostic and
  [models.md](models.md) D3 keeps weights out of the repository entirely —
  they are provisioned out-of-band and verified by SHA-256 — nothing in the
  code depends on this resolving one way, and no license is accepted by
  default. Resolve it before any packaged-model or model-download path is
  built, which is the same gate [audio.md](audio.md) applies to its own
  classifier weights.

## Assumptions

- **A1** — The model is a YOLOv8-style single-output export over the COCO-80
  classes: 84 attributes = 4 box coords + 80 scores, box coords in
  letterboxed 640-px space, no objectness column. Other head layouts require
  a new detector impl, not config.
- **A2** — Inference runs on the CPU execution provider; there is no GPU
  feature (adr/0013).

## Current deviations

None.
