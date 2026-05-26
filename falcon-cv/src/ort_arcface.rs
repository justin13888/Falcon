//! ArcFace embedding via `ort`.
//!
//! Inputs:  `(1, 3, 112, 112)` f32 in `[-1, 1]` (or `[0, 1]` depending on the
//!          model -- this impl uses `[0, 1]` which matches the most common
//!          OpenVINO Model Zoo export. Configure the normalization in
//!          `ArcFaceConfig` if your model expects something different.)
//! Outputs: `(1, 512)` f32 embedding.

use std::sync::Arc;

use async_trait::async_trait;
use image::DynamicImage;
use ndarray::Array4;
use ort::session::Session;
use parking_lot::Mutex;
use tracing::instrument;

use crate::error::CvError;
use crate::face::{FaceEmbedder, FaceEmbedding};
use crate::image_ops::rgb_to_tensor;
use crate::model_store::ModelHandle;

#[derive(Debug, Clone)]
pub struct ArcFaceConfig {
    pub input_size: u32,
    pub dimension: usize,
}

impl Default for ArcFaceConfig {
    fn default() -> Self {
        Self {
            input_size: 112,
            dimension: 512,
        }
    }
}

pub struct OrtArcFaceEmbedder {
    session: Arc<Mutex<Session>>,
    config: ArcFaceConfig,
}

impl std::fmt::Debug for OrtArcFaceEmbedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrtArcFaceEmbedder")
            .field("input_size", &self.config.input_size)
            .field("dimension", &self.config.dimension)
            .finish_non_exhaustive()
    }
}

impl OrtArcFaceEmbedder {
    pub fn load(handle: &ModelHandle, config: ArcFaceConfig) -> Result<Self, CvError> {
        let session = Session::builder()?.commit_from_file(&handle.path)?;
        Ok(Self {
            session: Arc::new(Mutex::new(session)),
            config,
        })
    }
}

#[async_trait]
impl FaceEmbedder for OrtArcFaceEmbedder {
    #[instrument(skip(self, face_crop))]
    async fn embed(&self, face_crop: DynamicImage) -> Result<FaceEmbedding, CvError> {
        let resized = face_crop.resize_exact(
            self.config.input_size,
            self.config.input_size,
            image::imageops::FilterType::Triangle,
        );
        let input_tensor: Array4<f32> = rgb_to_tensor(&resized, self.config.input_size);
        let session = self.session.clone();
        let dim = self.config.dimension;
        let embedding = tokio::task::spawn_blocking(move || -> Result<Vec<f32>, CvError> {
            use ort::value::TensorRef;
            let mut guard = session.lock();
            let input_value = TensorRef::from_array_view(input_tensor.view())?;
            let outputs = guard.run(ort::inputs![input_value])?;
            let (_name, first_output) = outputs
                .iter()
                .next()
                .ok_or_else(|| CvError::Scheduler("no outputs from arcface".into()))?;
            let (_shape, slice): (&ort::tensor::Shape, &[f32]) =
                first_output.try_extract_tensor::<f32>()?;
            if slice.len() < dim {
                return Err(CvError::Scheduler(format!(
                    "arcface output too short: got {}, expected {dim}",
                    slice.len()
                )));
            }
            let mut v: Vec<f32> = slice.iter().take(dim).copied().collect();
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            if norm > 0.0 {
                for x in &mut v {
                    *x /= norm;
                }
            }
            Ok(v)
        })
        .await
        .map_err(|e| CvError::Scheduler(format!("blocking task panicked: {e}")))??;
        Ok(embedding)
    }

    fn dimension(&self) -> usize {
        self.config.dimension
    }

    fn name(&self) -> &'static str {
        "ort-arcface"
    }
}
