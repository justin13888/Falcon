//! YOLO ONNX object detector backed by `ort` (adr/0012).
//!
//! The production [`ObjectDetector`] and [`BatchDetector`]. The default
//! model is YOLO11n or YOLOv8n exported at 320x320 and quantised to INT8;
//! ONNX Runtime runs a quantised (QDQ) graph like any other, so nothing here
//! depends on the precision. The model-gated integration test drives it
//! against a real file.
//!
//! Inputs:  `(N, 3, S, S)` f32 in `[0, 1]`, RGB CHW, letterboxed
//! Outputs: `(N, 84, P)` or `(N, P, 84)`: 4 box coordinates and 80 class
//! scores for each of `P` predictions
//!
//! A model exported with a fixed batch of one runs a batch as consecutive
//! calls; one with a dynamic batch dimension runs it as one call. A model
//! with a fixed input side runs at that side whatever the configuration
//! says.

use std::sync::Arc;

use async_trait::async_trait;
use image::{DynamicImage, RgbImage};
use ndarray::{Array4, Axis};
use ort::session::Session;
use parking_lot::Mutex;
use tracing::{info, instrument, warn};

use crate::analysis::BatchDetector;
use crate::coco::{COCO_CLASSES, label_for_class};
use crate::detector::{BoundingBox, Detection, ObjectDetector};
use crate::error::CvError;
use crate::image_ops::{letterbox, rgb_to_tensor, unletterbox_bbox};
use crate::model_store::ModelHandle;
use crate::ort_runtime::{ProviderChoice, SessionTuning, tuned_session};

/// Box coordinates plus the 80 COCO class scores.
const ATTRIBUTES: usize = 84;

/// YOLO-family inference parameters.
#[derive(Debug, Clone)]
pub struct YoloConfig {
    /// Square input side, used when the model's own is dynamic.
    pub input_size: u32,
    pub confidence_threshold: f32,
    pub iou_threshold: f32,
    pub max_detections: usize,
}

impl Default for YoloConfig {
    fn default() -> Self {
        Self {
            input_size: 320,
            confidence_threshold: 0.45,
            iou_threshold: 0.5,
            max_detections: 300,
        }
    }
}

pub struct OrtYoloDetector {
    session: Arc<Mutex<Session>>,
    config: YoloConfig,
    /// The model takes more than one image per call.
    dynamic_batch: bool,
    provider: ProviderChoice,
}

impl std::fmt::Debug for OrtYoloDetector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrtYoloDetector")
            .field("input_size", &self.config.input_size)
            .field("dynamic_batch", &self.dynamic_batch)
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

/// Where one image sits inside its letterboxed input.
#[derive(Debug, Clone, Copy)]
struct Letterbox {
    src_w: u32,
    src_h: u32,
    scale: f32,
    pad_x: u32,
    pad_y: u32,
}

impl OrtYoloDetector {
    /// Load on the default tuning: the CPU provider, or OpenVINO when the
    /// runtime has it, with one intra-op thread. The caller is expected to
    /// have run [`crate::ModelStore::ensure`].
    pub fn load(handle: &ModelHandle, config: YoloConfig) -> Result<Self, CvError> {
        Self::load_tuned(handle, config, &SessionTuning::default())
    }

    /// Load on an explicit provider and thread budget (adr/0012).
    pub fn load_tuned(
        handle: &ModelHandle,
        mut config: YoloConfig,
        tuning: &SessionTuning,
    ) -> Result<Self, CvError> {
        let (session, provider) = tuned_session(&handle.path, tuning)?;
        let shape: Option<Vec<i64>> = session
            .inputs()
            .first()
            .and_then(|input| input.dtype().tensor_shape())
            .map(|shape| shape.to_vec());
        let dynamic_batch = shape
            .as_ref()
            .and_then(|s| s.first())
            .is_none_or(|d| *d < 0);
        if let Some(side) = shape.as_ref().and_then(|s| s.get(2)).copied()
            && side > 0
            && side as u32 != config.input_size
        {
            warn!(
                model = %handle.path.display(),
                model_input = side,
                configured = config.input_size,
                "detector model has a fixed input side that differs from detection.input_size; \
                 running at the model's"
            );
            config.input_size = side as u32;
        }
        info!(
            provider = provider.as_str(),
            input_size = config.input_size,
            dynamic_batch,
            intra_threads = tuning.intra_threads,
            "YOLO session ready"
        );
        Ok(Self {
            session: Arc::new(Mutex::new(session)),
            config,
            dynamic_batch,
            provider,
        })
    }

    /// The provider the session runs on.
    #[must_use]
    pub fn provider(&self) -> ProviderChoice {
        self.provider
    }

    /// Run the model over `images`, letterboxing each. Blocking.
    fn infer(&self, images: &[DynamicImage]) -> Result<Vec<Vec<Detection>>, CvError> {
        let size = self.config.input_size;
        let mut boxes = Vec::with_capacity(images.len());
        let mut tensors = Vec::with_capacity(images.len());
        for image in images {
            let (lb, scale, pad_x, pad_y) = letterbox(image, size);
            tensors.push(rgb_to_tensor(&lb, size)?);
            boxes.push(Letterbox {
                src_w: image.width(),
                src_h: image.height(),
                scale,
                pad_x,
                pad_y,
            });
        }
        let mut session = self.session.lock();
        if self.dynamic_batch && tensors.len() > 1 {
            let views: Vec<_> = tensors.iter().map(|t| t.view()).collect();
            let batch = ndarray::concatenate(Axis(0), &views)
                .map_err(|e| CvError::Scheduler(format!("batch tensor: {e}")))?;
            run(&mut session, &batch, &boxes, &self.config)
        } else {
            let mut out = Vec::with_capacity(tensors.len());
            for (tensor, lb) in tensors.iter().zip(&boxes) {
                out.extend(run(
                    &mut session,
                    tensor,
                    std::slice::from_ref(lb),
                    &self.config,
                )?);
            }
            Ok(out)
        }
    }
}

#[async_trait]
impl ObjectDetector for OrtYoloDetector {
    #[instrument(skip(self, image), fields(width = image.width(), height = image.height()))]
    async fn detect(&self, image: DynamicImage) -> Result<Vec<Detection>, CvError> {
        let this = Self {
            session: self.session.clone(),
            config: self.config.clone(),
            dynamic_batch: self.dynamic_batch,
            provider: self.provider,
        };
        // Inference is CPU-blocking; offload.
        let mut out = tokio::task::spawn_blocking(move || this.infer(&[image]))
            .await
            .map_err(|e| CvError::Scheduler(format!("blocking task panicked: {e}")))??;
        Ok(out.pop().unwrap_or_default())
    }

    fn labels(&self) -> &[&'static str] {
        &COCO_CLASSES
    }

    fn name(&self) -> &'static str {
        "ort-yolo"
    }
}

impl BatchDetector for OrtYoloDetector {
    fn detect_batch(&self, crops: &[RgbImage]) -> Result<Vec<Vec<Detection>>, CvError> {
        let images: Vec<DynamicImage> = crops
            .iter()
            .map(|c| DynamicImage::ImageRgb8(c.clone()))
            .collect();
        self.infer(&images)
    }

    fn input_size(&self) -> u32 {
        self.config.input_size
    }

    fn name(&self) -> &'static str {
        "ort-yolo"
    }
}

/// One session call over a `(N, 3, S, S)` tensor.
fn run(
    session: &mut Session,
    input: &Array4<f32>,
    boxes: &[Letterbox],
    config: &YoloConfig,
) -> Result<Vec<Vec<Detection>>, CvError> {
    use ort::value::TensorRef;
    let input_value = TensorRef::from_array_view(input.view())?;
    let outputs = session.run(ort::inputs![input_value])?;
    let (_name, first_output) = outputs
        .iter()
        .next()
        .ok_or_else(|| CvError::Scheduler("no outputs from yolo".into()))?;
    let (shape, buf): (&ort::value::Shape, &[f32]) = first_output.try_extract_tensor::<f32>()?;
    let dims: &[i64] = shape;
    boxes
        .iter()
        .enumerate()
        .map(|(index, lb)| decode(buf, dims, index, *lb, config))
        .collect()
}

/// Decode, threshold and suppress the predictions of batch item `index`.
fn decode(
    buf: &[f32],
    dims: &[i64],
    index: usize,
    lb: Letterbox,
    config: &YoloConfig,
) -> Result<Vec<Detection>, CvError> {
    let (preds, attrs_first) = match dims {
        [_, a, p] if *a == ATTRIBUTES as i64 => (*p as usize, true),
        [_, p, a] if *a == ATTRIBUTES as i64 => (*p as usize, false),
        _ => {
            return Err(CvError::Scheduler(format!(
                "unexpected yolo output shape: {dims:?}"
            )));
        }
    };
    let base = index * ATTRIBUTES * preds;
    if buf.len() < base + ATTRIBUTES * preds {
        return Err(CvError::Scheduler(format!(
            "yolo output too short for batch item {index}: {dims:?}"
        )));
    }
    let read = |attr: usize, pred: usize| -> f32 {
        let offset = if attrs_first {
            attr * preds + pred
        } else {
            pred * ATTRIBUTES + attr
        };
        buf.get(base + offset).copied().unwrap_or(0.0)
    };

    let mut raw: Vec<Detection> = Vec::new();
    for i in 0..preds {
        let mut best_idx = 0usize;
        let mut best_score = 0.0f32;
        for c in 0..(ATTRIBUTES - 4) {
            let s = read(4 + c, i);
            if s > best_score {
                best_score = s;
                best_idx = c;
            }
        }
        if best_score < config.confidence_threshold {
            continue;
        }
        let (cx, cy, w, h) = (read(0, i), read(1, i), read(2, i), read(3, i));
        let mapped = unletterbox_bbox(
            [cx - w / 2.0, cy - h / 2.0, cx + w / 2.0, cy + h / 2.0],
            lb.scale,
            lb.pad_x,
            lb.pad_y,
            lb.src_w,
            lb.src_h,
        );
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
    Ok(suppress(raw, config))
}

/// Per-class non-maximum suppression, best first, capped.
fn suppress(raw: Vec<Detection>, config: &YoloConfig) -> Vec<Detection> {
    let mut by_label: std::collections::HashMap<String, Vec<Detection>> = Default::default();
    for d in raw {
        by_label.entry(d.label.clone()).or_default().push(d);
    }
    let mut filtered: Vec<Detection> = Vec::new();
    for (_label, mut group) in by_label {
        group.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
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
    filtered.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
    filtered.truncate(config.max_detections);
    filtered
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// A `(batch, 84, preds)` buffer with one prediction set per item.
    fn buffer(
        batch: usize,
        preds: usize,
        set: &[(usize, usize, [f32; 4], usize, f32)],
    ) -> Vec<f32> {
        let mut buf = vec![0.0; batch * ATTRIBUTES * preds];
        for &(item, pred, [cx, cy, w, h], class, score) in set {
            let base = item * ATTRIBUTES * preds;
            buf[base + pred] = cx;
            buf[base + preds + pred] = cy;
            buf[base + 2 * preds + pred] = w;
            buf[base + 3 * preds + pred] = h;
            buf[base + (4 + class) * preds + pred] = score;
        }
        buf
    }

    fn identity(side: u32) -> Letterbox {
        Letterbox {
            src_w: side,
            src_h: side,
            scale: 1.0,
            pad_x: 0,
            pad_y: 0,
        }
    }

    #[test]
    fn each_batch_item_decodes_its_own_predictions() {
        let buf = buffer(
            2,
            3,
            &[
                (0, 1, [50.0, 50.0, 20.0, 20.0], 0, 0.9),
                (1, 2, [100.0, 80.0, 40.0, 20.0], 2, 0.8),
            ],
        );
        let dims = [2, ATTRIBUTES as i64, 3];
        let config = YoloConfig::default();
        let first = decode(&buf, &dims, 0, identity(320), &config).unwrap();
        let second = decode(&buf, &dims, 1, identity(320), &config).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].label, "person");
        assert_eq!(first[0].bbox.as_array(), [40.0, 40.0, 60.0, 60.0]);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].label, "car");
        assert_eq!(second[0].bbox.as_array(), [80.0, 70.0, 120.0, 90.0]);
    }

    #[test]
    fn letterbox_offsets_are_undone() {
        let buf = buffer(1, 1, &[(0, 0, [160.0, 160.0, 20.0, 20.0], 0, 0.9)]);
        // A 640x320 source letterboxed into 320: scale 0.5, 80 rows of pad.
        let lb = Letterbox {
            src_w: 640,
            src_h: 320,
            scale: 0.5,
            pad_x: 0,
            pad_y: 80,
        };
        let found = decode(
            &buf,
            &[1, ATTRIBUTES as i64, 1],
            0,
            lb,
            &YoloConfig::default(),
        )
        .unwrap();
        assert_eq!(found[0].bbox.as_array(), [300.0, 140.0, 340.0, 180.0]);
    }

    #[test]
    fn below_threshold_and_overlapping_boxes_are_dropped() {
        let buf = buffer(
            1,
            3,
            &[
                (0, 0, [50.0, 50.0, 20.0, 20.0], 0, 0.9),
                (0, 1, [51.0, 50.0, 20.0, 20.0], 0, 0.8),
                (0, 2, [200.0, 200.0, 20.0, 20.0], 0, 0.1),
            ],
        );
        let found = decode(
            &buf,
            &[1, ATTRIBUTES as i64, 3],
            0,
            identity(320),
            &YoloConfig::default(),
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert!((found[0].confidence - 0.9).abs() < f32::EPSILON);
    }

    #[test]
    fn short_or_misshapen_outputs_are_errors() {
        let config = YoloConfig::default();
        assert!(decode(&[0.0; 10], &[1, 7, 3], 0, identity(320), &config).is_err());
        let buf = buffer(1, 3, &[]);
        assert!(decode(&buf, &[2, ATTRIBUTES as i64, 3], 1, identity(320), &config).is_err());
    }
}
