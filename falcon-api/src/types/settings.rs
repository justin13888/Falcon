//! The global runtime settings (adr/0046), read and replaced whole.
//!
//! The wire shape mirrors `falcon_core::RuntimeSettings` field for field,
//! with durations as `*_seconds` numbers (millisecond precision) and paths
//! as strings. Every field is required on the way in: a client reads the
//! document, changes what it needs and writes all of it back with the
//! revision it read.

use std::path::PathBuf;
use std::time::Duration;

use falcon_core::{
    AudioConfig, DescriptionConfig, DetectionConfig, FaceConfig, IngestConfig, PlateConfig,
    RuntimeSettings, SearchConfig,
};
use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};

/// The runtime settings, with the revision a write must name.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct Settings {
    /// Bumped by every save; 0 until the first one, when the defaults
    /// apply.
    pub revision: i64,
    /// When the settings were last saved; absent at revision 0.
    pub updated_at: Option<Timestamp>,
    pub ingest: IngestSettings,
    pub detection: DetectionSettings,
    pub face: FaceSettings,
    pub plates: PlateSettings,
    pub search: SearchSettings,
    pub descriptions: DescriptionSettings,
    pub audio: AudioSettings,
}

/// A whole new settings document. It replaces the stored one only while
/// `revision` is still the stored revision; otherwise the write is a 409.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct UpdateSettings {
    /// The revision the document was read at.
    pub revision: i64,
    pub ingest: IngestSettings,
    pub detection: DetectionSettings,
    pub face: FaceSettings,
    pub plates: PlateSettings,
    pub search: SearchSettings,
    pub descriptions: DescriptionSettings,
    pub audio: AudioSettings,
}

/// RTSP ingest tuning, for every camera.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct IngestSettings {
    /// Budget for each RTSP setup phase. Positive.
    pub connect_timeout_seconds: f64,
    /// Silence after which a session is torn down. Positive.
    pub read_timeout_seconds: f64,
    /// Malformed access units tolerated in a row. At least 1.
    pub max_consecutive_invalid_frames: u32,
}

/// Which ONNX Runtime execution provider runs the detector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionProvider {
    /// OpenVINO when the runtime offers it, else the CPU.
    Auto,
    /// OpenVINO only.
    Openvino,
    /// The CPU only.
    Cpu,
}

/// Object detection.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct DetectionSettings {
    pub enabled: bool,
    /// Frames a second each camera's analysis stream is sampled at, 0.5 to
    /// 30.
    pub analysis_fps: f64,
    /// Analysis lag past which a camera's results are late and it is
    /// sampled less often, until they come within half of this again; 0.1
    /// to 10.
    pub analysis_lag_threshold_seconds: f64,
    /// Rate that sampling is never lowered below, 0.5 to 30; at or above
    /// `analysis_fps` it is never lowered.
    pub analysis_fps_floor: f64,
    /// The detector ONNX model, as a path on the server.
    pub model_path: String,
    /// Lowercase hex SHA-256 the model must match.
    pub model_sha256: Option<String>,
    /// The model's square input side: 160 to 1280, a multiple of 32.
    pub input_size: u32,
    pub execution_provider: ExecutionProvider,
    /// OpenVINO `device_type`: `CPU`, `GPU` or `AUTO`.
    pub openvino_device: String,
    /// Cores for inference, up to 256; 0 is every core but one.
    pub inference_threads: u32,
    /// Motion regions per inference batch, 1 to 32.
    pub max_batch: u32,
    /// Motion regions one frame submits, 1 to 16.
    pub max_regions_per_frame: u32,
    /// Rows a frame is averaged down to for motion, 50 to 720.
    pub motion_frame_height: u32,
    /// Ask for a larger luma change in a contrasty scene.
    pub motion_contrast_normalization: bool,
    /// Time without motion reports while the background is learnt, at the
    /// start and after a lighting change; up to 60.
    pub motion_calibration_seconds: f64,
    /// Share of the frame that changes at once when a light is switched,
    /// 0.1 to 1.
    pub motion_lightswitch_fraction: f64,
    /// Time after which change that stays put is background; 1 to 3600.
    pub motion_static_time_seconds: f64,
    /// Consecutive frames with motion before inference, 1 to 30.
    pub motion_min_frames: u32,
    /// Minimum confidence to report, 0 to 1.
    pub confidence_threshold: f64,
    /// Debounce per camera and label.
    pub event_debounce_seconds: f64,
    /// Quiet time that closes a review item; at least 1.
    pub review_gap_seconds: f64,
    /// Decode failures in a row before a camera's analysis degrades; 0
    /// never degrades.
    pub decode_failure_threshold: u32,
    /// Detection rows held for retry while the database is down.
    pub write_retry_capacity: u32,
    /// Age after which a held row is dropped.
    pub write_retry_max_age_seconds: f64,
}

/// Face recognition.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct FaceSettings {
    pub enabled: bool,
    pub detector_model_path: String,
    pub detector_model_sha256: Option<String>,
    pub embedder_model_path: String,
    pub embedder_model_sha256: Option<String>,
    /// Least cosine similarity to an enrolled person that can name them,
    /// 0 to 1.
    pub match_threshold: f64,
    /// How much more alike to that person than to the next-best one a face
    /// must be to be named, 0 to 1.
    pub match_margin: f64,
    /// Below this similarity to everyone enrolled a face is unknown; from
    /// here up to `match_threshold` it cannot be told. 0 to 1.
    pub unknown_threshold: f64,
    /// Usable frames of a person that must agree before they are known or
    /// unknown, 1 to 20.
    pub match_frames: u32,
    /// Shorter side in pixels below which a face is seen but not recognised
    /// by, up to 1000.
    pub min_face_size: u32,
    /// Sharpness below which a face is seen but not recognised by; 0 takes
    /// any.
    pub min_sharpness: f64,
    /// Detection confidence below which a face is seen but not recognised
    /// by, 0 to 1.
    pub recognition_confidence: f64,
    /// Keep the best view of people who were not recognised, sealed under
    /// the master key, for administrators to enroll them from. Off deletes
    /// what was kept.
    pub memory_enabled: bool,
    /// How long such a face is kept, 1 hour to 90 days.
    pub memory_retention_seconds: f64,
    /// How many are kept, the newest first; 1 to 1000.
    pub memory_max_faces: u32,
    /// Minimum face detection confidence, 0 to 1.
    pub detector_confidence: f64,
}

/// Licence plates of tracked vehicles, kept only as long as the footage they
/// were read from. Off by default; needs object detection.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct PlateSettings {
    pub enabled: bool,
    pub detector_model_path: String,
    pub detector_model_sha256: Option<String>,
    pub reader_model_path: String,
    pub reader_model_sha256: Option<String>,
    /// How sure the reader must be of every character for a read to count,
    /// 0 to 1.
    pub min_confidence: f64,
    /// Reads of a vehicle that must agree before its plate is stored, 1 to
    /// 20.
    pub match_frames: u32,
}

/// Events searched in words, by a CLIP model that embeds their thumbnails.
/// Off by default.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct SearchSettings {
    pub enabled: bool,
    /// The ONNX model that embeds thumbnails. Another one embeds all of
    /// them anew.
    pub image_model_path: String,
    pub image_model_sha256: Option<String>,
    /// The ONNX model that embeds what is searched for, of the same CLIP.
    pub text_model_path: String,
    pub text_model_sha256: Option<String>,
    /// The text model's byte-pair vocabulary.
    pub vocabulary_path: String,
    pub vocabulary_sha256: Option<String>,
}

/// Events described in a sentence each, by a small model that runs on this
/// server. Experimental: it is often wrong about details, and about dark or
/// small pictures. Off by default.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct DescriptionSettings {
    pub enabled: bool,
    /// The ONNX model that sees the picture. Another one describes only the
    /// events that have no description.
    pub vision_model_path: String,
    pub vision_model_sha256: Option<String>,
    /// The ONNX model that turns tokens into the decoder's input.
    pub embeddings_model_path: String,
    pub embeddings_model_sha256: Option<String>,
    /// The ONNX model that writes the sentence.
    pub decoder_model_path: String,
    pub decoder_model_sha256: Option<String>,
    /// The vocabulary of the three.
    pub vocabulary_path: String,
    pub vocabulary_sha256: Option<String>,
}

/// Sound-event classification. Off by default.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct AudioSettings {
    pub enabled: bool,
    pub model_path: String,
    pub model_sha256: Option<String>,
    /// Minimum class score to report, 0 to 1.
    pub confidence_threshold: f64,
    /// Analysis windows per batch, 1 to 64.
    pub max_batch: u32,
    /// Debounce per camera and class.
    pub event_debounce_seconds: f64,
    /// Let a sound force recording on.
    pub trigger_recording: bool,
    /// Classes that may trigger recording: `sharp_sound`, `alarm`,
    /// `glass_break`, `speech`.
    pub trigger_classes: Vec<String>,
    /// How long a trigger holds recording on.
    pub trigger_cooldown_seconds: f64,
}

/// An `f32` as the `f64` it prints as, so `0.45` reads back as `0.45`
/// rather than `0.44999998807907104`.
pub(crate) fn wide(value: f32) -> f64 {
    value
        .to_string()
        .parse()
        .unwrap_or_else(|_| f64::from(value))
}

/// A wire number back to the `f32` the settings hold.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn narrow(value: f64) -> f32 {
    value as f32
}

fn seconds(value: Duration) -> f64 {
    value.as_secs_f64()
}

/// A wire duration, rounded to the millisecond the stored form keeps.
/// Negative, non-finite or absurd values are refused, naming `field`.
pub(crate) fn duration(field: &str, value: f64) -> Result<Duration, String> {
    if !value.is_finite() || value < 0.0 || value > 1.0e9 {
        return Err(format!(
            "{field} must be a finite number of seconds, 0 or more"
        ));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let millis = (value * 1000.0).round() as u64;
    Ok(Duration::from_millis(millis))
}

impl From<&IngestConfig> for IngestSettings {
    fn from(c: &IngestConfig) -> Self {
        Self {
            connect_timeout_seconds: seconds(c.connect_timeout),
            read_timeout_seconds: seconds(c.read_timeout),
            max_consecutive_invalid_frames: c.max_consecutive_invalid_frames,
        }
    }
}

impl IngestSettings {
    fn into_config(self) -> Result<IngestConfig, String> {
        Ok(IngestConfig {
            connect_timeout: duration(
                "ingest.connect_timeout_seconds",
                self.connect_timeout_seconds,
            )?,
            read_timeout: duration("ingest.read_timeout_seconds", self.read_timeout_seconds)?,
            max_consecutive_invalid_frames: self.max_consecutive_invalid_frames,
        })
    }
}

impl From<falcon_core::ExecutionProvider> for ExecutionProvider {
    fn from(p: falcon_core::ExecutionProvider) -> Self {
        match p {
            falcon_core::ExecutionProvider::Auto => Self::Auto,
            falcon_core::ExecutionProvider::Openvino => Self::Openvino,
            falcon_core::ExecutionProvider::Cpu => Self::Cpu,
        }
    }
}

impl From<ExecutionProvider> for falcon_core::ExecutionProvider {
    fn from(p: ExecutionProvider) -> Self {
        match p {
            ExecutionProvider::Auto => Self::Auto,
            ExecutionProvider::Openvino => Self::Openvino,
            ExecutionProvider::Cpu => Self::Cpu,
        }
    }
}

fn path(p: &std::path::Path) -> String {
    p.to_string_lossy().into_owned()
}

impl From<&DetectionConfig> for DetectionSettings {
    fn from(c: &DetectionConfig) -> Self {
        Self {
            enabled: c.enabled,
            analysis_fps: wide(c.analysis_fps),
            analysis_lag_threshold_seconds: seconds(c.analysis_lag_threshold),
            analysis_fps_floor: wide(c.analysis_fps_floor),
            model_path: path(&c.model_path),
            model_sha256: c.model_sha256.clone(),
            input_size: c.input_size,
            execution_provider: c.execution_provider.into(),
            openvino_device: c.openvino_device.clone(),
            inference_threads: c.inference_threads,
            max_batch: c.max_batch,
            max_regions_per_frame: c.max_regions_per_frame,
            motion_frame_height: c.motion_frame_height,
            motion_contrast_normalization: c.motion_contrast_normalization,
            motion_calibration_seconds: seconds(c.motion_calibration),
            motion_lightswitch_fraction: wide(c.motion_lightswitch_fraction),
            motion_static_time_seconds: seconds(c.motion_static_time),
            motion_min_frames: c.motion_min_frames,
            confidence_threshold: wide(c.confidence_threshold),
            event_debounce_seconds: seconds(c.event_debounce),
            review_gap_seconds: seconds(c.review_gap),
            decode_failure_threshold: c.decode_failure_threshold,
            write_retry_capacity: c.write_retry_capacity,
            write_retry_max_age_seconds: seconds(c.write_retry_max_age),
        }
    }
}

impl DetectionSettings {
    fn into_config(self) -> Result<DetectionConfig, String> {
        Ok(DetectionConfig {
            enabled: self.enabled,
            analysis_fps: narrow(self.analysis_fps),
            analysis_lag_threshold: duration(
                "detection.analysis_lag_threshold_seconds",
                self.analysis_lag_threshold_seconds,
            )?,
            analysis_fps_floor: narrow(self.analysis_fps_floor),
            model_path: PathBuf::from(self.model_path),
            model_sha256: self.model_sha256,
            input_size: self.input_size,
            execution_provider: self.execution_provider.into(),
            openvino_device: self.openvino_device,
            inference_threads: self.inference_threads,
            max_batch: self.max_batch,
            max_regions_per_frame: self.max_regions_per_frame,
            motion_frame_height: self.motion_frame_height,
            motion_contrast_normalization: self.motion_contrast_normalization,
            motion_calibration: duration(
                "detection.motion_calibration_seconds",
                self.motion_calibration_seconds,
            )?,
            motion_lightswitch_fraction: narrow(self.motion_lightswitch_fraction),
            motion_static_time: duration(
                "detection.motion_static_time_seconds",
                self.motion_static_time_seconds,
            )?,
            motion_min_frames: self.motion_min_frames,
            confidence_threshold: narrow(self.confidence_threshold),
            event_debounce: duration(
                "detection.event_debounce_seconds",
                self.event_debounce_seconds,
            )?,
            review_gap: duration("detection.review_gap_seconds", self.review_gap_seconds)?,
            decode_failure_threshold: self.decode_failure_threshold,
            write_retry_capacity: self.write_retry_capacity,
            write_retry_max_age: duration(
                "detection.write_retry_max_age_seconds",
                self.write_retry_max_age_seconds,
            )?,
        })
    }
}

impl From<&FaceConfig> for FaceSettings {
    fn from(c: &FaceConfig) -> Self {
        Self {
            enabled: c.enabled,
            detector_model_path: path(&c.detector_model_path),
            detector_model_sha256: c.detector_model_sha256.clone(),
            embedder_model_path: path(&c.embedder_model_path),
            embedder_model_sha256: c.embedder_model_sha256.clone(),
            match_threshold: wide(c.match_threshold),
            match_margin: wide(c.match_margin),
            unknown_threshold: wide(c.unknown_threshold),
            match_frames: c.match_frames,
            min_face_size: c.min_face_size,
            min_sharpness: wide(c.min_sharpness),
            recognition_confidence: wide(c.recognition_confidence),
            memory_enabled: c.memory_enabled,
            memory_retention_seconds: seconds(c.memory_retention),
            memory_max_faces: c.memory_max_faces,
            detector_confidence: wide(c.detector_confidence),
        }
    }
}

impl FaceSettings {
    fn into_config(self) -> Result<FaceConfig, String> {
        Ok(FaceConfig {
            enabled: self.enabled,
            detector_model_path: PathBuf::from(self.detector_model_path),
            detector_model_sha256: self.detector_model_sha256,
            embedder_model_path: PathBuf::from(self.embedder_model_path),
            embedder_model_sha256: self.embedder_model_sha256,
            match_threshold: narrow(self.match_threshold),
            match_margin: narrow(self.match_margin),
            unknown_threshold: narrow(self.unknown_threshold),
            match_frames: self.match_frames,
            min_face_size: self.min_face_size,
            min_sharpness: narrow(self.min_sharpness),
            recognition_confidence: narrow(self.recognition_confidence),
            memory_enabled: self.memory_enabled,
            memory_retention: duration(
                "face.memory_retention_seconds",
                self.memory_retention_seconds,
            )?,
            memory_max_faces: self.memory_max_faces,
            detector_confidence: narrow(self.detector_confidence),
        })
    }
}

impl From<&PlateConfig> for PlateSettings {
    fn from(c: &PlateConfig) -> Self {
        Self {
            enabled: c.enabled,
            detector_model_path: path(&c.detector_model_path),
            detector_model_sha256: c.detector_model_sha256.clone(),
            reader_model_path: path(&c.reader_model_path),
            reader_model_sha256: c.reader_model_sha256.clone(),
            min_confidence: wide(c.min_confidence),
            match_frames: c.match_frames,
        }
    }
}

impl From<PlateSettings> for PlateConfig {
    fn from(s: PlateSettings) -> Self {
        Self {
            enabled: s.enabled,
            detector_model_path: PathBuf::from(s.detector_model_path),
            detector_model_sha256: s.detector_model_sha256,
            reader_model_path: PathBuf::from(s.reader_model_path),
            reader_model_sha256: s.reader_model_sha256,
            min_confidence: narrow(s.min_confidence),
            match_frames: s.match_frames,
        }
    }
}

impl From<&SearchConfig> for SearchSettings {
    fn from(c: &SearchConfig) -> Self {
        Self {
            enabled: c.enabled,
            image_model_path: path(&c.image_model_path),
            image_model_sha256: c.image_model_sha256.clone(),
            text_model_path: path(&c.text_model_path),
            text_model_sha256: c.text_model_sha256.clone(),
            vocabulary_path: path(&c.vocabulary_path),
            vocabulary_sha256: c.vocabulary_sha256.clone(),
        }
    }
}

impl From<SearchSettings> for SearchConfig {
    fn from(s: SearchSettings) -> Self {
        Self {
            enabled: s.enabled,
            image_model_path: PathBuf::from(s.image_model_path),
            image_model_sha256: s.image_model_sha256,
            text_model_path: PathBuf::from(s.text_model_path),
            text_model_sha256: s.text_model_sha256,
            vocabulary_path: PathBuf::from(s.vocabulary_path),
            vocabulary_sha256: s.vocabulary_sha256,
        }
    }
}

impl From<&DescriptionConfig> for DescriptionSettings {
    fn from(c: &DescriptionConfig) -> Self {
        Self {
            enabled: c.enabled,
            vision_model_path: path(&c.vision_model_path),
            vision_model_sha256: c.vision_model_sha256.clone(),
            embeddings_model_path: path(&c.embeddings_model_path),
            embeddings_model_sha256: c.embeddings_model_sha256.clone(),
            decoder_model_path: path(&c.decoder_model_path),
            decoder_model_sha256: c.decoder_model_sha256.clone(),
            vocabulary_path: path(&c.vocabulary_path),
            vocabulary_sha256: c.vocabulary_sha256.clone(),
        }
    }
}

impl From<DescriptionSettings> for DescriptionConfig {
    fn from(s: DescriptionSettings) -> Self {
        Self {
            enabled: s.enabled,
            vision_model_path: PathBuf::from(s.vision_model_path),
            vision_model_sha256: s.vision_model_sha256,
            embeddings_model_path: PathBuf::from(s.embeddings_model_path),
            embeddings_model_sha256: s.embeddings_model_sha256,
            decoder_model_path: PathBuf::from(s.decoder_model_path),
            decoder_model_sha256: s.decoder_model_sha256,
            vocabulary_path: PathBuf::from(s.vocabulary_path),
            vocabulary_sha256: s.vocabulary_sha256,
        }
    }
}

impl From<&AudioConfig> for AudioSettings {
    fn from(c: &AudioConfig) -> Self {
        Self {
            enabled: c.enabled,
            model_path: path(&c.model_path),
            model_sha256: c.model_sha256.clone(),
            confidence_threshold: wide(c.confidence_threshold),
            max_batch: c.max_batch,
            event_debounce_seconds: seconds(c.event_debounce),
            trigger_recording: c.trigger_recording,
            trigger_classes: c.trigger_classes.clone(),
            trigger_cooldown_seconds: seconds(c.trigger_cooldown),
        }
    }
}

impl AudioSettings {
    fn into_config(self) -> Result<AudioConfig, String> {
        Ok(AudioConfig {
            enabled: self.enabled,
            model_path: PathBuf::from(self.model_path),
            model_sha256: self.model_sha256,
            confidence_threshold: narrow(self.confidence_threshold),
            max_batch: self.max_batch,
            event_debounce: duration("audio.event_debounce_seconds", self.event_debounce_seconds)?,
            trigger_recording: self.trigger_recording,
            trigger_classes: self.trigger_classes,
            trigger_cooldown: duration(
                "audio.trigger_cooldown_seconds",
                self.trigger_cooldown_seconds,
            )?,
        })
    }
}

impl Settings {
    /// Present stored settings.
    #[must_use]
    pub fn new(stored: &falcon_db::StoredSettings) -> Self {
        let s = &stored.settings;
        Self {
            revision: stored.revision,
            updated_at: stored.updated_at,
            ingest: (&s.ingest).into(),
            detection: (&s.detection).into(),
            face: (&s.face).into(),
            plates: (&s.plates).into(),
            search: (&s.search).into(),
            descriptions: (&s.descriptions).into(),
            audio: (&s.audio).into(),
        }
    }
}

impl UpdateSettings {
    /// The settings document this write carries. Field rules are checked
    /// by the caller with `RuntimeSettings::check`; this only refuses what
    /// cannot be represented, such as a negative duration.
    ///
    /// # Errors
    ///
    /// The first field that cannot be represented, named.
    pub fn into_settings(self) -> Result<RuntimeSettings, String> {
        Ok(RuntimeSettings {
            ingest: self.ingest.into_config()?,
            detection: self.detection.into_config()?,
            face: self.face.into_config()?,
            plates: self.plates.into(),
            search: self.search.into(),
            descriptions: self.descriptions.into(),
            audio: self.audio.into_config()?,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// What GET returns, PUT accepts back unchanged: the defaults survive
    /// the wire, floats and durations included.
    #[test]
    fn the_wire_form_round_trips_the_settings() {
        let mut settings = RuntimeSettings::default();
        settings.ingest.read_timeout = Duration::from_millis(1_250);
        settings.detection.confidence_threshold = 0.45;
        settings.detection.analysis_lag_threshold = Duration::from_millis(1_500);
        settings.detection.analysis_fps_floor = 0.7;
        settings.audio.enabled = true;
        settings.plates = PlateConfig {
            enabled: true,
            detector_model_path: "find.onnx".into(),
            detector_model_sha256: Some("a1".into()),
            reader_model_path: "read.onnx".into(),
            reader_model_sha256: Some("b2".into()),
            min_confidence: 0.85,
            match_frames: 4,
        };
        settings.search = SearchConfig {
            enabled: true,
            image_model_path: "see.onnx".into(),
            image_model_sha256: Some("c3".into()),
            text_model_path: "say.onnx".into(),
            text_model_sha256: Some("d4".into()),
            vocabulary_path: "words.txt".into(),
            vocabulary_sha256: Some("e5".into()),
        };
        settings.descriptions = DescriptionConfig {
            enabled: true,
            vision_model_path: "look.onnx".into(),
            vision_model_sha256: Some("f6".into()),
            embeddings_model_path: "tokens.onnx".into(),
            embeddings_model_sha256: Some("a7".into()),
            decoder_model_path: "write.onnx".into(),
            decoder_model_sha256: Some("b8".into()),
            vocabulary_path: "words.json".into(),
            vocabulary_sha256: Some("c9".into()),
        };
        settings.detection.motion_frame_height = 180;
        settings.detection.motion_contrast_normalization = false;
        settings.detection.motion_calibration = Duration::from_millis(2_500);
        settings.detection.motion_lightswitch_fraction = 0.7;
        settings.detection.motion_static_time = Duration::from_secs(45);
        settings.detection.motion_min_frames = 4;
        let shown = Settings::new(&falcon_db::StoredSettings {
            settings: settings.clone(),
            revision: 3,
            updated_at: None,
        });
        assert_eq!(shown.detection.confidence_threshold, 0.45);
        assert_eq!(shown.ingest.read_timeout_seconds, 1.25);
        let back = UpdateSettings {
            revision: shown.revision,
            ingest: shown.ingest,
            detection: shown.detection,
            face: shown.face,
            plates: shown.plates,
            search: shown.search,
            descriptions: shown.descriptions,
            audio: shown.audio,
        }
        .into_settings()
        .unwrap();
        assert_eq!(back, settings);
    }

    #[test]
    fn durations_round_to_the_millisecond_and_refuse_nonsense() {
        assert_eq!(duration("x", 1.2344).unwrap(), Duration::from_millis(1_234));
        assert_eq!(duration("x", 0.0).unwrap(), Duration::ZERO);
        for bad in [-1.0, f64::NAN, f64::INFINITY, 1.0e12] {
            let err = duration("ingest.read_timeout_seconds", bad).unwrap_err();
            assert!(err.contains("ingest.read_timeout_seconds"), "{err}");
        }
    }
}
