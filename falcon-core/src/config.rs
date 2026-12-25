//! Layered configuration loading.
//!
//! Sources, in increasing precedence:
//! 1. Built-in defaults (this module).
//! 2. The TOML file at `--config <path>` (or `FALCON_CONFIG` env var).
//! 3. Environment variables with the `FALCON_` prefix, using `__` to
//!    separate nested keys, e.g. `FALCON_SERVER__BIND=0.0.0.0:3001`.
//!
//! Layers merge key by key, except a tagged enum (`storage.primary`'s
//! `kind`, the key vault's `source`): a layer naming a different variant
//! replaces the lower layers' value wholesale.
//!
//! Everything in this module is `serde::Deserialize` + `validator::Validate`
//! so a single `cargo run -- config validate` catches bad configurations
//! before any service starts.

use std::path::{Path, PathBuf};

use figment::providers::{Env, Format, Serialized, Toml};
use figment::{Figment, Provider};
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError, ValidationErrors};

use crate::error::ConfigError;

mod audio;
mod auth;
mod camera;
mod cluster;
mod database;
mod descriptions;
mod detection;
mod import;
mod recognition;
mod search;
mod server;
mod settings;
mod stale_keys;
mod storage;
mod zones;

pub use audio::AudioConfig;
pub use auth::AuthConfig;
pub(crate) use camera::default_segment_duration_seconds;
pub use camera::{CameraConfig, CameraPassword, MotionSource, RtspTransport};
use camera::{
    default_llhls, default_motion_cooldown_seconds, default_motion_luma_threshold,
    default_motion_sensitivity, default_onvif_max_alarm_seconds, default_onvif_motion_hold_seconds,
    default_part_duration_seconds,
};
pub use cluster::ClusterConfig;
pub use database::DatabaseConfig;
use database::sqlite_path;
pub use descriptions::DescriptionConfig;
pub use detection::{DetectionConfig, ExecutionProvider, IngestConfig};
use import::moved_section;
pub use import::{ConfigImport, MOVED_TO_DATABASE};
pub use recognition::{FaceConfig, PlateConfig};
pub use search::SearchConfig;
pub use server::{ObservabilityConfig, ServerConfig, parse_trusted_proxies};
pub use settings::{CameraIdentity, CameraSettings, RuntimeSettings};
use stale_keys::{Pruned, stale_tagged_keys};
pub use storage::{
    EncryptionConfig, KeyVaultConfig, SnapshotConfig, StorageBackendConfig, StorageConfig,
};
pub use zones::{MaskConfig, ZoneConfig, validate_camera_masks, validate_camera_zones};

/// The bootstrap configuration (adr/0046): what the process needs before
/// it can read anything from its database. Mirrors the on-disk TOML 1:1.
/// Cameras and the runtime settings live in the database
/// ([`RuntimeSettings`], [`CameraSettings`]); [`ConfigImport`] moves them
/// there from a file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct FalconConfig {
    /// The listeners and the HTTP surface.
    #[validate(nested)]
    pub server: ServerConfig,
    /// Logging and tracing, configured before the database answers.
    #[validate(nested)]
    pub observability: ObservabilityConfig,
    /// Storage backends and the encryption key vault (the keys).
    #[validate(nested)]
    pub storage: StorageConfig,
    #[validate(nested)]
    pub database: DatabaseConfig,
    /// How this process shares the cameras with others on its database.
    #[validate(nested)]
    pub cluster: ClusterConfig,
    /// The trust root of the API that edits every other setting.
    #[validate(nested)]
    pub auth: AuthConfig,
}

impl FalconConfig {
    /// Load configuration from defaults, optional TOML file, and `FALCON_*`
    /// environment variables, then validate the result.
    pub fn load(path: Option<&Path>) -> Result<Self, ConfigError> {
        let defaults = Serialized::defaults(FalconConfig::default());
        let file = match path {
            // Verify the file exists with a friendly error instead of relying
            // on figment's generic "missing file" diagnostic.
            Some(path) if !path.exists() => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source: std::io::Error::from(std::io::ErrorKind::NotFound),
                });
            }
            Some(path) => Some(Toml::file(path)),
            None => None,
        };
        // `FALCON_CONFIG` (CLI config-file path) and `FALCON_MASTER_KEY` (the
        // default encryption key vault env var) share the config prefix but are
        // not config keys: without ignoring them here, `deny_unknown_fields`
        // rejects any process started with either set — including the documented
        // compose deployment.
        let env = Env::prefixed("FALCON_")
            .ignore(&["CONFIG", "MASTER_KEY"])
            .split("__");
        let moved = file
            .as_ref()
            .and_then(|file| file.data().ok())
            .as_ref()
            .and_then(moved_section)
            .or_else(|| env.data().ok().as_ref().and_then(moved_section));
        if let Some(section) = moved {
            return Err(ConfigError::MovedToDatabase {
                section: section.to_owned(),
            });
        }
        // A layer's read error is surfaced by `extract` below; here it only
        // means the layer names no variant.
        let [defaults_stale, file_stale, _] = stale_tagged_keys(&[
            defaults.data().ok(),
            file.as_ref().and_then(|file| file.data().ok()),
            env.data().ok(),
        ]);
        let mut figment = Figment::from(Pruned::new(defaults, defaults_stale));
        if let Some(file) = file {
            figment = figment.merge(Pruned::new(file, file_stale));
        }
        figment = figment.merge(env);
        let cfg: FalconConfig = figment.extract()?;
        cfg.validate()?;
        // Validate the encryption section: `enabled = true` requires a
        // reachable key vault (non-empty env var / key file). `?` converts the
        // returned `ValidationErrors` into `ConfigError::Validation`.
        cfg.storage.encryption.check()?;
        cfg.check_spool_dir()?;
        cfg.check_replicas()?;
        // Load-time auth rule: OIDC is optional (adr/0005), but half of it is
        // a typo, not a choice — an issuer without an audience would verify
        // tokens minted for any client. Fail here naming both keys.
        if let Some(message) = cfg.auth.load_time_violation() {
            let mut wrapped = ValidationErrors::new();
            wrapped.add(
                "auth",
                ValidationError::new("auth_incomplete").with_message(message.into()),
            );
            return Err(ConfigError::Validation(wrapped));
        }
        Ok(cfg)
    }

    /// Refuse a `storage.spool_dir` that overlaps another path Falcon owns:
    /// one that equals, contains or sits inside a filesystem storage root,
    /// or that contains the SQLite database or the key file. The spool
    /// already keeps to its own subdirectory, so this is a loud refusal of
    /// a misconfiguration rather than the only guard. Paths are compared
    /// lexically, after making them absolute against the working directory.
    /// A memory primary spools in memory and is not checked.
    pub fn check_spool_dir(&self) -> Result<(), ValidationErrors> {
        if matches!(self.storage.primary, StorageBackendConfig::Memory) {
            return Ok(());
        }
        let spool = lexical_absolute(&self.storage.spool_dir);
        let refuse = |what: String| {
            let mut errors = ValidationErrors::new();
            errors.add(
                "storage",
                ValidationError::new("spool_dir_overlap").with_message(
                    format!(
                        "storage.spool_dir `{}` overlaps {what}; give the spool a directory \
                         of its own, such as `data/spool`",
                        self.storage.spool_dir.display()
                    )
                    .into(),
                ),
            );
            errors
        };
        let backends = std::iter::once(&self.storage.primary)
            .chain(&self.storage.fallbacks)
            .chain(&self.storage.replicas);
        for backend in backends {
            if let StorageBackendConfig::Filesystem { root } = backend {
                let root_abs = lexical_absolute(root);
                if spool.starts_with(&root_abs) || root_abs.starts_with(&spool) {
                    return Err(refuse(format!("the storage root `{}`", root.display())));
                }
            }
        }
        if let Some(db) = sqlite_path(&self.database.url)
            && lexical_absolute(&db).starts_with(&spool)
        {
            return Err(refuse(format!("the database `{}`", db.display())));
        }
        if let KeyVaultConfig::File { path } = &self.storage.encryption.key_vault
            && lexical_absolute(path).starts_with(&spool)
        {
            return Err(refuse(format!("the key file `{}`", path.display())));
        }
        Ok(())
    }
}

/// `path` made absolute against the working directory, with `.` dropped and
/// `..` applied lexically: symlinks are not resolved, so two spellings of
/// one directory compare equal without the directory having to exist.
fn lexical_absolute(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `humantime_serde` is convenient but adds another dep; this small adapter
/// supports strings like `"500ms"` / `"10s"` / `"15m"` and plain seconds.
mod humantime_serde_compat;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests;
