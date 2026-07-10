//! [`FalconConfig`] presets for wiring / server tests, so a test can spin up a
//! fully-formed configuration (in-memory storage, auth off, one synthetic
//! camera) without writing a TOML file or hand-assembling every sub-config.

use falcon_core::CameraId;
use falcon_core::{
    AuthConfig, CameraConfig, FalconConfig, RtspTransport, StorageBackendConfig, StorageConfig,
};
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
    /// A config with memory-backed storage, `auth.enabled = false`, a loopback
    /// bind, and no cameras. This is the baseline every server/wiring test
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

    /// Add one synthetic camera (a `synthetic://` URL that the synthetic ingest
    /// serves). Returns the generated [`CameraId`] via the config map key.
    #[must_use]
    pub fn with_synthetic_camera(mut self, key: impl Into<String>) -> Self {
        let id = CameraId::new();
        self.config
            .cameras
            .insert(key.into(), synthetic_camera_config(id));
        self
    }

    /// Insert a fully-specified camera under `key`.
    #[must_use]
    pub fn with_camera(mut self, key: impl Into<String>, camera: CameraConfig) -> Self {
        self.config.cameras.insert(key.into(), camera);
        self
    }

    /// Finish and return the [`FalconConfig`].
    #[must_use]
    pub fn build(self) -> FalconConfig {
        self.config
    }
}

/// A single synthetic [`CameraConfig`] (RTSP-shaped URL, no credentials,
/// motion gating off, detection + face on) suitable for wiring tests.
#[must_use]
pub fn synthetic_camera_config(id: CameraId) -> CameraConfig {
    CameraConfig {
        id,
        name: format!("synthetic-{id}"),
        // `rtsp://` keeps camera-config validation happy; wiring selects the
        // synthetic ingest for test configs regardless of scheme.
        url: Url::parse("rtsp://synthetic.test/stream")
            .unwrap_or_else(|_| Url::parse("rtsp://localhost/").expect("static url")),
        username: None,
        password_env: None,
        transport: RtspTransport::Tcp,
        segment_duration_seconds: 2.0,
        retention_days: 7,
        motion_gating: false,
        detection_enabled: true,
        face_enabled: true,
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
        assert!(cfg.cameras.is_empty());
    }

    #[test]
    fn with_synthetic_camera_adds_one_valid_camera() {
        let cfg = ConfigBuilder::in_memory()
            .with_synthetic_camera("front")
            .build();
        assert_eq!(cfg.cameras.len(), 1);
        assert!(cfg.cameras.contains_key("front"));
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
