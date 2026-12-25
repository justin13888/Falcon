//! ArcFace embedding via `ort`.
//!
//! Inputs:  `(1, 3, 112, 112)` f32 RGB CHW normalized to `[-1, 1]` via the
//!          pinned ArcFace/InsightFace convention `(x/255 − 0.5)/0.5`.
//!          Standard `arcface.onnx` exports are trained with
//!          mean/std 127.5; feeding `[0, 1]` silently degrades embeddings.
//! Outputs: `(1, 512)` f32 embedding, L2-normalized here before return.

use std::sync::Arc;

use async_trait::async_trait;
use image::DynamicImage;
use ndarray::Array4;
use ort::session::Session;
use parking_lot::Mutex;
use tracing::{info, instrument};

use crate::error::CvError;
use crate::face::{FaceEmbedder, FaceEmbedding};
use crate::image_ops::rgb_to_tensor_arcface;
use crate::model_store::ModelHandle;
use crate::ort_runtime::{SessionTuning, tuned_session};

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
    /// Load the model at `handle`, which [`crate::ModelStore::ensure`] has
    /// verified, on the execution provider and thread budget `tuning` names
    /// (adr/0012).
    ///
    /// # Errors
    ///
    /// [`CvError::ProviderUnavailable`] when `tuning` requires a provider the
    /// runtime lacks, and any ONNX Runtime error building the session.
    pub fn load(
        handle: &ModelHandle,
        config: ArcFaceConfig,
        tuning: &SessionTuning,
    ) -> Result<Self, CvError> {
        let (session, provider) = tuned_session(&handle.path, tuning)?;
        info!(
            model = %handle.path.display(),
            provider = provider.as_str(),
            intra_threads = tuning.intra_threads,
            "ArcFace session ready"
        );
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
        // Pinned ArcFace normalization: (x/255 − 0.5)/0.5 ⇒ [-1, 1].
        let input_tensor: Array4<f32> = rgb_to_tensor_arcface(&resized, self.config.input_size)?;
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
            let (_shape, slice): (&ort::value::Shape, &[f32]) =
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
