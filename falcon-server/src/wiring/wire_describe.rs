//! Model wiring for the descriptions of events, per the selection matrix's
//! Event descriptions row (adr/0083).

use std::sync::Arc;

use falcon_core::DescriptionConfig;
use falcon_vision::{CvError, Describer, ModelHandle, ModelStore, OrtSmolVlm, ensure_ort_runtime};
use tracing::{info, warn};

/// The files a description needs.
pub(super) struct DescriptionModels {
    pub(super) vision: ModelHandle,
    pub(super) embeddings: ModelHandle,
    pub(super) decoder: ModelHandle,
    pub(super) vocabulary: ModelHandle,
}

/// The model events are described by, or `None` with
/// `descriptions.enabled = false`, the default, when no file is looked for.
///
/// - **all four files present (verified)** → [`OrtSmolVlm`];
/// - **one absent** → `None` + startup `warn!`: nothing is described;
/// - **integrity failure** / any other error → propagated so startup aborts.
pub(super) async fn select(
    descriptions: &DescriptionConfig,
) -> Result<Option<Arc<dyn Describer>>, CvError> {
    select_with(descriptions, |models| {
        ensure_ort_runtime()?;
        Ok(Arc::new(OrtSmolVlm::load(
            &models.vision,
            &models.embeddings,
            &models.decoder,
            &models.vocabulary,
        )?))
    })
    .await
}

/// [`select`] over an injectable `load`, so tests reach the verified-model
/// branch without an ONNX model or runtime.
pub(super) async fn select_with(
    descriptions: &DescriptionConfig,
    load: impl FnOnce(&DescriptionModels) -> Result<Arc<dyn Describer>, CvError>,
) -> Result<Option<Arc<dyn Describer>>, CvError> {
    if !descriptions.enabled {
        return Ok(None);
    }
    let c = descriptions;
    let models = async {
        Ok(DescriptionModels {
            vision: ModelStore::ensure(&c.vision_model_path, c.vision_model_sha256.as_deref())
                .await?,
            embeddings: ModelStore::ensure(
                &c.embeddings_model_path,
                c.embeddings_model_sha256.as_deref(),
            )
            .await?,
            decoder: ModelStore::ensure(&c.decoder_model_path, c.decoder_model_sha256.as_deref())
                .await?,
            vocabulary: ModelStore::ensure(&c.vocabulary_path, c.vocabulary_sha256.as_deref())
                .await?,
        })
    };
    match models.await {
        Ok(models) => {
            let loaded = load(&models)?;
            info!(
                vision = %models.vision.path.display(),
                vision_sha256 = %models.vision.sha256,
                decoder = %models.decoder.path.display(),
                decoder_sha256 = %models.decoder.sha256,
                "event descriptions (experimental): SmolVLM loaded"
            );
            Ok(Some(loaded))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "EVENT DESCRIPTIONS DISABLED: a file descriptions.enabled needs does not exist, so \
                 no event will be described. Fetch the pinned files with `falcon models fetch \
                 --model smolvlm-vision --model smolvlm-embeddings --model smolvlm-decoder --model \
                 smolvlm-vocabulary`, or set descriptions.enabled = false."
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
