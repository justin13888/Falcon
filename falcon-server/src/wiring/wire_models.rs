//! Model wiring, per the selection matrix. Without its model, object
//! detection or the face stack is absent, and the audio classifier falls back
//! to an inert stub.

mod audio;
mod detectors;
mod extras;

use std::sync::Arc;

use falcon_core::{FaceConfig, FaceGallery, RuntimeSettings};
use falcon_db::Repositories;
use falcon_vision::{
    BatchDetector, CosineFaceMatcher, FaceDetector, FaceEmbedder, FaceEnroller, FaceMatcher,
    FaceRules, MatchRules,
};
use tracing::{info, warn};

use crate::face_memory::SealedFaces;

#[cfg(test)]
pub(super) use audio::select_audio_classifier_with;
pub(super) use audio::{AudioRig, analyzer_audio_frame, build_audio_rig};
pub(super) use detectors::{select_face_detector, select_face_embedder, select_object_detector};
#[cfg(test)]
pub(super) use detectors::{select_face_detector_with, select_face_embedder_with};
pub(super) use extras::{select_plates, select_search};
#[cfg(test)]
pub(super) use extras::{select_plates_with, select_search_with};

/// The analysis models `run_server` hands the scheduler and the API.
pub(super) struct Models {
    /// `None` when detection is off or its model is missing: no camera is
    /// analysed.
    pub(super) object_detector: Option<Arc<dyn BatchDetector>>,
    /// Present when `face.enabled` and both face models are installed; faces
    /// are only looked for on tracked people, so the stack is inert without
    /// the object detector.
    pub(super) faces: Option<falcon_vision::FaceStack>,
    pub(super) face_matcher: Arc<dyn FaceMatcher>,
    /// Embeds enrolled photos with the models of `faces` (adr/0073); present
    /// whenever `faces` is, object detector or not.
    pub(super) face_enroller: Option<Arc<FaceEnroller>>,
}

impl Models {
    /// Put the resolved models together under `face`'s rules: a matcher over
    /// `gallery`, and with both face models present a face stack for live
    /// matching, keeping faces in `memory` while that is on, and an enroller
    /// over the same two.
    pub(super) fn assemble(
        object_detector: Option<Arc<dyn BatchDetector>>,
        face_detector: Option<Arc<dyn FaceDetector>>,
        face_embedder: Option<Arc<dyn FaceEmbedder>>,
        gallery: Arc<dyn FaceGallery>,
        face: &FaceConfig,
        memory: &Arc<SealedFaces>,
    ) -> Self {
        let face_matcher: Arc<dyn FaceMatcher> = Arc::new(CosineFaceMatcher::new(
            gallery,
            MatchRules {
                threshold: face.match_threshold,
                margin: face.match_margin,
                unknown_below: face.unknown_threshold,
            },
        ));
        let faces = match (face_detector, face_embedder) {
            (Some(detector), Some(embedder)) => Some(falcon_vision::FaceStack {
                detector,
                embedder,
                matcher: face_matcher.clone(),
                rules: FaceRules {
                    min_size: face.min_face_size as f32,
                    min_sharpness: face.min_sharpness,
                    min_confidence: face.recognition_confidence,
                    match_frames: face.match_frames,
                },
                memory: memory.for_analysis(),
            }),
            _ => None,
        };
        let face_enroller = faces.as_ref().map(|stack| {
            Arc::new(FaceEnroller::new(
                stack.detector.clone(),
                stack.embedder.clone(),
            ))
        });
        Self {
            object_detector,
            faces,
            face_matcher,
            face_enroller,
        }
    }
}

/// Resolve every analysis model per the selection matrix. Faces nobody is
/// recognised by are kept in `memory` while it is on.
pub(super) async fn select(
    config: &RuntimeSettings,
    repos: &Repositories,
    memory: &Arc<SealedFaces>,
) -> eyre::Result<Models> {
    // Object detection master switch (adr/0011): `detection.enabled =
    // false`, or a missing model, leaves no camera analysed at all.
    let object_detector: Option<Arc<dyn BatchDetector>> = if config.detection.enabled {
        select_object_detector(&config.detection).await?
    } else {
        info!("detection.enabled = false; object detection skipped");
        None
    };
    if config.face.enabled && object_detector.is_none() {
        warn!(
            "face.enabled is set but object detection is not running: faces are only looked for \
             on tracked people (adr/0011), so no face matches will be produced"
        );
    }
    // Face detector + embedder per the matrix (Face detector / Face embedder
    // rows), gated on `face.enabled`. Each resolves its model through
    // `ModelStore`: present ⇒ the production ORT impl (RetinaFace / ArcFace),
    // missing ⇒ `None` with a loud startup warning, as in
    // `select_object_detector`. This
    // wires `face.detector_model_path`/`_sha256`, `face.embedder_model_path`/
    // `_sha256`, and `face.detector_confidence` to their consumers.
    let face_detector: Option<Arc<dyn FaceDetector>> = if config.face.enabled {
        select_face_detector(&config.face, &config.detection).await?
    } else {
        None
    };
    let face_embedder: Option<Arc<dyn FaceEmbedder>> = if config.face.enabled {
        select_face_embedder(&config.face, &config.detection).await?
    } else {
        None
    };
    // Face matcher: a `CosineFaceMatcher` is built unconditionally so the
    // API's face enrollment and deletion always have a handle to `refresh()`
    // after they commit. It is only handed to the scheduler for live matching
    // when `face.enabled`.
    let models = Models::assemble(
        object_detector,
        face_detector,
        face_embedder,
        Arc::new(repos.clone()),
        &config.face,
        memory,
    );
    if let Err(e) = models.face_matcher.refresh().await {
        warn!(error = %e, "face matcher initial refresh failed");
    }
    Ok(models)
}
