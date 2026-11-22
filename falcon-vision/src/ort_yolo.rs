//! YOLOv8 ONNX object detector backed by `ort`.
//!
//! This is the production [`ObjectDetector`] implementation. It is not
//! exercised by `cargo test` (which would require a vendored ONNX
//! model and a working ONNX Runtime); the integration test in Phase 9
//! drives it end-to-end against a real model file.
//!
//! Inputs:  `(1, 3, 640, 640)` f32 in `[0, 1]`, RGB CHW
//! Outputs: `(1, 84, 8400)` -- 4 bbox coords + 80 class scores per detection

use std::sync::Arc;

use async_trait::async_trait;
use image::DynamicImage;
use ndarray::Array4;
use ort::session::Session;
use parking_lot::Mutex;
use tracing::instrument;

use crate::coco::{COCO_CLASSES, label_for_class};
use crate::detector::{BoundingBox, Detection, ObjectDetector};
use crate::error::CvError;
use crate::image_ops::{letterbox, rgb_to_tensor, unletterbox_bbox};
use crate::model_store::ModelHandle;

/// YOLO-family inference parameters.
#[derive(Debug, Clone)]
pub struct YoloConfig {
    pub input_size: u32,
    pub confidence_threshold: f32,
    pub iou_threshold: f32,
    pub max_detections: usize,
}

impl Default for YoloConfig {
    fn default() -> Self {
        Self {
            input_size: 640,
            confidence_threshold: 0.45,
            iou_threshold: 0.5,
            max_detections: 300,
        }
    }
}

pub struct OrtYoloDetector {
    session: Arc<Mutex<Session>>,
    config: YoloConfig,
}

impl std::fmt::Debug for OrtYoloDetector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrtYoloDetector")
            .field("input_size", &self.config.input_size)
            .finish_non_exhaustive()
    }
}

impl OrtYoloDetector {
    /// Load the model from the given handle. The caller is expected to have
    /// already run [`crate::ModelStore::ensure`] for integrity verification.
    pub fn load(handle: &ModelHandle, config: YoloConfig) -> Result<Self, CvError> {
        let session = Session::builder(crate::ort_runtime::ort_environment()?)?
            .commit_from_file(&handle.path)?;
        Ok(Self {
            session: Arc::new(Mutex::new(session)),
            config,
        })
    }
}

#[async_trait]
impl ObjectDetector for OrtYoloDetector {
    #[instrument(skip(self, image), fields(width = image.width(), height = image.height()))]
    async fn detect(&self, image: DynamicImage) -> Result<Vec<Detection>, CvError> {
        let (src_w, src_h) = (image.width(), image.height());
        let size = self.config.input_size;
        let (lb, scale, pad_x, pad_y) = letterbox(&image, size);
        let input_tensor: Array4<f32> = rgb_to_tensor(&lb, size)?;
        let session = self.session.clone();
        let config = self.config.clone();
        // Inference is CPU-blocking; offload.
        let detections = tokio::task::spawn_blocking(move || {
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
        Ok(detections)
    }

    fn labels(&self) -> &[&'static str] {
        &COCO_CLASSES
    }

    fn name(&self) -> &'static str {
        "ort-yolo"
    }
}

#[allow(clippy::too_many_arguments, clippy::indexing_slicing)]
fn run_inference(
    session: &mut Session,
    input: Array4<f32>,
    config: &YoloConfig,
    src_w: u32,
    src_h: u32,
    scale: f32,
    pad_x: u32,
    pad_y: u32,
) -> Result<Vec<Detection>, CvError> {
    use ort::value::TensorRef;
    let input_value = TensorRef::from_array_view(input.view())?;
    let outputs = session.run(ort::inputs![input_value])?;
    let (_name, first_output) = outputs
        .iter()
        .next()
        .ok_or_else(|| CvError::Scheduler("no outputs from yolo".into()))?;
    let (shape, buf): (&ort::value::Shape, &[f32]) = first_output.try_extract_tensor::<f32>()?;
    let dims: &[i64] = shape;
    // Output may be (1, 84, 8400) or (1, 8400, 84) depending on the export.
    let (preds, attrs_dim) = if dims.len() == 3 && dims[1] == 84 {
        (dims[2] as usize, 84usize)
    } else if dims.len() == 3 && dims[2] == 84 {
        (dims[1] as usize, 84usize)
    } else {
        return Err(CvError::Scheduler(format!(
            "unexpected yolo output shape: {dims:?}"
        )));
    };
    let _ = attrs_dim; // currently 84 always
    let attrs_first = dims.len() == 3 && dims[1] == 84;
    let read = |attr_idx: usize, pred_idx: usize| -> f32 {
        if attrs_first {
            buf[attr_idx * preds + pred_idx]
        } else {
            buf[pred_idx * 84 + attr_idx]
        }
    };

    let mut raw: Vec<Detection> = Vec::new();
    for i in 0..preds {
        let cx = read(0, i);
        let cy = read(1, i);
        let w = read(2, i);
        let h = read(3, i);
        let mut best_idx = 0usize;
        let mut best_score = 0.0f32;
        for c in 0..80 {
            let s = read(4 + c, i);
            if s > best_score {
                best_score = s;
                best_idx = c;
            }
        }
        if best_score < config.confidence_threshold {
            continue;
        }
        let xmin = cx - w / 2.0;
        let ymin = cy - h / 2.0;
        let xmax = cx + w / 2.0;
        let ymax = cy + h / 2.0;
        let mapped = unletterbox_bbox([xmin, ymin, xmax, ymax], scale, pad_x, pad_y, src_w, src_h);
        raw.push(Detection {
            label: label_for_class(best_idx).to_string(),
            confidence: best_score,
            bbox: BoundingBox {
                xmin: mapped[0],
                ymin: mapped[1],
                xmax: mapped[2],
                ymax: mapped[3],
            },
        });
    }
    // Per-class NMS.
    let mut filtered: Vec<Detection> = Vec::new();
    let mut by_label: std::collections::HashMap<String, Vec<Detection>> = Default::default();
    for d in raw {
        by_label.entry(d.label.clone()).or_default().push(d);
    }
    for (_label, mut group) in by_label {
        group.sort_by(|a, b| {
            b.confidence
                .partial_cmp(&a.confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut kept: Vec<Detection> = Vec::new();
        for cand in group {
            if kept
                .iter()
                .any(|k| k.bbox.iou(&cand.bbox) >= config.iou_threshold)
            {
                continue;
            }
            kept.push(cand);
        }
        filtered.extend(kept);
    }
    filtered.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    filtered.truncate(config.max_detections);
    Ok(filtered)
}
