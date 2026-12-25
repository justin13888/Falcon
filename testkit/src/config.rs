//! [`FalconConfig`] presets for wiring / server tests, so a test can spin up a
//! fully-formed bootstrap configuration (in-memory storage, auth off) without
//! writing a TOML file or hand-assembling every sub-config, and a synthetic
//! [`CameraConfig`] to store as a camera (adr/0046).

use falcon_core::CameraId;
use falcon_core::{
    AuthConfig, CameraConfig, FalconConfig, RtspTransport, StorageBackendConfig, StorageConfig,
};
use falcon_db::CameraRecord;
use url::Url;

/// Builder for a test [`FalconConfig`]. Starts from a preset with in-memory
/// storage and authentication disabled — the shape a `dev-noauth` server boots
/// with — and lets a test tweak the pieces it cares about.
#[derive(Debug, Clone)]
pub struct ConfigBuilder {
    config: FalconConfig,
}

impl Default for ConfigBuilder {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl ConfigBuilder {
    /// A config with memory-backed storage, `auth.enabled = false`, ephemeral
    /// loopback main and ops binds, and no cameras. This is the baseline every server/wiring test
    /// starts from.
    #[must_use]
    pub fn in_memory() -> Self {
        let mut config = FalconConfig::default();
        config.storage = StorageConfig {
            primary: StorageBackendConfig::Memory,
            fallbacks: Vec::new(),
            replicas: Vec::new(),
            ..StorageConfig::default()
        };
        // In-memory SQLite; matches `Pool::connect_in_memory_for_tests`.
        config.database.url = "sqlite::memory:".to_string();
        config.auth = AuthConfig {
            enabled: false,
            ..AuthConfig::default()
        };
        config.server.bind = "127.0.0.1:0".to_string();
        config.server.ops_bind = "127.0.0.1:0".to_string();
        config.server.public_origin = Url::parse("http://127.0.0.1:3000").ok();
        Self { config }
    }

    /// Set the HTTP bind address.
    #[must_use]
    pub fn bind(mut self, bind: impl Into<String>) -> Self {
        self.config.server.bind = bind.into();
        self
    }

    /// Set the public origin used to materialize client-facing URLs.
    #[must_use]
    pub fn public_origin(mut self, origin: Url) -> Self {
        self.config.server.public_origin = Some(origin);
        self
    }

    /// Set the ops listener's address (`server.ops_bind`): `/metrics` and
    /// the probes.
    #[must_use]
    pub fn ops_bind(mut self, bind: impl Into<String>) -> Self {
        self.config.server.ops_bind = bind.into();
        self
    }

    /// Toggle the ops UI at `/ui` (`server.enable_ui`, default on).
    #[must_use]
    pub fn enable_ui(mut self, enabled: bool) -> Self {
        self.config.server.enable_ui = enabled;
        self
    }

    /// Use a real filesystem storage primary rooted at `root` instead of the
    /// in-memory preset (out-of-process boot tests and the bench harness).
    /// The chunk spool goes beside it, at `root`'s sibling `spool`, so a test
    /// never spools into the working directory's `data/spool`.
    #[must_use]
    pub fn storage_filesystem(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        let root = root.into();
        self.config.storage.spool_dir = root.with_file_name("spool");
        self.config.storage.primary = StorageBackendConfig::Filesystem { root };
        self
    }

    /// Set the database URL. The in-memory preset uses `sqlite::memory:`; an
    /// out-of-process boot test wants a shared temp file (e.g.
    /// `sqlite://<dir>/falcon.db?mode=rwc`) so every pooled connection sees the
    /// same migrated schema.
    #[must_use]
    pub fn database_url(mut self, url: impl Into<String>) -> Self {
        self.config.database.url = url.into();
        self
    }

    /// Turn OIDC auth on and point it at `issuer` / `audience`.
    #[must_use]
    pub fn with_auth(mut self, issuer: Url, audience: impl Into<String>) -> Self {
        self.config.auth = AuthConfig {
            enabled: true,
            issuer: Some(issuer),
            audience: Some(audience.into()),
            ..AuthConfig::default()
        };
        self
    }

    /// Finish and return the [`FalconConfig`].
    #[must_use]
    pub fn build(self) -> FalconConfig {
        self.config
    }

    /// Serialize the config to TOML and write it to `path`, returning `path`.
    ///
    /// Used by out-of-process boot tests (e.g. `falcon-server`'s smoke test)
    /// that spawn the compiled `falcon` binary with `--config <path> serve`:
    /// the binary loads config only from a TOML file + `FALCON_*` env overlay,
    /// so the test materializes the builder's config as a file the binary reads.
    ///
    /// # Panics
    /// Panics if the config fails to serialize or the file cannot be written —
    /// both are test-setup bugs, not conditions under test.
    pub fn write_toml(&self, path: impl AsRef<std::path::Path>) -> std::path::PathBuf {
        let path = path.as_ref().to_path_buf();
        let toml = toml::to_string(&self.config).expect("config must serialize to TOML");
        std::fs::write(&path, toml).expect("config TOML must be writable");
        path
    }
}

/// Write a `falcon config import` file (adr/0046) carrying `cameras`,
/// labelled `camera_0`, `camera_1`, ..., and `detection` when given, for
/// out-of-process tests that seed a server's database before `serve`.
///
/// # Panics
/// Panics if the file cannot be serialized or written: a test-setup bug.
pub fn write_import(
    path: impl AsRef<std::path::Path>,
    cameras: &[CameraConfig],
    detection: Option<&falcon_core::DetectionConfig>,
) -> std::path::PathBuf {
    #[derive(serde::Serialize)]
    struct Import<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        detection: Option<&'a falcon_core::DetectionConfig>,
        cameras: std::collections::BTreeMap<String, &'a CameraConfig>,
    }
    let import = Import {
        detection,
        cameras: cameras
            .iter()
            .enumerate()
            .map(|(i, camera)| (format!("camera_{i}"), camera))
            .collect(),
    };
    let path = path.as_ref().to_path_buf();
    let toml = toml::to_string(&import).expect("import must serialize to TOML");
    std::fs::write(&path, toml).expect("import TOML must be writable");
    path
}

/// `camera` as the record the database stores (adr/0046): anonymous,
/// disabled until a chain reports, at revision 0 (the store assigns 1).
#[must_use]
pub fn camera_record(camera: &CameraConfig) -> CameraRecord {
    let identity = camera.identity();
    let now = jiff::Timestamp::now();
    CameraRecord {
        camera: falcon_db::Camera {
            id: identity.id,
            name: identity.name,
            url: identity.url.to_string(),
            transport: match identity.transport {
                RtspTransport::Tcp => "tcp".to_owned(),
                RtspTransport::Udp => "udp".to_owned(),
            },
            state: falcon_core::CameraState::Disabled,
            state_detail: None,
            created_at: now,
            updated_at: now,
        },
        settings: camera.settings(),
        zones: camera.zones.clone(),
        masks: camera.masks.clone(),
        credentials_sealed: None,
        config_revision: 0,
    }
}

/// A single synthetic [`CameraConfig`] (`synthetic://` URL, no credentials,
/// continuous recording, detection + face on) suitable for wiring tests.
#[must_use]
pub fn synthetic_camera_config(id: CameraId) -> CameraConfig {
    CameraConfig {
        id,
        name: format!("synthetic-{id}"),
        // The explicit `synthetic://` scheme selects the test-pattern ingest
        // in wiring (server/wiring.md matrix); cadence stays at the defaults.
        url: Url::parse("synthetic://test-pattern/stream").expect("static url"),
        substream_url: None,
        username: None,
        password_env: None,
        password: None,
        onvif_url: None,
        onvif_events: false,
        motion_source: falcon_core::MotionSource::Luma,
        onvif_motion_hold_seconds: 5.0,
        onvif_max_alarm_seconds: 300.0,
        transport: RtspTransport::Tcp,
        segment_duration_seconds: 2.0,
        llhls: false,
        part_duration_seconds: 0.5,
        recording: falcon_core::RecordingSettings::default(),
        motion_sensitivity: 0.02,
        motion_luma_threshold: 12,
        motion_cooldown_seconds: 10.0,
        zones: Vec::new(),
        masks: Vec::new(),
        detection_enabled: true,
        face_enabled: true,
        talkback_enabled: false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use falcon_core::StorageBackendConfig;

    #[test]
    fn in_memory_preset_is_auth_off_memory_storage() {
        let cfg = ConfigBuilder::in_memory().build();
        assert!(!cfg.auth.enabled);
        assert!(matches!(cfg.storage.primary, StorageBackendConfig::Memory));
    }

    #[test]
    fn with_auth_sets_issuer_and_audience() {
        let issuer = Url::parse("https://issuer.test/").unwrap();
        let cfg = ConfigBuilder::in_memory()
            .with_auth(issuer.clone(), "falcon")
            .build();
        assert!(cfg.auth.enabled);
        assert_eq!(cfg.auth.issuer, Some(issuer));
        assert_eq!(cfg.auth.audience.as_deref(), Some("falcon"));
    }

    #[test]
    fn builder_default_ttl_is_untouched() {
        // Sanity that we start from real defaults, not zeroed fields.
        let cfg = ConfigBuilder::in_memory().build();
        assert_eq!(cfg.auth.jwks_cache_ttl, std::time::Duration::from_secs(600));
    }
}
