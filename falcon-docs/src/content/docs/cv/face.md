---
title: "Face recognition"
status: draft
---

**Owns:** `falcon-cv/src/face.rs`, `falcon-cv/src/face_align.rs`, `falcon-cv/src/enroll.rs`, `falcon-cv/src/ort_retinaface.rs`, `falcon-cv/src/ort_arcface.rs`, `falcon-cv/src/matcher.rs`, `falcon-cv/tests/ort_retinaface_arcface.rs`
**Related:** [pipeline.md](pipeline.md), [detection.md](detection.md), [models.md](models.md), [../server/wiring.md](../server/wiring.md), [../api/graphql.md](../api/graphql.md), [../db/schema.md](../db/schema.md), [../configuration.md](../configuration.md)

## Purpose

The face stage of the analysis pipeline: find faces on a tracked person, align and
embed each into a vector, and match it against enrolled identities. Three
independently mockable traits (`FaceDetector`, `FaceEmbedder`, `FaceMatcher`)
let the [scheduler](pipeline.md) be tested end-to-end with stubs and let each
model be swapped in the composition root.

## Design

### Types

- **`FaceDetection`** (`face.rs:16`): `bbox: BoundingBox` (source-image px,
  [detection.md](detection.md) semantics), `confidence: f32`, and
  `landmarks: Option<[[f32; 2]; 5]>` — the standard 5-point set (eyes, nose
  tip, mouth corners) in source-image px, populated by both
  detectors below (`None` from a model without a landmark head) and consumed
  by alignment (D4).
- **`FaceEmbedding`** (`face.rs:22`): `type FaceEmbedding = Vec<f32>`,
  512-dimensional in production (ArcFace convention).
- **`FaceMatch`** (`face.rs:43`): `identity_id`, `enrollment_id`,
  `similarity: f32`.

### Traits

| Trait | Contract |
|---|---|
| `FaceDetector::detect_faces(image)` (`face.rs:26`) | all faces above the impl's confidence threshold, bboxes in source px |
| `FaceEmbedder::embed(face_crop)` (`face.rs:33`) | embedding for an aligned face crop (D4); `dimension()` pins the vector length |
| `FaceMatcher::match_face(&[f32])` (`face.rs:51`) | a `FaceVerdict`: `Match` (one person clearly leads), `Stranger` (like nobody enrolled) or `Unsure`; `refresh()` reloads the index from the DB |

Mocks are generated for all three under the `mocks` feature.

### `cosine_similarity` (`face.rs:126`)

Pinned semantics: returns `0.0` when the vectors' lengths differ
(`face.rs:127`) **or** when either vector is all-zero (`face.rs:138`);
otherwise `dot/(‖a‖·‖b‖)`. The zero/mismatch convention means malformed or
stub embeddings silently fail to match rather than erroring.

### `CosineFaceMatcher` (`matcher.rs:16`)

An in-memory index mirroring the `face_enrollments` table
([db/schema.md](../db/schema.md)):

- The index is `Arc<ArcSwap<Vec<IndexEntry>>>` (`matcher.rs:19`); each entry
  holds `identity_id`, `enrollment_id`, `embedding`.
- `match_face` loads the current index snapshot lock-free and linearly scans
  every enrollment for each person's best similarity. The verdict is `Match`
  when the best person reaches `face.match_threshold` (0.55) and leads the
  next-best person by `face.match_margin` (0.1), `Stranger` when nobody
  reaches `face.unknown_threshold` (0.3), and `Unsure` otherwise. It is an
  open-set search: a face may be nobody's.
- `refresh()` re-reads **all** enrollments via `FaceRepo::list_enrollments`
  and atomically swaps in the new index (`matcher.rs:79`). It is cheap
  (one query + one allocation), idempotent, and safe to call concurrently
  with matching — readers keep their snapshot until the swap.

**Freshness contract:** `refresh()` runs (1) once at startup, (2) on a
periodic timer, **pinned at 60s**, and (3) after any enrollment change. The
API's enroll and delete operations call it on the matcher in `ApiContext`
right after they commit, so a just-enrolled face is matchable, and a
just-deleted one is not, without a restart. The timer is a safety net for
database edits that bypass the API; [server/wiring.md](../server/wiring.md)
runs it.

### Seen, then named (`analysis/faces.rs`, adr/0074)

That a face is there matters more than whose it is. The first time a tracked
person shows a face, a **sighting** is stored and `face_seen` is published,
however poor the view. Its label says what is known of whose it is:

| Label | When |
|---|---|
| `cant_tell` | at first, and for good unless enough frames agree |
| `known` | `face.match_frames` (3) usable frames named one person, and none said otherwise |
| `unknown` | as many were like nobody enrolled, and none named anyone |

- A frame is **usable** when the face's shorter side is at least
  `face.min_face_size` pixels, its aligned crop is at least
  `face.min_sharpness` sharp (the variance of its Laplacian), and the
  detector is at least `face.recognition_confidence` sure of it.
- One frame that contradicts the others ends it at `cant_tell`, as do three
  times `match_frames` usable frames without a result. The label changes at
  most once, with a second `face_seen` of the same `id`.
- Each camera's recognition is a task of its own, offered a frame only while
  idle (`faces/worker.rs`). Detections, review items and alerts never wait
  for it and never depend on its answer. If it fails it is restarted.
- `GET /api/faces/sightings` lists sightings, and `GET /api/review/search`
  finds review items by label (`face=unknown`). No label says whether
  somebody is welcome.
- Somebody who stays in view keeps their one sighting. It is linked to every
  review item that opens meanwhile, so a loitering alert is found by the face
  seen before it.

The tests prove these rules on fixed embeddings. They say nothing about how
often a real camera names the right person: treat a name as a hint, and
raise `match_margin`, `min_sharpness` or `match_frames` if wrong ones appear.

### Alignment (`face_align.rs`)

`align_face(image, landmarks)` cuts the 112x112 crop every embedding is made
from. It takes the least-squares similarity (rotation, scale, shift; never a
reflection) from the five landmarks to the InsightFace ArcFace template, and
samples the image through its inverse, bilinearly. A face larger than the
crop is averaged down instead of point-sampled. What lies outside the image
is black. Landmarks that coincide or are not finite give no crop.

### Enrollment (`enroll.rs`, adr/0073)

`FaceEnroller::embed_photo` turns an uploaded photo into an embedding with
the detector and embedder live matching uses:

1. Decode the JPEG or PNG, at most 10000 pixels a side and 192 MiB decoded,
   one photo at a time; shrink it to 2048 pixels and turn it upright by its
   Exif orientation.
2. Detect faces. Anything but exactly one is refused.
3. Align the face and embed it.

`POST /api/faces/enrollments` (admin) takes 1 to 10 photos as base64 in JSON,
for a new identity or an existing one:

```bash
base64 -w0 alice.jpg | jq -R '{name: "Alice", photos: [.]}' |
  curl -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
    --data-binary @- https://nvr.example/api/faces/enrollments
```

A refused photo answers 422 naming it (`photo 2: no face was found`), and
then nothing is stored. Only embeddings are stored, never the photos. With
`face.enabled` off or a face model missing it answers 503.

Pick sharp, frontal photos of the person alone, a few of them in different
light. Upgrading past migration 0028 drops every earlier enrollment:
identities remain, but each person must be enrolled again to be recognised.

### Enrolling from a sighting (adr/0074)

With `face.memory_enabled` set, **off by default**, Falcon keeps the best
usable face of each person it did not recognise, so an administrator can
enroll them from it. These are people who never agreed to it: check what the
law where you are asks before turning it on.

- Kept are the embedding and the aligned 112x112 crop, both encrypted under
  the camera's data key even with footage encryption off. Without a readable
  master key nothing is kept, and the log says so.
- Faces expire after `face.memory_retention` (7 days), and the oldest go
  beyond `face.memory_max_faces` (500). Turning the memory off or removing
  the camera deletes them. A database snapshot holds the encrypted faces for
  as long as the snapshot is kept.
- Only administrators reach them:

| Operation | Does |
|---|---|
| `GET /api/faces/unassigned` | lists kept faces, alike ones grouped (at `face.match_threshold`, a suggestion) |
| `GET /api/faces/unassigned/{face_id}/image` | the crop, `image/jpeg` |
| `POST /api/faces/unassigned/enrollments` | enrolls 1 to 10 `face_ids` under a new `name` or an `identity_id` |
| `DELETE /api/faces/unassigned/{face_id}` | forgets one |

Enrolling moves the stored embeddings to the identity in one transaction and
refreshes the matcher; no model runs, so live analysis is not held up.
Removing an enrollment takes effect as promptly. Sightings already recorded
keep their label.

### `OrtArcFaceEmbedder` (`ort_arcface.rs:38`)

Loaded via `OrtArcFaceEmbedder::load(&ModelHandle, ArcFaceConfig)`
(`ort_arcface.rs:53`) from `face.embedder_model_path` (default
`models/arcface-mbf.onnx`, the pinned `arcface-mbf`, `config.rs`
`FaceConfig`), integrity-gated by
[models.md](models.md). `ArcFaceConfig` defaults: `input_size` 112,
`dimension` 512 (`ort_arcface.rs:30`).

Pinned pipeline:

1. Take the aligned `112×112` crop (D4); any other size is resized to it.
2. Tensorize to `(1, 3, 112, 112)` f32 RGB CHW via `rgb_to_tensor_arcface`
   (`image_ops.rs`). **Normalization is the standard ArcFace `(x/255 − 0.5)/0.5`,
   i.e. values in `[−1, 1]`** (see D1).
3. Run the session under `spawn_blocking` with a `parking_lot::Mutex<Session>`
   (`ort_arcface.rs:74`) — single in-flight embed, same rationale as
   [detection.md](detection.md) D1.
4. Take the first output, require at least `dimension` floats
   (`ort_arcface.rs:85`), truncate to 512, and **L2-normalize** the result
   (`ort_arcface.rs:92`; zero vectors are left as-is, which
   `cosine_similarity` then rejects).

`name()` = `"ort-arcface"` (`ort_arcface.rs:110`).

### Choosing the decoder (`ort_face.rs`)

`load_face_detector(&ModelHandle, confidence, &SessionTuning)` opens the
session once and picks the decoder from the model's output count: three
heads are RetinaFace, six or nine are SCRFD (adr/0055). The configuration
names a file, never a family. Any other count is a load error.

The session runs on the object detector's settings:
`detection.execution_provider`, `detection.openvino_device` and
`detection.inference_threads` (adr/0012). There are no separate `face.*`
keys for them, so `execution_provider = "openvino"` on a runtime without
OpenVINO fails startup for the face detector too.

These settings do not reach the embedder yet: `OrtArcFaceEmbedder::load`
opens its session with ONNX Runtime's defaults, the CPU provider with a
thread per core (issue 121).

### `OrtScrfdDetector` (`ort_scrfd.rs`)

The default detector, for InsightFace SCRFD (the pinned SCRFD-500M):

- Score threshold from `face.detector_confidence` (default 0.5, SCRFD's
  reference threshold; its scores are sigmoid outputs).
- Letterboxes to a square `input_size` (default 640, a multiple of 32) and
  tensorizes RGB with `(x − 127.5) / 128`.
- Decodes the anchor-free heads of strides 8/16/32: per stride a score head
  `(A, 1)`, a distance head `(A, 4)` and optionally a landmark head
  `(A, 10)`, with `A = (S / stride)² · 2`. Heads are matched by anchor count
  and width, so output order is irrelevant. Anchor `i` is centred on cell
  `i / 2`'s top-left corner times the stride; distances and landmark
  offsets are in stride units.
- Un-letterboxes, applies single-class NMS (IoU 0.4) and caps at 100 faces.
  `name()` = `"ort-scrfd"`.

### `OrtRetinaFaceDetector` (`ort_retinaface.rs`)

The RetinaFace decoder, chosen for a three-head model:

- Loads `face.detector_model_path` through `ModelStore::ensure` with
  `face.detector_model_sha256`.
- Score threshold from the `face.detector_confidence` config key, wired
  into `RetinaFaceConfig.confidence_threshold`.
- Letterboxes to a square `input_size` (default 640) and tensorizes with the
  shared `[0, 1]` `rgb_to_tensor` (same conventions as
  [detection.md](detection.md)). Decodes the canonical three-head RetinaFace
  output — box regressions `(1, N, 4)`, class scores `(1, N, 2)`, landmark
  regressions `(1, N, 10)`, heads matched by trailing dimension so output
  order is irrelevant — against anchor priors generated for strides 8/16/32
  (variances `[0.1, 0.2]`), un-letterboxes bboxes and the 5 landmark points
  back to source px, applies single-class NMS on face boxes, and populates
  `FaceDetection.landmarks`.
- Session concurrency identical to the other ORT impls: `Mutex<Session>` +
  `spawn_blocking`. `name()` = `"ort-retinaface"`.

Assumes the common biubug6/InsightFace RetinaFace export (softmax applied to
the two-class score here; a differently-headed model needs a new impl, not
config — same posture as the YOLO detector, [detection.md](detection.md) A1).

### Stubs

`StubFaceDetector` returns a canned face list (`face.rs:66`);
`StubFaceEmbedder` returns a fixed vector — `zeros(dim)` or a normalized
`one_hot(dim, index)` (`face.rs:85`). Test-only in the target design.

## Decisions

- **D1 — ArcFace input normalization is `(x/255 − 0.5)/0.5` (range `[−1, 1]`).**
  This is the ArcFace/InsightFace reference convention; standard
  `arcface.onnx` exports are trained with mean 127.5, std 127.5. Feeding
  `[0, 1]` inputs to such a model degrades embeddings silently — matches get
  worse, nothing errors. The embedder tensorizes through
  `rgb_to_tensor_arcface` (`image_ops.rs`), which pins the convention instead
  of leaving it per-model. Rejected: a configurable
  normalization knob (an invisible-failure footgun; users who need a
  differently normalized model should add a new embedder impl).
- **D2 — Cosine similarity over normalized embeddings.** Embeddings are
  L2-normalized at creation (`ort_arcface.rs:92`), so cosine similarity and
  Euclidean distance are monotonically equivalent; cosine keeps the
  `match_threshold` config value in the intuitive `[0, 1]`-ish range.
- **D3 — `ArcSwap` snapshot index with linear scan.** Matching is lock-free
  and wait-free for readers; refresh is a full rebuild + pointer swap
  (`matcher.rs:19`, `matcher.rs:90`). At home/SMB enrollment counts (A1) a
  linear scan of 512-dim vectors is microseconds; an ANN index (e.g. HNSW)
  was rejected as premature complexity.
- **D4 — Every embedded face is aligned (adr/0073).** Live faces and enrolled
  ones go through the same `align_face`, because embeddings of aligned and
  plain crops are not comparable. A face without landmarks is neither
  enrolled nor matched.
- **D5 — Zero means no match.** `cosine_similarity` returning `0.0` for
  zero/mismatched vectors (`face.rs:126`) makes degenerate embeddings
  un-matchable rather than an error path through the scheduler.

## Assumptions

- **A1** — Enrollment counts are small (tens to low hundreds of identities,
  a few enrollments each), so full-index rebuilds on refresh and linear
  scans per face are cheap — cheap enough that every enrollment mutation can
  refresh synchronously and a 60s timer can rebuild unconditionally.
- **A2** — All stored enrollments were produced by the same embedder and
  normalization as live traffic. Changing the embedder model, its
  normalization or the alignment invalidates stored embeddings; no photo is
  kept, so everyone must be enrolled again, and unassigned faces kept from
  before must be deleted, not assigned.
- **A3** — The matcher's DB mirror may lag mutations by at most one refresh
  interval; a just-enrolled face missing for seconds is acceptable, missing
  until restart is not (hence the freshness contract). The mutation-triggered
  refresh in fact closes the common-path lag entirely; the 60s interval bounds
  only out-of-band DB edits.

## Current deviations

None.
