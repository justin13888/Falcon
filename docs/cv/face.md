# Face recognition

**Owns:** `falcon-cv/src/face.rs`, `falcon-cv/src/ort_arcface.rs`, `falcon-cv/src/matcher.rs`
**Related:** [pipeline.md](pipeline.md), [detection.md](detection.md), [models.md](models.md), [../server/wiring.md](../server/wiring.md), [../api/graphql.md](../api/graphql.md), [../db/schema.md](../db/schema.md), [../configuration.md](../configuration.md)

## Purpose

The face stage of the analysis pipeline: find faces in a keyframe, embed each
face into a vector, and match it against enrolled identities. Three
independently mockable traits (`FaceDetector`, `FaceEmbedder`, `FaceMatcher`)
let the [scheduler](pipeline.md) be tested end-to-end with stubs and let each
model be swapped in the composition root.

## Design

### Types

- **`FaceDetection`** (`face.rs:16`): `bbox: BoundingBox` (source-image px,
  [detection.md](detection.md) semantics), `confidence: f32`. Target
  addition: `landmarks: Option<[[f32; 2]; 5]>` — the standard 5-point set
  (eyes, nose tip, mouth corners) in source-image px, produced by the
  RetinaFace detector below and consumed by alignment (D4).
- **`FaceEmbedding`** (`face.rs:22`): `type FaceEmbedding = Vec<f32>`,
  512-dimensional in production (ArcFace convention).
- **`FaceMatch`** (`face.rs:43`): `identity_id`, `enrollment_id`,
  `similarity: f32`.

### Traits

| Trait | Contract |
|---|---|
| `FaceDetector::detect_faces(image)` (`face.rs:26`) | all faces above the impl's confidence threshold, bboxes in source px |
| `FaceEmbedder::embed(face_crop)` (`face.rs:33`) | embedding for an already cropped (target: aligned) face; `dimension()` pins the vector length |
| `FaceMatcher::match_face(&[f32])` (`face.rs:51`) | best enrolled match above threshold, else `None`; `refresh()` reloads the index from the DB |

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
  every enrollment, keeping the best similarity that clears `threshold`
  (`matcher.rs:56`). Threshold comes from the `face.match_threshold` config
  key, default 0.55 (`falcon-core/src/config.rs:349`,
  `falcon-server/src/wiring.rs:77`).
- `refresh()` re-reads **all** enrollments via `FaceRepo::list_enrollments`
  and atomically swaps in the new index (`matcher.rs:79`). It is cheap
  (one query + one allocation), idempotent, and safe to call concurrently
  with matching — readers keep their snapshot until the swap.

**Freshness contract:** `refresh()` runs (1) once at startup, (2) on a
periodic timer — **pinned at 60s** — and (3) immediately after any enrollment
mutation. The GraphQL `enrollFace` / `deleteFaceIdentity` mutations
(`falcon-api/src/schema.rs`) call `refresh()` on the `FaceMatcher` handle
carried in `GraphQLContext` right after they commit, so a just-enrolled face
is matchable — and a just-deleted one un-matchable — without a restart. The
60s periodic timer is a safety net for out-of-band DB edits (direct SQL,
backup restores) that bypass the mutations; the trigger wiring and the
supervised timer live in [server/wiring.md](../server/wiring.md) (matcher
handle into the context, `FACE_MATCHER_REFRESH_INTERVAL`). This side
guarantees only that `refresh()` may be called from anywhere, at any
frequency, without locking out matchers.

### `OrtArcFaceEmbedder` (`ort_arcface.rs:38`)

Loaded via `OrtArcFaceEmbedder::load(&ModelHandle, ArcFaceConfig)`
(`ort_arcface.rs:53`) from `face.embedder_model_path` (default
`models/arcface.onnx`, `config.rs:347`), integrity-gated by
[models.md](models.md). `ArcFaceConfig` defaults: `input_size` 112,
`dimension` 512 (`ort_arcface.rs:30`).

Pinned pipeline:

1. `resize_exact` the crop to `112×112` with the `Triangle` filter
   (`ort_arcface.rs:66`) — no aspect preservation; alignment is D4.
2. Tensorize to `(1, 3, 112, 112)` f32 RGB CHW. **Target normalization is
   the standard ArcFace `(x/255 − 0.5)/0.5`, i.e. values in `[−1, 1]`**
   (see D1 and V1).
3. Run the session under `spawn_blocking` with a `parking_lot::Mutex<Session>`
   (`ort_arcface.rs:74`) — single in-flight embed, same rationale as
   [detection.md](detection.md) D1.
4. Take the first output, require at least `dimension` floats
   (`ort_arcface.rs:85`), truncate to 512, and **L2-normalize** the result
   (`ort_arcface.rs:92`; zero vectors are left as-is, which
   `cosine_similarity` then rejects).

`name()` = `"ort-arcface"` (`ort_arcface.rs:110`).

### `OrtRetinaFaceDetector` (target)

A real ORT `FaceDetector` does not exist yet (V2). Target contract:

- Loads `face.detector_model_path` (default `models/retinaface.onnx`,
  `config.rs:345`) through `ModelStore::ensure` with
  `face.detector_model_sha256`.
- Score threshold from the `face.detector_confidence` config key (default
  0.7, `config.rs:350`) — today a dead key.
- Decodes RetinaFace outputs to source-pixel bboxes (letterbox/unletterbox
  via `image_ops`, same conventions as [detection.md](detection.md)), applies
  NMS on face boxes, and populates `FaceDetection.landmarks` from the model's
  5-point landmark head.
- Session concurrency identical to the other ORT impls: `Mutex<Session>` +
  `spawn_blocking`.

### Stubs

`StubFaceDetector` returns a canned face list (`face.rs:66`);
`StubFaceEmbedder` returns a fixed vector — `zeros(dim)` or a normalized
`one_hot(dim, index)` (`face.rs:85`). Test-only in the target design.

## Decisions

- **D1 — ArcFace input normalization is `(x/255 − 0.5)/0.5` (range `[−1, 1]`).**
  This is the ArcFace/InsightFace reference convention; standard
  `arcface.onnx` exports are trained with mean 127.5, std 127.5. Feeding
  `[0, 1]` inputs to such a model degrades embeddings silently — matches get
  worse, nothing errors. The current code uses `[0, 1]` and its own header
  comment flags the uncertainty (`ort_arcface.rs:3`); the target pins the
  convention instead of leaving it per-model. Rejected: a configurable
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
- **D4 — 5-point landmark alignment is declared future work.** Target
  quality design: estimate a similarity transform from the detector's five
  landmarks to the canonical ArcFace 112×112 template and warp before
  embedding. It is *not* prescribed for immediate implementation because it
  hard-depends on the `OrtRetinaFaceDetector` landmark head (V2); until then
  the embedder receives a plain clamped crop + `resize_exact`, which is a
  known accuracy gap, and `FaceEmbedder::embed`'s "already cropped +
  aligned" doc comment (`face.rs:34`) is aspirational. The D1 normalization
  fix, by contrast, is prescribed now — it needs no new models.
- **D5 — Zero means no match.** `cosine_similarity` returning `0.0` for
  zero/mismatched vectors (`face.rs:126`) makes degenerate embeddings
  un-matchable rather than an error path through the scheduler.

## Assumptions

- **A1** — Enrollment counts are small (tens to low hundreds of identities,
  a few enrollments each), so full-index rebuilds on refresh and linear
  scans per face are cheap — cheap enough that every enrollment mutation can
  refresh synchronously and a 60s timer can rebuild unconditionally.
- **A2** — All stored enrollments were produced by the same embedder and
  normalization as live traffic. Changing the embedder model (or fixing V1)
  invalidates stored embeddings; existing identities must be re-enrolled.
- **A3** — The matcher's DB mirror may lag mutations by at most one refresh
  interval; a just-enrolled face missing for seconds is acceptable, missing
  until restart is not (hence the freshness contract). The mutation-triggered
  refresh in fact closes the common-path lag entirely; the 60s interval bounds
  only out-of-band DB edits.

## Current deviations

- **V1** — The ArcFace input is normalized to `[0, 1]` (via the shared
  `rgb_to_tensor`, `image_ops.rs:43`) instead of the target `[−1, 1]`; the
  module comment itself hedges about which is right (`ort_arcface.rs:3`).
  Discharging this deviation implements D1 and re-enrolls per A2.
- **V2** — No ORT face detector exists at all — there is no RetinaFace (or
  any other) `FaceDetector` implementation in the crate, and the shipped
  wiring installs `StubFaceDetector { faces: vec![] }` plus
  `StubFaceEmbedder::zeros(512)` (`falcon-server/src/wiring.rs:66`,
  `wiring.rs:71`), so production can never detect a face, and zero embeddings
  can never match (D5). `face.detector_model_path`,
  `face.detector_model_sha256`, and `face.detector_confidence`
  (`config.rs:345`, `config.rs:350`) are dead keys.
