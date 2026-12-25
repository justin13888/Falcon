//! What a configuration file may still name that now lives in the database,
//! and what `falcon config import` reads out of it.

use std::collections::BTreeMap;
use std::path::Path;

use figment::Figment;
use figment::providers::{Format, Toml};
use serde::Deserialize;
use validator::{Validate, ValidationError, ValidationErrors};

use super::audio::AudioConfig;
use super::camera::CameraConfig;
use super::descriptions::DescriptionConfig;
use super::detection::{DetectionConfig, IngestConfig};
use super::recognition::{FaceConfig, PlateConfig};
use super::search::SearchConfig;
use super::settings::RuntimeSettings;
use super::stale_keys::FigmentData;
use crate::error::ConfigError;

/// Top-level keys that moved into the database (adr/0046). Named in the
/// bootstrap file or a `FALCON_*` variable, each is a pointed load error.
pub const MOVED_TO_DATABASE: &[&str] = &[
    "ingest",
    "detection",
    "face",
    "plates",
    "search",
    "descriptions",
    "audio",
    "cameras",
];

/// The first [`MOVED_TO_DATABASE`] key a layer sets, in any profile.
pub(super) fn moved_section(data: &FigmentData) -> Option<&'static str> {
    MOVED_TO_DATABASE
        .iter()
        .copied()
        .find(|key| data.values().any(|dict| dict.contains_key(*key)))
}

/// A file `falcon config import` moves into the database (adr/0046): the
/// sections the bootstrap file no longer reads, in the shape it used to
/// read them, so an old single-file configuration imports as it is.
///
/// A settings section present replaces that section of the stored
/// settings; one absent leaves it alone. Each camera is upserted by its
/// `id`, its password read once from `password_env` and sealed. The
/// bootstrap sections may be present and are ignored.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigImport {
    #[serde(default)]
    pub ingest: Option<IngestConfig>,
    #[serde(default)]
    pub detection: Option<DetectionConfig>,
    #[serde(default)]
    pub face: Option<FaceConfig>,
    #[serde(default)]
    pub plates: Option<PlateConfig>,
    #[serde(default)]
    pub search: Option<SearchConfig>,
    #[serde(default)]
    pub descriptions: Option<DescriptionConfig>,
    #[serde(default)]
    pub audio: Option<AudioConfig>,
    /// Keyed by a label that only names the camera in errors; the camera's
    /// `id` is its identity.
    #[serde(default)]
    pub cameras: BTreeMap<String, CameraConfig>,
    #[serde(default, rename = "server")]
    _server: Option<serde::de::IgnoredAny>,
    #[serde(default, rename = "observability")]
    _observability: Option<serde::de::IgnoredAny>,
    #[serde(default, rename = "storage")]
    _storage: Option<serde::de::IgnoredAny>,
    #[serde(default, rename = "database")]
    _database: Option<serde::de::IgnoredAny>,
    #[serde(default, rename = "cluster")]
    _cluster: Option<serde::de::IgnoredAny>,
    #[serde(default, rename = "auth")]
    _auth: Option<serde::de::IgnoredAny>,
}

impl ConfigImport {
    /// Read and validate an import file: every section present must pass
    /// the rules the API applies, and every camera its own.
    ///
    /// # Errors
    ///
    /// A missing file, a parse error naming the file, or the first broken
    /// rule, naming the camera's label.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Err(ConfigError::Read {
                path: path.to_path_buf(),
                source: std::io::Error::from(std::io::ErrorKind::NotFound),
            });
        }
        let import: Self = Figment::from(Toml::file(path)).extract()?;
        import.check()?;
        Ok(import)
    }

    /// Parse an import document from a TOML string.
    ///
    /// # Errors
    ///
    /// As [`Self::load`].
    pub fn from_toml_str(toml: &str) -> Result<Self, ConfigError> {
        let import: Self = Figment::from(Toml::string(toml)).extract()?;
        import.check()?;
        Ok(import)
    }

    /// `settings` with this file's sections laid over them.
    #[must_use]
    pub fn apply_to(&self, mut settings: RuntimeSettings) -> RuntimeSettings {
        if let Some(ingest) = &self.ingest {
            settings.ingest = ingest.clone();
        }
        if let Some(detection) = &self.detection {
            settings.detection = detection.clone();
        }
        if let Some(face) = &self.face {
            settings.face = face.clone();
        }
        if let Some(plates) = &self.plates {
            settings.plates = plates.clone();
        }
        if let Some(search) = &self.search {
            settings.search = search.clone();
        }
        if let Some(descriptions) = &self.descriptions {
            settings.descriptions = descriptions.clone();
        }
        if let Some(audio) = &self.audio {
            settings.audio = audio.clone();
        }
        settings
    }

    /// Whether the file carries any settings section.
    #[must_use]
    pub fn has_settings(&self) -> bool {
        self.ingest.is_some()
            || self.detection.is_some()
            || self.face.is_some()
            || self.plates.is_some()
            || self.search.is_some()
            || self.descriptions.is_some()
            || self.audio.is_some()
    }

    pub(super) fn check(&self) -> Result<(), ConfigError> {
        self.apply_to(RuntimeSettings::default()).check()?;
        // `#[validate(nested)]` doesn't descend into BTreeMap values, so
        // each camera is validated here, the first failure naming its label.
        for (key, camera) in &self.cameras {
            if let Err(errors) = camera.validate() {
                let mut wrapped = ValidationErrors::new();
                wrapped.add(
                    "cameras",
                    ValidationError::new("camera_invalid")
                        .with_message(format!("cameras.{key}: {errors}").into()),
                );
                return Err(ConfigError::Validation(wrapped));
            }
        }
        Ok(())
    }
}
