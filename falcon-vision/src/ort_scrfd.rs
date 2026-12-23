//! SCRFD ONNX face detector backed by `ort` (adr/0012, adr/0055).
//!
//! The pinned face detector is InsightFace's SCRFD-500M (`det_500m.onnx`,
//! from the `buffalo_sc` pack). [`crate::load_face_detector`] picks this
//! decoder for any model with six or nine outputs.
//!
//! Inputs:  `(1, 3, S, S)` f32 RGB CHW, letterboxed to a square `S` (default
//!          640) and normalized `(x − 127.5) / 128`
//! Outputs: per stride 8, 16 and 32, a score head `(A, 1)` (already
//!          sigmoid), a distance head `(A, 4)` and, in the `kps` variants, a
//!          landmark head `(A, 10)`, where `A = (S / stride)² · 2`. Heads are
//!          matched by their anchor count and trailing dimension, so output
//!          order does not matter.

use std::sync::Arc;

use async_trait::async_trait;
use image::DynamicImage;
use ndarray::Array4;
use ort::session::Session;
use parking_lot::Mutex;
use tracing::instrument;

use crate::detector::BoundingBox;
use crate::error::CvError;
use crate::face::{FaceDetection, FaceDetector};
use crate::image_ops::{letterbox, rgb_to_tensor_scrfd, unletterbox_bbox, unletterbox_point};
use crate::model_store::ModelHandle;
use crate::ort_runtime::{SessionTuning, tuned_session};

/// Feature-pyramid strides SCRFD-500M predicts at.
const STRIDES: [u32; 3] = [8, 16, 32];
/// Anchors per feature-map cell.
const ANCHORS_PER_CELL: usize = 2;

/// SCRFD inference parameters.
#[derive(Debug, Clone)]
pub struct ScrfdConfig {
    /// Square network input side, a multiple of 32. The pinned model's input
    /// is dynamic, so any such side runs; anchors are laid out for exactly
    /// this one.
    pub input_size: u32,
    /// Minimum face score to keep a candidate. Wired from
    /// `face.detector_confidence`.
    pub confidence_threshold: f32,
    /// IoU threshold for single-class NMS over face boxes.
    pub iou_threshold: f32,
    /// Cap on the number of faces returned after NMS, highest score first.
    pub max_faces: usize,
}

impl Default for ScrfdConfig {
    fn default() -> Self {
        Self {
            input_size: 640,
            confidence_threshold: 0.5,
            iou_threshold: 0.4,
            max_faces: 100,
        }
    }
}

pub struct OrtScrfdDetector {
    session: Arc<Mutex<Session>>,
    config: ScrfdConfig,
}

impl std::fmt::Debug for OrtScrfdDetector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrtScrfdDetector")
            .field("input_size", &self.config.input_size)
            .field("confidence_threshold", &self.config.confidence_threshold)
            .finish_non_exhaustive()
    }
}

impl OrtScrfdDetector {
    /// Load on the default tuning. The caller is expected to have already run
    /// [`crate::ModelStore::ensure`]; [`crate::load_face_detector`] takes an
    /// explicit provider and thread budget.
    pub fn load(handle: &ModelHandle, config: ScrfdConfig) -> Result<Self, CvError> {
        let (session, _provider) = tuned_session(&handle.path, &SessionTuning::default())?;
        Self::from_session(session, config)
    }

    pub(crate) fn from_session(session: Session, config: ScrfdConfig) -> Result<Self, CvError> {
        if config.input_size == 0 || !config.input_size.is_multiple_of(32) {
            return Err(CvError::Scheduler(format!(
                "scrfd: input_size {} is not a positive multiple of 32",
                config.input_size
            )));
        }
        Ok(Self {
            session: Arc::new(Mutex::new(session)),
            config,
        })
    }
}

#[async_trait]
impl FaceDetector for OrtScrfdDetector {
    #[instrument(skip(self, image), fields(width = image.width(), height = image.height()))]
    async fn detect_faces(&self, image: DynamicImage) -> Result<Vec<FaceDetection>, CvError> {
        let (src_w, src_h) = (image.width(), image.height());
        let size = self.config.input_size;
        let (lb, scale, pad_x, pad_y) = letterbox(&image, size);
        let input_tensor: Array4<f32> = rgb_to_tensor_scrfd(&lb, size)?;
        let session = self.session.clone();
        let config = self.config.clone();
        let frame = Frame {
            src_w,
            src_h,
            scale,
            pad_x,
            pad_y,
        };
        // Inference is CPU-blocking; offload, one run in flight behind the
        // mutex, as the other ORT detectors do.
        tokio::task::spawn_blocking(move || {
            use ort::value::TensorRef;
            let mut guard = session.lock();
            let input_value = TensorRef::from_array_view(input_tensor.view())?;
            let outputs = guard.run(ort::inputs![input_value])?;
            let mut heads = Vec::with_capacity(outputs.len());
            for (_name, value) in outputs.iter() {
                let (shape, slice): (&ort::value::Shape, &[f32]) =
                    value.try_extract_tensor::<f32>()?;
                let dims: &[i64] = shape;
                heads.push(Head::from_dims(dims, slice.to_vec()));
            }
            decode(&heads, &config, frame)
        })
        .await
        .map_err(|e| CvError::Scheduler(format!("blocking task panicked: {e}")))?
    }

    fn name(&self) -> &'static str {
        "ort-scrfd"
    }
}

/// Where the detector's input sat inside its letterbox.
#[derive(Debug, Clone, Copy)]
struct Frame {
    src_w: u32,
    src_h: u32,
    scale: f32,
    pad_x: u32,
    pad_y: u32,
}

/// One output tensor flattened to `rows × width`.
#[derive(Debug, Clone)]
struct Head {
    rows: usize,
    width: usize,
    data: Vec<f32>,
}

impl Head {
    /// Flatten any leading batch axes: `(A, w)` and `(1, A, w)` both become
    /// `A` rows of `w`.
    fn from_dims(dims: &[i64], data: Vec<f32>) -> Self {
        let width = dims
            .last()
            .and_then(|d| usize::try_from(*d).ok())
            .filter(|w| *w > 0)
            .unwrap_or(1);
        Self {
            rows: data.len() / width,
            width,
            data,
        }
    }
}

/// The score, distance and (optional) landmark heads of one stride.
struct StrideHeads<'a> {
    stride: u32,
    side: u32,
    scores: &'a [f32],
    distances: &'a [f32],
    landmarks: Option<&'a [f32]>,
}

fn find_head(heads: &[Head], rows: usize, width: usize) -> Option<&[f32]> {
    heads
        .iter()
        .find(|h| h.rows == rows && h.width == width)
        .map(|h| h.data.as_slice())
}

/// Decode SCRFD's anchor-free heads into faces in source-image pixels.
///
/// Anchor `i` of a stride sits at cell `i / 2` of the row-major
/// `(S / stride)²` grid, centred on the cell's top-left corner times the
/// stride; the distance head holds `(left, top, right, bottom)` and the
/// landmark head `(dx, dy)` pairs, all in units of the stride.
fn decode(
    heads: &[Head],
    config: &ScrfdConfig,
    frame: Frame,
) -> Result<Vec<FaceDetection>, CvError> {
    let mut levels = Vec::with_capacity(STRIDES.len());
    for stride in STRIDES {
        let side = config.input_size / stride;
        let anchors = (side as usize) * (side as usize) * ANCHORS_PER_CELL;
        let (Some(scores), Some(distances)) =
            (find_head(heads, anchors, 1), find_head(heads, anchors, 4))
        else {
            return Err(CvError::Scheduler(format!(
                "scrfd: no score and distance heads with {anchors} anchors for stride {stride} \
                 (does the model accept a {0}x{0} input?)",
                config.input_size
            )));
        };
        levels.push(StrideHeads {
            stride,
            side,
            scores,
            distances,
            landmarks: find_head(heads, anchors, 10),
        });
    }

    let mut candidates = Vec::new();
    for level in &levels {
        let stride = level.stride as f32;
        for (i, &score) in level.scores.iter().enumerate() {
            if score < config.confidence_threshold {
                continue;
            }
            let cell = i / ANCHORS_PER_CELL;
            let cx = (cell % level.side as usize) as f32 * stride;
            let cy = (cell / level.side as usize) as f32 * stride;
            let Some(d) = level.distances.get(i * 4..i * 4 + 4) else {
                continue;
            };
            #[allow(clippy::indexing_slicing)] // `d` has exactly four elements.
            let net_box = [
                cx - d[0] * stride,
                cy - d[1] * stride,
                cx + d[2] * stride,
                cy + d[3] * stride,
            ];
            let src = unletterbox_bbox(
                net_box,
                frame.scale,
                frame.pad_x,
                frame.pad_y,
                frame.src_w,
                frame.src_h,
            );
            let landmarks = level
                .landmarks
                .and_then(|k| k.get(i * 10..i * 10 + 10))
                .map(|k| {
                    let mut pts = [[0.0f32; 2]; 5];
                    for (p, pt) in pts.iter_mut().enumerate() {
                        #[allow(clippy::indexing_slicing)] // `k` has exactly ten elements.
                        let (dx, dy) = (k[p * 2], k[p * 2 + 1]);
                        *pt = unletterbox_point(
                            cx + dx * stride,
                            cy + dy * stride,
                            frame.scale,
                            frame.pad_x,
                            frame.pad_y,
                            frame.src_w,
                            frame.src_h,
                        );
                    }
                    pts
                });
            candidates.push(FaceDetection {
                bbox: BoundingBox {
                    xmin: src[0],
                    ymin: src[1],
                    xmax: src[2],
                    ymax: src[3],
                },
                confidence: score,
                landmarks,
            });
        }
    }
    Ok(nms(candidates, config.iou_threshold, config.max_faces))
}

/// Single-class greedy NMS: highest score first, dropping any candidate whose
/// IoU with a kept box is at least `iou_threshold`, capped at `max_faces`.
fn nms(mut faces: Vec<FaceDetection>, iou_threshold: f32, max_faces: usize) -> Vec<FaceDetection> {
    faces.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
    let mut kept: Vec<FaceDetection> = Vec::new();
    for cand in faces {
        if kept.len() >= max_faces {
            break;
        }
        if kept.iter().any(|k| k.bbox.iou(&cand.bbox) >= iou_threshold) {
            continue;
        }
        kept.push(cand);
    }
    kept
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const SIDE: u32 = 64;

    /// The nine zeroed heads of a `SIDE`-pixel input, in the pinned model's
    /// output order (scores, distances, landmarks; strides ascending).
    fn empty_heads() -> Vec<Head> {
        let mut heads = Vec::new();
        for width in [1usize, 4, 10] {
            for stride in STRIDES {
                let side = (SIDE / stride) as usize;
                let rows = side * side * ANCHORS_PER_CELL;
                heads.push(Head {
                    rows,
                    width,
                    data: vec![0.0; rows * width],
                });
            }
        }
        heads
    }

    fn head_mut(heads: &mut [Head], stride: u32, width: usize) -> &mut Head {
        let side = (SIDE / stride) as usize;
        let rows = side * side * ANCHORS_PER_CELL;
        heads
            .iter_mut()
            .find(|h| h.rows == rows && h.width == width)
            .unwrap()
    }

    fn config() -> ScrfdConfig {
        ScrfdConfig {
            input_size: SIDE,
            ..ScrfdConfig::default()
        }
    }

    /// No letterbox: the source is the network input.
    fn identity_frame() -> Frame {
        Frame {
            src_w: SIDE,
            src_h: SIDE,
            scale: 1.0,
            pad_x: 0,
            pad_y: 0,
        }
    }

    #[test]
    fn decodes_distances_and_landmarks_from_the_anchor_centre() {
        let mut heads = empty_heads();
        // Stride 8 at SIDE 64 is an 8x8 grid. Anchor 21 is the second anchor
        // of cell 10: column 2, row 1, so its centre is (16, 8).
        let anchor = 21;
        head_mut(&mut heads, 8, 1).data[anchor] = 0.9;
        head_mut(&mut heads, 8, 4).data[anchor * 4..anchor * 4 + 4]
            .copy_from_slice(&[1.0, 0.5, 2.0, 3.0]);
        let kps: Vec<f32> = (0..10).map(|k| k as f32 * 0.25).collect();
        head_mut(&mut heads, 8, 10).data[anchor * 10..anchor * 10 + 10].copy_from_slice(&kps);

        let faces = decode(&heads, &config(), identity_frame()).unwrap();

        assert_eq!(faces.len(), 1);
        let face = &faces[0];
        assert!((face.confidence - 0.9).abs() < 1e-6);
        // (16 - 8, 8 - 4, 16 + 16, 8 + 24)
        let b = face.bbox;
        assert_eq!([b.xmin, b.ymin, b.xmax, b.ymax], [8.0, 4.0, 32.0, 32.0]);
        let pts = face.landmarks.unwrap();
        assert_eq!(pts[0], [16.0, 8.0 + 0.25 * 8.0]);
        assert_eq!(pts[4], [16.0 + 2.0 * 8.0, 8.0 + 2.25 * 8.0]);
    }

    #[test]
    fn scores_below_the_threshold_are_dropped() {
        let mut heads = empty_heads();
        head_mut(&mut heads, 16, 1).data[0] = 0.49;
        assert!(
            decode(&heads, &config(), identity_frame())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_model_without_landmark_heads_decodes_boxes_only() {
        let mut heads: Vec<Head> = empty_heads()
            .into_iter()
            .filter(|h| h.width != 10)
            .collect();
        head_mut(&mut heads, 32, 1).data[3] = 0.8;
        head_mut(&mut heads, 32, 4).data[12..16].copy_from_slice(&[0.5, 0.5, 0.5, 0.5]);
        let faces = decode(&heads, &config(), identity_frame()).unwrap();
        assert_eq!(faces.len(), 1);
        assert!(faces[0].landmarks.is_none());
        // Stride 32 at SIDE 64 is a 2x2 grid: anchor 3 is cell 1, (32, 0).
        let b = faces[0].bbox;
        assert_eq!([b.xmin, b.ymin, b.xmax], [16.0, 0.0, 48.0]);
    }

    #[test]
    fn heads_sized_for_another_input_are_refused() {
        let heads = empty_heads();
        let other = ScrfdConfig {
            input_size: SIDE * 2,
            ..ScrfdConfig::default()
        };
        assert!(matches!(
            decode(&heads, &other, identity_frame()),
            Err(CvError::Scheduler(_))
        ));
    }

    #[test]
    fn batched_head_shapes_flatten_to_anchor_rows() {
        let head = Head::from_dims(&[1, 128, 4], vec![0.0; 512]);
        assert_eq!((head.rows, head.width), (128, 4));
    }

    #[test]
    fn overlapping_faces_are_suppressed() {
        let mut heads = empty_heads();
        // Two anchors of the same stride-8 cell with the same box.
        for (anchor, score) in [(0, 0.9), (1, 0.8)] {
            head_mut(&mut heads, 8, 1).data[anchor] = score;
            head_mut(&mut heads, 8, 4).data[anchor * 4..anchor * 4 + 4]
                .copy_from_slice(&[0.0, 0.0, 2.0, 2.0]);
        }
        let faces = decode(&heads, &config(), identity_frame()).unwrap();
        assert_eq!(faces.len(), 1);
        assert!((faces[0].confidence - 0.9).abs() < 1e-6);
    }
}
