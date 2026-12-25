//! The opt-in plate and search models.

use std::sync::Arc;

use falcon_core::{PlateConfig, SearchConfig};
use falcon_vision::{
    ClipEmbedder, CvError, ModelHandle, ModelStore, OrtClip, OrtPlateReader, PlateReader,
    PlateRules, PlateStack, ensure_ort_runtime,
};
use tracing::{info, warn};

/// Plate reading per the [server/wiring] matrix (Plate reader row), or `None`
/// with `plates.enabled = false`, the default, when no model is looked for
/// (adr/0080). `vehicles_found` says whether object detection runs.
///
/// - **both files present (verified)** → [`OrtPlateReader`];
/// - **either absent** → `None` + startup `warn!`: no plate is read;
/// - **integrity failure** / any other error → propagated so startup aborts.
pub(in crate::wiring) async fn select_plates(
    plates: &PlateConfig,
    vehicles_found: bool,
) -> Result<Option<PlateStack>, CvError> {
    select_plates_with(plates, vehicles_found, |detector, reader| {
        ensure_ort_runtime()?;
        Ok(Arc::new(OrtPlateReader::load(detector, reader)?))
    })
    .await
}

/// [`select_plates`] over an injectable `load`, so tests reach the
/// verified-model branch without an ONNX model or runtime.
pub(in crate::wiring) async fn select_plates_with(
    plates: &PlateConfig,
    vehicles_found: bool,
    load: impl FnOnce(&ModelHandle, &ModelHandle) -> Result<Arc<dyn PlateReader>, CvError>,
) -> Result<Option<PlateStack>, CvError> {
    if !plates.enabled {
        return Ok(None);
    }
    if !vehicles_found {
        warn!(
            "plates.enabled is set but object detection is not running: plates are only looked \
             for on tracked vehicles (adr/0080), so none will be read"
        );
        return Ok(None);
    }
    let models = async {
        let detector = ModelStore::ensure(
            &plates.detector_model_path,
            plates.detector_model_sha256.as_deref(),
        )
        .await?;
        let reader = ModelStore::ensure(
            &plates.reader_model_path,
            plates.reader_model_sha256.as_deref(),
        )
        .await?;
        Ok((detector, reader))
    };
    match models.await {
        Ok((detector, reader)) => {
            let loaded = load(&detector, &reader)?;
            info!(
                detector = %detector.path.display(),
                detector_sha256 = %detector.sha256,
                reader = %reader.path.display(),
                reader_sha256 = %reader.sha256,
                "licence plates: {} loaded",
                loaded.name()
            );
            Ok(Some(PlateStack::new(
                loaded,
                PlateRules {
                    min_confidence: plates.min_confidence,
                    match_frames: plates.match_frames,
                },
            )))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "LICENCE PLATES DISABLED: a model plates.enabled needs does not exist, so no \
                 plate will be read. Fetch the pinned models with `falcon models fetch --model \
                 plate-detector --model plate-reader`, or set plates.enabled = false."
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// The embedder events are searched in words with (adr/0081), per the
/// [server/wiring] matrix (Event search row), or `None` with
/// `search.enabled = false`, the default, when no model is looked for.
///
/// - **all three files present (verified)** → [`OrtClip`];
/// - **one absent** → `None` + startup `warn!`: nothing is embedded, and a
///   search answers 503;
/// - **integrity failure** / any other error → propagated so startup aborts.
pub(in crate::wiring) async fn select_search(
    search: &SearchConfig,
) -> Result<Option<Arc<dyn ClipEmbedder>>, CvError> {
    select_search_with(search, |image, text, vocabulary| {
        ensure_ort_runtime()?;
        Ok(Arc::new(OrtClip::load(image, text, vocabulary)?))
    })
    .await
}

/// [`select_search`] over an injectable `load`, so tests reach the
/// verified-model branch without an ONNX model or runtime.
pub(in crate::wiring) async fn select_search_with(
    search: &SearchConfig,
    load: impl FnOnce(
        &ModelHandle,
        &ModelHandle,
        &ModelHandle,
    ) -> Result<Arc<dyn ClipEmbedder>, CvError>,
) -> Result<Option<Arc<dyn ClipEmbedder>>, CvError> {
    if !search.enabled {
        return Ok(None);
    }
    let models = async {
        let image = ModelStore::ensure(
            &search.image_model_path,
            search.image_model_sha256.as_deref(),
        )
        .await?;
        let text = ModelStore::ensure(&search.text_model_path, search.text_model_sha256.as_deref())
            .await?;
        let vocabulary =
            ModelStore::ensure(&search.vocabulary_path, search.vocabulary_sha256.as_deref())
                .await?;
        Ok((image, text, vocabulary))
    };
    match models.await {
        Ok((image, text, vocabulary)) => {
            let loaded = load(&image, &text, &vocabulary)?;
            info!(
                image = %image.path.display(),
                image_sha256 = %image.sha256,
                text = %text.path.display(),
                text_sha256 = %text.sha256,
                "event search: CLIP loaded"
            );
            Ok(Some(loaded))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "EVENT SEARCH DISABLED: a model search.enabled needs does not exist, so events \
                 cannot be searched in words. Fetch the pinned models with `falcon models fetch \
                 --model clip-image --model clip-text --model clip-vocabulary`, or set \
                 search.enabled = false."
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
