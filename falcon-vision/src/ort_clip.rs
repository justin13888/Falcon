//! CLIP ViT-B/32 via `ort` (adr/0081), as two ONNX models:
//!
//! Pictures: `pixel_values`, `(1, 3, 224, 224)` f32 RGB CHW, normalized
//!           → `image_embeds`, `(1, D)` f32
//! Text:     `input_ids`, `(1, L)` i64 token ids, `L` at most 77
//!           → `text_embeds`, `(1, D)` f32

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::ExecutionProvider;
use ndarray::Array2;
use ort::session::Session;
use ort::value::{TensorRef, ValueType};
use parking_lot::Mutex;

use crate::clip::{ClipEmbedder, ClipTokenizer, image_input, unit};
use crate::error::CvError;
use crate::model_store::ModelHandle;
use crate::ort_runtime::{SessionTuning, tuned_session};

const IMAGE_OUTPUT: &str = "image_embeds";
const TEXT_OUTPUT: &str = "text_embeds";
/// Tokens in CLIP's vocabulary. The text model looks up each id in a table
/// of this many rows.
const VOCABULARY: usize = 49_408;

/// Both models, each on one CPU thread.
pub struct OrtClip {
    model_id: String,
    tokenizer: Arc<ClipTokenizer>,
    image: Arc<Mutex<Session>>,
    text: Arc<Mutex<Session>>,
}

impl std::fmt::Debug for OrtClip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrtClip")
            .field("model_id", &self.model_id)
            .finish_non_exhaustive()
    }
}

impl OrtClip {
    /// Load both models on the CPU provider with one thread each, whatever
    /// the object detector runs on: the time a picture takes is then what it
    /// costs, which is what paces the embedding of thumbnails.
    ///
    /// # Errors
    ///
    /// [`CvError::Scheduler`] when a file is not what is described above,
    /// [`CvError::Io`] when the vocabulary cannot be read, and any ONNX
    /// Runtime error building a session.
    pub fn load(
        image: &ModelHandle,
        text: &ModelHandle,
        vocabulary: &ModelHandle,
    ) -> Result<Self, CvError> {
        let refused = |what: &str, file: &ModelHandle, why: &str| {
            CvError::Scheduler(format!("{what} {}: {why}", file.path.display()))
        };
        let tokenizer = ClipTokenizer::parse(&std::fs::read_to_string(&vocabulary.path)?)
            .map_err(|e| refused("CLIP vocabulary", vocabulary, &e))?;
        if tokenizer.len() != VOCABULARY {
            let why = format!("{} tokens, not {VOCABULARY}", tokenizer.len());
            return Err(refused("CLIP vocabulary", vocabulary, &why));
        }
        let tuning = SessionTuning {
            provider: ExecutionProvider::Cpu,
            intra_threads: 1,
            ..SessionTuning::default()
        };
        let (image_session, _) = tuned_session(&image.path, &tuning)?;
        let (text_session, _) = tuned_session(&text.path, &tuning)?;
        let width = embedding_width(&image_session, IMAGE_OUTPUT).ok_or_else(|| {
            let why = format!("expected an `{IMAGE_OUTPUT}` output of a fixed width");
            refused("CLIP image model", image, &why)
        })?;
        if embedding_width(&text_session, TEXT_OUTPUT) != Some(width) {
            let why = format!("expected a `{TEXT_OUTPUT}` output of width {width}");
            return Err(refused("CLIP text model", text, &why));
        }
        Ok(Self {
            model_id: image.sha256.clone(),
            tokenizer: Arc::new(tokenizer),
            image: Arc::new(Mutex::new(image_session)),
            text: Arc::new(Mutex::new(text_session)),
        })
    }
}

/// The width of the embeddings `session` puts out as `output`.
fn embedding_width(session: &Session, output: &str) -> Option<i64> {
    let found = session.outputs().iter().find(|o| o.name() == output)?;
    match found.dtype() {
        ValueType::Tensor { shape, .. } => match shape.as_ref() {
            [_, width] if *width > 0 => Some(*width),
            _ => None,
        },
        _ => None,
    }
}

/// Run `work` on a blocking thread, as inference holds the CPU.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, CvError> + Send + 'static,
) -> Result<T, CvError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| CvError::Scheduler(format!("CLIP task: {e}")))?
}

/// Run a model of one input and take the embedding it puts out.
macro_rules! embedding {
    ($session:expr, $input:expr, $output:expr) => {{
        let mut session = $session.lock();
        let outputs = session.run(ort::inputs![TensorRef::from_array_view($input.view())?])?;
        let found = outputs
            .get($output)
            .ok_or_else(|| CvError::Scheduler(format!("CLIP: no `{}`", $output)))?;
        unit(found.try_extract_tensor::<f32>()?.1.to_vec())
    }};
}

#[async_trait]
impl ClipEmbedder for OrtClip {
    async fn embed_image(&self, file: Bytes) -> Result<Vec<f32>, CvError> {
        let session = self.image.clone();
        blocking(move || {
            let input = image_input(&image::load_from_memory(&file)?.into_rgb8());
            Ok(embedding!(session, input, IMAGE_OUTPUT))
        })
        .await
    }

    async fn embed_text(&self, text: &str) -> Result<Vec<f32>, CvError> {
        let (session, tokenizer) = (self.text.clone(), self.tokenizer.clone());
        let text = text.to_owned();
        blocking(move || {
            let tokens = tokenizer.encode(&text);
            let input = Array2::from_shape_vec((1, tokens.len()), tokens)
                .map_err(|e| CvError::Scheduler(format!("CLIP text input: {e}")))?;
            Ok(embedding!(session, input, TEXT_OUTPUT))
        })
        .await
    }

    fn model_id(&self) -> &str {
        &self.model_id
    }
}
