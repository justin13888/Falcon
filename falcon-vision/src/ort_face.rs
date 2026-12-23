//! Face detector selection by model layout (adr/0055).
//!
//! The configuration names a face detector file, not a family: the file's
//! output heads decide the decoder. RetinaFace exports have three heads,
//! SCRFD exports six (no landmarks) or nine.

use std::sync::Arc;

use tracing::info;

use crate::error::CvError;
use crate::face::FaceDetector;
use crate::model_store::ModelHandle;
use crate::ort_retinaface::{OrtRetinaFaceDetector, RetinaFaceConfig};
use crate::ort_runtime::{SessionTuning, tuned_session};
use crate::ort_scrfd::{OrtScrfdDetector, ScrfdConfig};

/// The face detector families Falcon decodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaceDetectorFamily {
    /// InsightFace SCRFD, the pinned default.
    Scrfd,
    /// RetinaFace with three prior-box heads.
    RetinaFace,
}

impl FaceDetectorFamily {
    /// The family whose decoder reads a model with `outputs` output tensors,
    /// or `None` when no decoder does.
    #[must_use]
    pub fn from_output_count(outputs: usize) -> Option<Self> {
        match outputs {
            3 => Some(Self::RetinaFace),
            6 | 9 => Some(Self::Scrfd),
            _ => None,
        }
    }
}

/// Load the face detector the verified model at `handle` holds, keeping
/// faces scoring at least `confidence_threshold`, on the execution provider
/// and thread budget `tuning` names (adr/0012).
///
/// # Errors
///
/// [`CvError::Scheduler`] when the model's output count matches no family,
/// [`CvError::ProviderUnavailable`] when `tuning` requires a provider the
/// runtime lacks, and any ONNX Runtime error building the session.
pub fn load_face_detector(
    handle: &ModelHandle,
    confidence_threshold: f32,
    tuning: &SessionTuning,
) -> Result<(Arc<dyn FaceDetector>, FaceDetectorFamily), CvError> {
    let (session, provider) = tuned_session(&handle.path, tuning)?;
    let outputs = session.outputs().len();
    let family = FaceDetectorFamily::from_output_count(outputs).ok_or_else(|| {
        CvError::Scheduler(format!(
            "face detector {} has {outputs} outputs; expected 3 (RetinaFace) or 6 or 9 (SCRFD)",
            handle.path.display()
        ))
    })?;
    info!(
        ?family,
        outputs,
        provider = provider.as_str(),
        intra_threads = tuning.intra_threads,
        "face detector family selected by model layout"
    );
    let detector: Arc<dyn FaceDetector> = match family {
        FaceDetectorFamily::Scrfd => Arc::new(OrtScrfdDetector::from_session(
            session,
            ScrfdConfig {
                confidence_threshold,
                ..ScrfdConfig::default()
            },
        )?),
        FaceDetectorFamily::RetinaFace => Arc::new(OrtRetinaFaceDetector::from_session(
            session,
            RetinaFaceConfig {
                confidence_threshold,
                ..RetinaFaceConfig::default()
            },
        )),
    };
    Ok((detector, family))
}

#[cfg(test)]
mod tests {
    use falcon_core::ExecutionProvider;

    use super::*;

    /// The session is built on the provider the tuning requires: on a
    /// runtime without OpenVINO, requiring it fails the load instead of
    /// running the detector on the CPU provider.
    #[tokio::test]
    #[ignore = "requires ORT_DYLIB_PATH to name the shipped, CPU-only ONNX Runtime"]
    async fn a_required_provider_the_runtime_lacks_fails_the_load() {
        crate::ensure_ort_runtime().unwrap();
        let model = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/identity.onnx");
        let handle = crate::ModelStore::ensure(model, None).await.unwrap();
        let tuning = SessionTuning {
            provider: ExecutionProvider::Openvino,
            ..SessionTuning::default()
        };
        let Err(err) = load_face_detector(&handle, 0.5, &tuning) else {
            panic!("a one-output model on a missing provider must not load");
        };
        assert!(
            matches!(err, CvError::ProviderUnavailable(_)),
            "the provider is checked before the model layout: {err}"
        );
    }

    #[test]
    fn output_count_selects_the_family() {
        assert_eq!(
            FaceDetectorFamily::from_output_count(3),
            Some(FaceDetectorFamily::RetinaFace)
        );
        assert_eq!(
            FaceDetectorFamily::from_output_count(6),
            Some(FaceDetectorFamily::Scrfd)
        );
        assert_eq!(
            FaceDetectorFamily::from_output_count(9),
            Some(FaceDetectorFamily::Scrfd)
        );
        for n in [0, 1, 2, 4, 5, 7, 8, 10] {
            assert_eq!(
                FaceDetectorFamily::from_output_count(n),
                None,
                "{n} outputs"
            );
        }
    }
}
