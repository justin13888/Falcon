//! The sound classifier and the queue that feeds it.

use std::sync::Arc;

use falcon_core::{AudioConfig, DetectionConfig};
use falcon_vision::{
    AnalyzerAudioFrame, AudioBatchConfig, AudioBatchScheduler, AudioClassifier, AudioStreamSpec,
    BatchAudioScorer, CvError, G711Law, ModelHandle, ModelStore, OrtYamnetClassifier,
    SessionTuning, StubAudioClassifier, YamnetConfig, ensure_ort_runtime,
};
use tracing::{info, warn};

use super::detectors::session_tuning;

/// Capacity of the hand-off channel between the per-camera audio tees and the
/// audio analyzer. Sized for a few seconds of coded audio frames across the
/// camera set (~50 AAC access units/s/camera); the tee's `try_send` drops on
/// overflow, so a stalled analyzer costs analysis latency, never recording
/// throughput.
const AUDIO_FRAME_QUEUE_CAPACITY: usize = 256;

/// Resolve the audio classifier, mirroring
/// [`select_object_detector`](super::detectors::select_object_detector) exactly:
/// `audio.model_path` through [`ModelStore::ensure`], verifying
/// `audio.model_sha256` when set:
///
/// - **file present (verified)** → the production [`OrtYamnetClassifier`]
///   behind an [`AudioBatchScheduler`] batching windows across cameras
///   (16 kHz mono waveform in, 521 AudioSet scores mapped to the four pinned classes),
///   on the execution provider and thread budget `detection` configures;
/// - **file absent** → [`StubAudioClassifier`] + a prominent startup `warn!`
///   that audio classification is inert;
/// - **integrity failure** / any other error → propagated so startup aborts
///   (fail closed).
///
/// Callers gate on `audio.enabled` — with the subsystem off (the default)
/// this function is never reached and no classifier exists at all.
pub(in crate::wiring) async fn select_audio_classifier(
    audio: &AudioConfig,
    detection: &DetectionConfig,
) -> Result<Arc<dyn AudioClassifier>, CvError> {
    select_audio_classifier_with(audio, detection, load_yamnet).await
}

/// The production YAMNet loader [`select_audio_classifier`] hands
/// [`select_audio_classifier_with`].
fn load_yamnet(
    handle: &ModelHandle,
    config: YamnetConfig,
    tuning: &SessionTuning,
) -> Result<Arc<dyn BatchAudioScorer>, CvError> {
    ensure_ort_runtime()?;
    Ok(Arc::new(OrtYamnetClassifier::load(handle, config, tuning)?))
}

/// [`select_audio_classifier`] over an injectable scorer `load`, so tests
/// reach the verified-model branch without an ONNX model or runtime.
pub(in crate::wiring) async fn select_audio_classifier_with(
    audio: &AudioConfig,
    detection: &DetectionConfig,
    load: impl FnOnce(
        &ModelHandle,
        YamnetConfig,
        &SessionTuning,
    ) -> Result<Arc<dyn BatchAudioScorer>, CvError>,
) -> Result<Arc<dyn AudioClassifier>, CvError> {
    match ModelStore::ensure(&audio.model_path, audio.model_sha256.as_deref()).await {
        Ok(handle) => {
            let classifier = load(
                &handle,
                YamnetConfig {
                    confidence_threshold: audio.confidence_threshold,
                    ..YamnetConfig::default()
                },
                &session_tuning(detection),
            )?;
            info!(
                model = %handle.path.display(),
                sha256 = %handle.sha256,
                size = handle.size,
                max_batch = audio.max_batch,
                scorer = classifier.name(),
                "audio classification: YAMNet scorer loaded"
            );
            // Every camera's windows share batched runs (adr/0020).
            let scheduler = AudioBatchScheduler::start(
                classifier,
                AudioBatchConfig {
                    max_batch: audio.max_batch as usize,
                    ..AudioBatchConfig::default()
                },
            )?;
            Ok(Arc::new(scheduler))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "AUDIO CLASSIFICATION DISABLED: audio.model_path does not exist, falling back to \
                 an inert StubAudioClassifier — no sound events will be produced and no sound \
                 can trigger recording. Provision a YAMNet ONNX model at this path, or set \
                 audio.enabled = false to silence this."
            );
            Ok(Arc::new(StubAudioClassifier::default()))
        }
        Err(e) => Err(e),
    }
}

/// Everything the audio subsystem needs at wiring time, or `None` when
/// `audio.enabled = false` — in which case **nothing** audio-related exists:
/// no classifier, no channel, no tee sender, and (at the spawn site) no
/// analyzer task.
pub(in crate::wiring) struct AudioRig {
    pub(in crate::wiring) classifier: Arc<dyn AudioClassifier>,
    pub(in crate::wiring) frames_tx: tokio::sync::mpsc::Sender<falcon_ingest::AudioFrameNotice>,
    pub(in crate::wiring) frames_rx: tokio::sync::mpsc::Receiver<falcon_ingest::AudioFrameNotice>,
}

impl std::fmt::Debug for AudioRig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioRig")
            .field("classifier", &self.classifier.name())
            .finish_non_exhaustive()
    }
}

pub(in crate::wiring) async fn build_audio_rig(
    audio: &AudioConfig,
    detection: &DetectionConfig,
) -> Result<Option<AudioRig>, CvError> {
    if !audio.enabled {
        return Ok(None);
    }
    let classifier = select_audio_classifier(audio, detection).await?;
    let (frames_tx, frames_rx) = tokio::sync::mpsc::channel(AUDIO_FRAME_QUEUE_CAPACITY);
    Ok(Some(AudioRig {
        classifier,
        frames_tx,
        frames_rx,
    }))
}

/// Map one teed audio frame onto the analyzer's crate-local shape (the
/// analyzer's own decode contract). Frames from a session whose audio
/// parameters the analyzer cannot decode from (no audio params at all, Opus,
/// or PCM with no companding law) are skipped; ingest only SETUPs supported
/// codecs, so these are defensive.
pub(in crate::wiring) fn analyzer_audio_frame(
    n: falcon_ingest::AudioFrameNotice,
) -> Option<AnalyzerAudioFrame> {
    let params = n.params.audio.as_ref()?;
    let spec = match params.codec {
        falcon_media::AudioCodec::Aac => AudioStreamSpec::Aac {
            audio_specific_config: params.audio_specific_config.clone(),
        },
        falcon_media::AudioCodec::Pcm => AudioStreamSpec::G711 {
            law: match params.law? {
                falcon_media::PcmLaw::Ulaw => G711Law::Ulaw,
                falcon_media::PcmLaw::Alaw => G711Law::Alaw,
            },
        },
        // Opus is never SETUP today.
        falcon_media::AudioCodec::Opus => return None,
    };
    Some(AnalyzerAudioFrame {
        camera_id: n.camera_id,
        payload: n.payload,
        spec,
    })
}
