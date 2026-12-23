//! RetinaFace ONNX face detector backed by `ort`.
//!
//! This is the production [`FaceDetector`] implementation (cv/face.md
//! `OrtRetinaFaceDetector`). Like [`crate::ort_yolo`] it is not exercised by
//! `cargo test` (which would need a vendored ONNX model and a working ONNX
//! Runtime); the model-gated integration test in `tests/ort_retinaface_arcface.rs`
//! drives it end-to-end against a real model file.
//!
//! Inputs:  `(1, 3, S, S)` f32 RGB CHW in `[0, 1]`, letterboxed to a square
//!          `S` (default 640), same convention as the YOLO detector
//!          (cv/detection.md, cv/face.md).
//! Outputs: the canonical three-head RetinaFace layout — box regressions
//!          `(1, N, 4)`, class scores `(1, N, 2)`, and 5-point landmark
//!          regressions `(1, N, 10)`, where `N` is the number of anchor priors
//!          over feature-pyramid strides 8/16/32. Heads are matched by their
//!          trailing dimension, so output *order* does not matter.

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
use crate::image_ops::{letterbox, rgb_to_tensor, unletterbox_bbox, unletterbox_point};
use crate::model_store::ModelHandle;
use crate::ort_runtime::{SessionTuning, tuned_session};

/// RetinaFace inference parameters.
#[derive(Debug, Clone)]
pub struct RetinaFaceConfig {
    /// Square network input side. Priors are generated for exactly this size,
    /// so it must match the model's expected input.
    pub input_size: u32,
    /// Minimum face score (post-softmax) to keep a candidate. Wired from
    /// `face.detector_confidence` (cv/face.md).
    pub confidence_threshold: f32,
    /// IoU threshold for single-class NMS over face boxes.
    pub iou_threshold: f32,
    /// Cap on the number of faces returned after NMS, highest score first.
    pub max_faces: usize,
}

impl Default for RetinaFaceConfig {
    fn default() -> Self {
        Self {
            input_size: 640,
            confidence_threshold: 0.7,
            iou_threshold: 0.4,
            max_faces: 100,
        }
    }
}

/// Center-variance decode constants, fixed by the RetinaFace architecture.
const VARIANCE: [f32; 2] = [0.1, 0.2];
/// Feature-pyramid strides and the two anchor `min_sizes` at each, in the
/// canonical order the reference implementation flattens its outputs.
const STEPS: [u32; 3] = [8, 16, 32];
const MIN_SIZES: [[f32; 2]; 3] = [[16.0, 32.0], [64.0, 128.0], [256.0, 512.0]];

pub struct OrtRetinaFaceDetector {
    session: Arc<Mutex<Session>>,
    config: RetinaFaceConfig,
}

impl std::fmt::Debug for OrtRetinaFaceDetector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrtRetinaFaceDetector")
            .field("input_size", &self.config.input_size)
            .field("confidence_threshold", &self.config.confidence_threshold)
            .finish_non_exhaustive()
    }
}

impl OrtRetinaFaceDetector {
    /// Load on the default tuning. The caller is expected to have already run
    /// [`crate::ModelStore::ensure`]; [`crate::load_face_detector`] takes an
    /// explicit provider and thread budget.
    pub fn load(handle: &ModelHandle, config: RetinaFaceConfig) -> Result<Self, CvError> {
        let (session, _provider) = tuned_session(&handle.path, &SessionTuning::default())?;
        Ok(Self::from_session(session, config))
    }

    pub(crate) fn from_session(session: Session, config: RetinaFaceConfig) -> Self {
        Self {
            session: Arc::new(Mutex::new(session)),
            config,
        }
    }
}

#[async_trait]
impl FaceDetector for OrtRetinaFaceDetector {
    #[instrument(skip(self, image), fields(width = image.width(), height = image.height()))]
    async fn detect_faces(&self, image: DynamicImage) -> Result<Vec<FaceDetection>, CvError> {
        let (src_w, src_h) = (image.width(), image.height());
        let size = self.config.input_size;
        let (lb, scale, pad_x, pad_y) = letterbox(&image, size);
        let input_tensor: Array4<f32> = rgb_to_tensor(&lb, size)?;
        let session = self.session.clone();
        let config = self.config.clone();
        // Inference is CPU-blocking; offload (cv/face.md, same rationale as the
        // other ORT impls — single in-flight run behind a Mutex).
        let faces = tokio::task::spawn_blocking(move || {
            let mut guard = session.lock();
            run_inference(
                &mut guard,
                input_tensor,
                &config,
                src_w,
                src_h,
                scale,
                pad_x,
                pad_y,
            )
        })
        .await
        .map_err(|e| CvError::Scheduler(format!("blocking task panicked: {e}")))??;
        Ok(faces)
    }

    fn name(&self) -> &'static str {
        "ort-retinaface"
    }
}

/// Generate the RetinaFace anchor priors `[cx, cy, s_x, s_y]` (all normalized
/// to `[0, 1]`) for a square `input_size`, in the exact order the reference
/// implementation flattens the pyramid outputs (level → row → col → min_size),
/// so prior `i` lines up with output row `i`.
fn generate_priors(input_size: u32) -> Vec<[f32; 4]> {
    let inp = input_size as f32;
    let mut priors = Vec::new();
    for (k, &step) in STEPS.iter().enumerate() {
        let fh = input_size.div_ceil(step);
        let fw = input_size.div_ceil(step);
        #[allow(clippy::indexing_slicing)]
        let sizes = MIN_SIZES[k];
        for i in 0..fh {
            for j in 0..fw {
                for &min_size in &sizes {
                    let s = min_size / inp;
                    let cx = (j as f32 + 0.5) * step as f32 / inp;
                    let cy = (i as f32 + 0.5) * step as f32 / inp;
                    priors.push([cx, cy, s, s]);
                }
            }
        }
    }
    priors
}

/// Classify the three RetinaFace output heads by their trailing dimension so
/// their order in the graph does not matter: `4` = box regressions,
/// `2` = class scores, `10` = landmark regressions.
struct Heads<'a> {
    loc: &'a [f32],
    conf: &'a [f32],
    landms: &'a [f32],
}

#[allow(clippy::too_many_arguments)]
fn run_inference(
    session: &mut Session,
    input: Array4<f32>,
    config: &RetinaFaceConfig,
    src_w: u32,
    src_h: u32,
    scale: f32,
    pad_x: u32,
    pad_y: u32,
) -> Result<Vec<FaceDetection>, CvError> {
    use ort::value::TensorRef;
    let priors = generate_priors(config.input_size);
    let n = priors.len();

    let input_value = TensorRef::from_array_view(input.view())?;
    let outputs = session.run(ort::inputs![input_value])?;

    // Match the three heads by trailing dim and copy each into an owned buffer
    // (the extracted slices borrow from the per-iteration output value, which
    // does not outlive the loop).
    let mut loc: Option<Vec<f32>> = None;
    let mut conf: Option<Vec<f32>> = None;
    let mut landms: Option<Vec<f32>> = None;
    for (_name, value) in outputs.iter() {
        let (shape, slice): (&ort::value::Shape, &[f32]) = value.try_extract_tensor::<f32>()?;
        let dims: &[i64] = shape;
        match dims.last().copied() {
            Some(4) => loc = Some(slice.to_vec()),
            Some(2) => conf = Some(slice.to_vec()),
            Some(10) => landms = Some(slice.to_vec()),
            _ => {}
        }
    }
    let (Some(loc), Some(conf), Some(landms)) = (loc, conf, landms) else {
        return Err(CvError::Scheduler(
            "retinaface: expected three heads with trailing dims 4 (box), 2 (score), 10 (landmarks)"
                .into(),
        ));
    };
    if loc.len() < n * 4 || conf.len() < n * 2 || landms.len() < n * 10 {
        return Err(CvError::Scheduler(format!(
            "retinaface output/prior mismatch: {n} priors but loc={}, conf={}, landms={} \
             (does face.detector input_size match the model?)",
            loc.len(),
            conf.len(),
            landms.len()
        )));
    }
    let heads = Heads {
        loc: &loc,
        conf: &conf,
        landms: &landms,
    };

    let inp = config.input_size as f32;
    let mut candidates: Vec<FaceDetection> = Vec::new();
    #[allow(clippy::indexing_slicing)]
    for (i, prior) in priors.iter().enumerate() {
        // Face score = softmax over the two class logits, take class 1 (face).
        let c0 = heads.conf[i * 2];
        let c1 = heads.conf[i * 2 + 1];
        let m = c0.max(c1);
        let score = (c1 - m).exp() / ((c0 - m).exp() + (c1 - m).exp());
        if score < config.confidence_threshold {
            continue;
        }
        let (pcx, pcy, psx, psy) = (prior[0], prior[1], prior[2], prior[3]);

        // Center-variance box decode → normalized corners → letterboxed px.
        let dx = heads.loc[i * 4];
        let dy = heads.loc[i * 4 + 1];
        let dw = heads.loc[i * 4 + 2];
        let dh = heads.loc[i * 4 + 3];
        let cx = pcx + dx * VARIANCE[0] * psx;
        let cy = pcy + dy * VARIANCE[0] * psy;
        let w = psx * (dw * VARIANCE[1]).exp();
        let h = psy * (dh * VARIANCE[1]).exp();
        let net_box = [
            (cx - w / 2.0) * inp,
            (cy - h / 2.0) * inp,
            (cx + w / 2.0) * inp,
            (cy + h / 2.0) * inp,
        ];
        let src = unletterbox_bbox(net_box, scale, pad_x, pad_y, src_w, src_h);

        // Landmark decode (variance[0] only), unletterboxed to source px.
        let mut pts = [[0.0f32; 2]; 5];
        for (p, pt) in pts.iter_mut().enumerate() {
            let lx = pcx + heads.landms[i * 10 + p * 2] * VARIANCE[0] * psx;
            let ly = pcy + heads.landms[i * 10 + p * 2 + 1] * VARIANCE[0] * psy;
            *pt = unletterbox_point(lx * inp, ly * inp, scale, pad_x, pad_y, src_w, src_h);
        }

        candidates.push(FaceDetection {
            bbox: BoundingBox {
                xmin: src[0],
                ymin: src[1],
                xmax: src[2],
                ymax: src[3],
            },
            confidence: score,
            landmarks: Some(pts),
        });
    }

    Ok(nms(candidates, config.iou_threshold, config.max_faces))
}

/// Single-class greedy NMS over face boxes: sort by score descending, drop any
/// candidate whose IoU with an already-kept box is `>= iou_threshold`, then cap
/// at `max_faces`.
fn nms(mut faces: Vec<FaceDetection>, iou_threshold: f32, max_faces: usize) -> Vec<FaceDetection> {
    faces.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut kept: Vec<FaceDetection> = Vec::new();
    for cand in faces {
        if kept.iter().any(|k| k.bbox.iou(&cand.bbox) >= iou_threshold) {
            continue;
        }
        kept.push(cand);
        if kept.len() >= max_faces {
            break;
        }
    }
    kept
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn priors_match_reference_anchor_count_at_640() {
        // Canonical RetinaFace at 640: strides 8/16/32 give 80/40/20 feature
        // grids with 2 anchors each ⇒ 2*(80²+40²+20²) = 16 800 priors.
        let priors = generate_priors(640);
        assert_eq!(priors.len(), 2 * (80 * 80 + 40 * 40 + 20 * 20));
        assert_eq!(priors.len(), 16_800);
        // Every prior is a normalized center-form box inside the unit square.
        for p in &priors {
            assert!((0.0..=1.0).contains(&p[0]) && (0.0..=1.0).contains(&p[1]));
            assert!(p[2] > 0.0 && p[3] > 0.0);
        }
    }

    #[test]
    fn nms_suppresses_overlapping_and_caps_count() {
        let f = |conf: f32, x: f32| FaceDetection {
            bbox: BoundingBox {
                xmin: x,
                ymin: 0.0,
                xmax: x + 10.0,
                ymax: 10.0,
            },
            confidence: conf,
            landmarks: None,
        };
        // Two heavily overlapping boxes + one disjoint: NMS keeps the stronger
        // of the overlapping pair and the disjoint one.
        let kept = nms(vec![f(0.9, 0.0), f(0.8, 1.0), f(0.7, 100.0)], 0.4, 100);
        assert_eq!(kept.len(), 2);
        assert!((kept[0].confidence - 0.9).abs() < 1e-6);
        // max_faces caps the survivors.
        let capped = nms(vec![f(0.9, 0.0), f(0.7, 100.0)], 0.4, 1);
        assert_eq!(capped.len(), 1);
    }
}
