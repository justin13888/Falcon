//! Layered configuration loading.
//!
//! Sources, in increasing precedence:
//! 1. Built-in defaults (this file).
//! 2. The TOML file at `--config <path>` (or `FALCON_CONFIG` env var).
//! 3. Environment variables with the `FALCON_` prefix, using `__` to
//!    separate nested keys, e.g. `FALCON_SERVER__BIND=0.0.0.0:3001`.
//!
//! Everything in this file is `serde::Deserialize` + `validator::Validate`
//! so a single `cargo run -- config validate` catches bad configurations
//! before any service starts.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use figment::Figment;
use figment::providers::{Env, Format, Serialized, Toml};
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use url::Url;
use validator::{Validate, ValidationError, ValidationErrors};

use crate::error::ConfigError;
use crate::ids::CameraId;

/// Root configuration; mirrors the on-disk TOML structure 1:1.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct FalconConfig {
    #[validate(nested)]
    pub server: ServerConfig,
    #[validate(nested)]
    pub observability: ObservabilityConfig,
    #[validate(nested)]
    pub storage: StorageConfig,
    #[validate(nested)]
    pub database: DatabaseConfig,
    #[validate(nested)]
    pub ingest: IngestConfig,
    #[validate(nested)]
    pub decode: DecodeConfig,
    #[validate(nested)]
    pub detection: DetectionConfig,
    #[validate(nested)]
    pub face: FaceConfig,
    #[validate(nested)]
    pub audio: AudioConfig,
    #[validate(nested)]
    pub auth: AuthConfig,
    /// Optional MQTT publisher (Home Assistant / automation integration).
    /// Absent section = MQTT disabled.
    #[validate(nested)]
    pub mqtt: Option<MqttConfig>,
    /// Per-camera configuration. The key is a stable human label; the
    /// embedded `id` is the UUID that appears in the database.
    pub cameras: BTreeMap<String, CameraConfig>,
}

impl FalconConfig {
    /// Load configuration from defaults, optional TOML file, and `FALCON_*`
    /// environment variables, then validate the result.
    pub fn load(path: Option<&Path>) -> Result<Self, ConfigError> {
        let mut figment = Figment::from(Serialized::defaults(FalconConfig::default()));
        if let Some(path) = path {
            // Verify the file exists with a friendly error instead of relying
            // on figment's generic "missing file" diagnostic.
            if !path.exists() {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source: std::io::Error::from(std::io::ErrorKind::NotFound),
                });
            }
            figment = figment.merge(Toml::file(path));
        }
        // `FALCON_CONFIG` (CLI config-file path) and `FALCON_MASTER_KEY` (the
        // default encryption key vault env var) share the config prefix but are
        // not config keys: without ignoring them here, `deny_unknown_fields`
        // rejects any process started with either set — including the documented
        // compose deployment.
        figment = figment.merge(
            Env::prefixed("FALCON_")
                .ignore(&["CONFIG", "MASTER_KEY"])
                .split("__"),
        );
        let cfg: FalconConfig = figment.extract()?;
        cfg.validate()?;
        // Validate the encryption section: `enabled = true` requires a
        // reachable key vault (non-empty env var / key file). `?` converts the
        // returned `ValidationErrors` into `ConfigError::Validation`.
        cfg.storage.encryption.check()?;
        // Load-time ingest rule: the timeouts bound failure detection, so
        // zero would mean "every attempt instantly times out" (a footgun,
        // not a disable switch) and a zero invalid-frame budget would tear
        // down on the first corrupt frame with no tolerance at all.
        if cfg.ingest.connect_timeout.is_zero()
            || cfg.ingest.read_timeout.is_zero()
            || cfg.ingest.max_consecutive_invalid_frames == 0
        {
            let mut wrapped = ValidationErrors::new();
            wrapped.add(
                "ingest",
                ValidationError::new("ingest_bounds").with_message(
                    "ingest.connect_timeout and ingest.read_timeout must be non-zero \
                     durations and ingest.max_consecutive_invalid_frames must be >= 1"
                        .into(),
                ),
            );
            return Err(ConfigError::Validation(wrapped));
        }
        // Load-time auth rule: `auth.enabled = true` cannot start without an
        // issuer and audience — otherwise the failure surfaces much later in
        // `OidcVerifier::from_config`. Fail here with a message naming the exact
        // keys and the escape hatch.
        if cfg.auth.enabled && (cfg.auth.issuer.is_none() || cfg.auth.audience.is_none()) {
            let mut wrapped = ValidationErrors::new();
            wrapped.add(
                "auth",
                ValidationError::new("auth_incomplete").with_message(
                    "auth.enabled = true requires auth.issuer and auth.audience to be set; \
                     set both, or set auth.enabled = false (with the dev-noauth feature) to \
                     skip JWT verification"
                        .into(),
                ),
            );
            return Err(ConfigError::Validation(wrapped));
        }
        // Load-time bind rule: a hostname `server.bind` must be an allowed
        // Host, or the server's own healthcheck and `http://{bind}` fallback
        // URLs are refused by the Host check (docs/api/http.md).
        if let Some(host) = cfg.server.unlisted_bind_hostname() {
            let mut wrapped = ValidationErrors::new();
            wrapped.add(
                "server",
                ValidationError::new("bind_host_not_allowed").with_message(
                    format!(
                        "server.bind = `{}` names the host `{host}`, which server.allowed_hosts \
                         does not list, so the server would refuse its own healthcheck and \
                         http://{{bind}} URLs; add `{host}` to server.allowed_hosts or bind an \
                         IP address",
                        cfg.server.bind
                    )
                    .into(),
                ),
            );
            return Err(ConfigError::Validation(wrapped));
        }
        // `#[validate(nested)]` doesn't descend into BTreeMap values, so we
        // run per-camera validation explicitly. We surface the first failure
        // with the offending camera key for an actionable error message. The
        // key rides in the error message (owned) so we avoid leaking a
        // `&'static str` field name.
        for (key, camera) in &cfg.cameras {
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
        Ok(cfg)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct ServerConfig {
    /// `host:port` to bind the HTTP/GraphQL/HLS server. Loopback by default,
    /// so nothing off the machine reaches it until the operator chooses to
    /// expose it; a container sets `0.0.0.0:3000` itself, as compose does.
    #[validate(length(min = 3))]
    pub bind: String,
    /// Origin (`https://…`) used when materializing absolute URLs (HLS
    /// playlist `liveStream` query, share links). Falls back to the bind
    /// address if unset.
    pub public_origin: Option<Url>,
    /// Comma-separated CORS origins; empty means same-origin only.
    pub cors_allow_origins: Vec<Url>,
    /// Hostnames a request to the main listener may name in `Host`, besides
    /// IP literals and `localhost` names (docs/api/http.md). Any other `Host`
    /// is refused with `403`, which stops DNS rebinding; behind a reverse
    /// proxy, list the public hostname it forwards. Matched
    /// case-insensitively with the port ignored. Each entry is a bare
    /// hostname — no scheme, port, path, or wildcard — and anything else is a
    /// **startup** validation error rather than a rule that never matches.
    /// Empty by default.
    #[validate(custom(function = "validate_allowed_hosts"))]
    pub allowed_hosts: Vec<String>,
    /// Whether to expose the GraphQL Playground at `/playground`.
    pub enable_playground: bool,
    /// Whether to expose the ops UI at `/ui` (status, live view,
    /// diagnostics — docs/server/ops-ui.md). Disabled ⇒ 404.
    pub enable_ui: bool,
    /// Trusted reverse-proxy allowlist: CIDR strings (IPv4 or IPv6; a bare
    /// address means `/32` / `/128`) naming the proxies whose
    /// `X-Forwarded-For` is honored when resolving the client IP
    /// (docs/api/http.md). The empty default is deliberate — honoring the
    /// header unconditionally lets any direct client forge its own address —
    /// so trust is opt-in per deployment. An entry that fails to parse is a
    /// **startup** validation error, never a silently-dropped rule.
    #[validate(custom(function = "validate_trusted_proxies"))]
    pub trusted_proxies: Vec<String>,
}

impl ServerConfig {
    /// The parsed `trusted_proxies` allowlist. Fails on the first entry that
    /// is neither a CIDR nor a bare IP address — the same check load-time
    /// validation enforces, so on a validated config this cannot fail.
    pub fn trusted_proxy_networks(&self) -> Result<Vec<IpNet>, ValidationError> {
        parse_trusted_proxies(&self.trusted_proxies)
    }

    /// Whether a request to the main listener may name `host` in `Host`: an
    /// IP literal, `localhost` or a `*.localhost` name, or an
    /// `allowed_hosts` entry, all case-insensitive. `host` is the host part
    /// of an authority: no port, and an IPv6 literal without brackets. One
    /// trailing `.` (the fully qualified form of a name) is ignored. The
    /// Host check (docs/api/http.md) and the load-time `server.bind` rule
    /// share it.
    #[must_use]
    pub fn allows_host(&self, host: &str) -> bool {
        const LOCALHOST_SUFFIX: &str = ".localhost";
        let host = host.strip_suffix('.').unwrap_or(host);
        host.parse::<IpAddr>().is_ok()
            || host.eq_ignore_ascii_case("localhost")
            || (is_bare_hostname(host)
                && host.len() > LOCALHOST_SUFFIX.len()
                && host
                    .get(host.len() - LOCALHOST_SUFFIX.len()..)
                    .is_some_and(|tail| tail.eq_ignore_ascii_case(LOCALHOST_SUFFIX)))
            || self
                .allowed_hosts
                .iter()
                .any(|entry| entry.eq_ignore_ascii_case(host))
    }

    /// The host of a hostname `bind` that [`Self::allows_host`] refuses:
    /// the server's own healthcheck and `http://{bind}` fallback URLs would
    /// send it as `Host` and be refused. `None` for IP and `localhost` binds.
    fn unlisted_bind_hostname(&self) -> Option<&str> {
        let host = self
            .bind
            .rsplit_once(':')
            .map_or(self.bind.as_str(), |(host, _)| host);
        let host = host.strip_suffix('.').unwrap_or(host);
        (is_bare_hostname(host) && !self.allows_host(host)).then_some(host)
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:3000".to_string(),
            public_origin: None,
            cors_allow_origins: Vec::new(),
            allowed_hosts: Vec::new(),
            enable_playground: true,
            enable_ui: true,
            trusted_proxies: Vec::new(),
        }
    }
}

/// Parse a `server.trusted_proxies` allowlist: each entry is a CIDR
/// (`"10.0.0.0/8"`, `"fd00::/8"`) or a bare address meaning a host network
/// (`/32` for IPv4, `/128` for IPv6). The first unparseable entry is an
/// error naming the offending value.
pub fn parse_trusted_proxies(entries: &[String]) -> Result<Vec<IpNet>, ValidationError> {
    entries
        .iter()
        .map(|entry| {
            entry
                .parse::<IpNet>()
                .or_else(|_| entry.parse::<std::net::IpAddr>().map(IpNet::from))
                .map_err(|_| {
                    ValidationError::new("trusted_proxies").with_message(
                        format!(
                            "server.trusted_proxies entry `{entry}` is neither a CIDR \
                             (e.g. `10.0.0.0/8`, `fd00::/8`) nor a bare IP address"
                        )
                        .into(),
                    )
                })
        })
        .collect()
}

fn validate_trusted_proxies(entries: &[String]) -> Result<(), ValidationError> {
    parse_trusted_proxies(entries).map(|_| ())
}

/// A bare ASCII hostname: dot-separated, non-empty labels of letters,
/// digits, `-`, and `_`.
fn is_bare_hostname(name: &str) -> bool {
    name.split('.').all(|label| {
        !label.is_empty()
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    })
}

/// Whether the last label of `name` is all digits: a URL parses such a
/// host as an IPv4 address, never as a name.
fn ends_in_numeric_label(name: &str) -> bool {
    name.rsplit('.')
        .next()
        .is_some_and(|label| !label.is_empty() && label.bytes().all(|b| b.is_ascii_digit()))
}

/// Every `server.allowed_hosts` entry is a bare ASCII hostname whose last
/// label is not all digits, so a pasted URL, a `host:port`, a wildcard, an
/// empty label, a Unicode name, or an address fails at load instead of
/// silently never matching.
fn validate_allowed_hosts(entries: &[String]) -> Result<(), ValidationError> {
    for entry in entries {
        if !is_bare_hostname(entry) {
            return Err(ValidationError::new("allowed_hosts").with_message(
                format!(
                    "server.allowed_hosts entry `{entry}` is not a bare ASCII hostname \
                     (no scheme, port, path, wildcard, or empty label; an internationalised \
                     name goes in its punycode form; e.g. `nvr.example.com`)"
                )
                .into(),
            ));
        }
        if ends_in_numeric_label(entry) {
            return Err(ValidationError::new("allowed_hosts").with_message(
                format!(
                    "server.allowed_hosts entry `{entry}` ends in an all-digit label, which \
                     a URL reads as an IPv4 address; IP addresses are always allowed and \
                     need no entry"
                )
                .into(),
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct ObservabilityConfig {
    /// `tracing-subscriber` env filter (e.g. `falcon=debug,info`).
    #[validate(length(min = 1))]
    pub log_filter: String,
    /// Emit logs as line-delimited JSON. `false` = pretty fmt for terminals.
    pub log_json: bool,
    /// Optional OTLP gRPC endpoint, e.g. `http://localhost:4317`.
    pub otlp_endpoint: Option<Url>,
    /// `service.name` resource attribute for exported spans/metrics.
    #[validate(length(min = 1))]
    pub service_name: String,
    /// Sample fraction in `[0.0, 1.0]` for span export. 1.0 = always.
    #[validate(range(min = 0.0, max = 1.0))]
    pub trace_sample_ratio: f64,
    /// Optional second bind address (`host:port`) for the operational surface:
    /// `/metrics` plus the `/health/*` probes. When set, `/metrics` is served
    /// **only** here — moving the unauthenticated scrape target off the public
    /// bind so firewall policy can differ per surface. When unset (default),
    /// everything is served from `server.bind` as a single listener.
    #[validate(length(min = 3))]
    pub metrics_bind: Option<String>,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            log_filter: "info,falcon=debug".to_string(),
            log_json: false,
            otlp_endpoint: None,
            service_name: "falcon".to_string(),
            trace_sample_ratio: 1.0,
            metrics_bind: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct StorageConfig {
    /// Primary backend; segments are durable iff this write succeeds (or a
    /// fallback within the budget).
    pub primary: StorageBackendConfig,
    /// Synchronous fallbacks tried in order if `primary` fails.
    pub fallbacks: Vec<StorageBackendConfig>,
    /// Async replicas; failures here are logged but do not block recording.
    pub replicas: Vec<StorageBackendConfig>,
    /// Maximum wall-clock budget for the primary→fallback chain before a
    /// segment write is declared failed. Matches the README's "10 s tolerance"
    /// promise.
    #[serde(with = "humantime_serde_compat")]
    pub fallback_budget: Duration,
    /// At-rest encryption settings. Disabled by default; recommended for prod.
    #[validate(nested)]
    pub encryption: EncryptionConfig,
    /// Readiness watermark for filesystem backends: `/health/ready` degrades
    /// (503) when any filesystem root has fewer free bytes than this, while
    /// recording continues best-effort. Ignored when no filesystem backend is
    /// configured. Default 1 GiB.
    pub disk_min_free_bytes: u64,
    /// Fsync filesystem segment writes (file + parent dir) after close so a
    /// completed write survives power loss. Default `true`; `false` opts out
    /// for flash-wear-sensitive installs. Memory/S3 backends ignore it.
    pub fsync_on_write: bool,
    /// Orphan reconciliation sweep: delete stored objects under `cameras/`
    /// that no DB row references (crash-mid-put garbage). One pass shortly
    /// after boot, then every `orphan_sweep_interval`.
    pub orphan_sweep_enabled: bool,
    /// Objects younger than this are never considered orphans — it must
    /// comfortably exceed the put→row-insert window (milliseconds), so an
    /// in-flight write is never collected.
    #[serde(with = "humantime_serde_compat")]
    pub orphan_grace: Duration,
    /// How often the orphan sweep runs after the initial post-boot pass.
    #[serde(with = "humantime_serde_compat")]
    pub orphan_sweep_interval: Duration,
    /// Maximum orphaned objects deleted per sweep pass.
    pub orphan_max_delete_per_sweep: u32,
    /// Emergency disk-pressure eviction: when free space on a filesystem
    /// root falls below `disk_min_free_bytes`, evict the oldest ended
    /// segments — ignoring `retention_days` — until free space clears the
    /// watermark plus `disk_evict_hysteresis_bytes`. Loud: degrades the
    /// `storage:disk` health component and counts every evicted segment.
    /// An NVR that stops recording is worse than one trimming its oldest
    /// footage; disable to fail readiness-only instead.
    pub disk_evict_enabled: bool,
    /// Hysteresis margin above the watermark at which eviction stops.
    /// Default 512 MiB.
    pub disk_evict_hysteresis_bytes: u64,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            primary: StorageBackendConfig::Filesystem {
                root: PathBuf::from("data/segments"),
            },
            fallbacks: Vec::new(),
            replicas: Vec::new(),
            fallback_budget: Duration::from_secs(10),
            encryption: EncryptionConfig::default(),
            disk_min_free_bytes: 1_073_741_824,
            fsync_on_write: true,
            orphan_sweep_enabled: true,
            orphan_grace: Duration::from_secs(3600),
            orphan_sweep_interval: Duration::from_secs(21_600),
            orphan_max_delete_per_sweep: 100,
            disk_evict_enabled: true,
            disk_evict_hysteresis_bytes: 536_870_912,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StorageBackendConfig {
    Filesystem {
        root: PathBuf,
    },
    S3 {
        bucket: String,
        region: String,
        #[serde(default)]
        prefix: String,
        endpoint: Option<Url>,
        /// Optional named access key. The secret is read from
        /// `FALCON_STORAGE__*__SECRET_KEY` or the value referenced by
        /// `secret_key_env` (an env var name).
        access_key_id: Option<String>,
        secret_key_env: Option<String>,
    },
    /// In-process map; only intended for tests and the `dev-noauth` server.
    Memory,
}

impl StorageBackendConfig {
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Filesystem { .. } => "filesystem",
            Self::S3 { .. } => "s3",
            Self::Memory => "memory",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct EncryptionConfig {
    pub enabled: bool,
    /// Where to read the 32-byte master key from. Required when enabled.
    pub key_vault: KeyVaultConfig,
}

impl EncryptionConfig {
    /// Validate the encryption configuration. When `enabled` is set the
    /// `key_vault` must be reachable: the reference itself must be non-empty
    /// (an env var name / a file path) *and* the material it points at must be
    /// present and non-empty. We do not check that the key decodes to 32 bytes
    /// here — that happens when the cipher is constructed.
    pub fn check(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if self.enabled {
            match &self.key_vault {
                KeyVaultConfig::Env { var } => {
                    if var.is_empty() {
                        errors.add(
                            "key_vault.var",
                            ValidationError::new("env var name must be set"),
                        );
                    } else if std::env::var(var)
                        .map(|v| v.trim().is_empty())
                        .unwrap_or(true)
                    {
                        errors.add(
                            "key_vault.var",
                            ValidationError::new("env_var_empty").with_message(
                                format!(
                                    "encryption is enabled but env var {var:?} is unset or empty"
                                )
                                .into(),
                            ),
                        );
                    }
                }
                KeyVaultConfig::File { path } => {
                    if path.as_os_str().is_empty() {
                        errors.add(
                            "key_vault.path",
                            ValidationError::new("key file path must be set"),
                        );
                    } else if std::fs::metadata(path)
                        .map(|m| m.len() == 0)
                        .unwrap_or(true)
                    {
                        errors.add(
                            "key_vault.path",
                            ValidationError::new("key_file_empty").with_message(
                                format!(
                                    "encryption is enabled but key file {} is missing or empty",
                                    path.display()
                                )
                                .into(),
                            ),
                        );
                    }
                }
            }
        }
        if errors.errors().is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum KeyVaultConfig {
    /// Read the base64-encoded master key from this env var.
    Env { var: String },
    /// Read the master key bytes from a file (must be exactly 32 bytes).
    File { path: PathBuf },
}

impl Default for KeyVaultConfig {
    fn default() -> Self {
        Self::Env {
            var: "FALCON_MASTER_KEY".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct DatabaseConfig {
    /// SQLite URL, e.g. `sqlite://data/falcon.sqlite?mode=rwc`.
    #[validate(length(min = 1))]
    pub url: String,
    /// `sqlx` connection pool size.
    #[validate(range(min = 1, max = 256))]
    pub max_connections: u32,
    /// Run pending migrations automatically on startup.
    pub auto_migrate: bool,
    /// WAL auto-checkpoint threshold in pages ([db/repositories] D9). SQLite
    /// applies 1000 implicitly; Falcon states it so the durability policy is
    /// readable in one place and tunable for flash-wear-sensitive installs
    /// ([operations/host-setup]). `0` disables auto-checkpointing entirely,
    /// which is only safe alongside `checkpoint_on_shutdown` plus an
    /// operator-driven checkpoint schedule.
    #[validate(range(max = 1_000_000))]
    pub wal_autocheckpoint_pages: u32,
    /// Cap on the `-wal` file after a checkpoint, in bytes
    /// (`PRAGMA journal_size_limit`). Without it a single large write burst
    /// leaves the WAL permanently grown, because checkpointing rewinds the
    /// file without shrinking it. `0` means "truncate to empty"; a negative
    /// limit (no cap) is deliberately not expressible.
    #[validate(range(max = 68_719_476_736u64))]
    pub journal_size_limit_bytes: u64,
    /// Run `PRAGMA wal_checkpoint(TRUNCATE)` during graceful shutdown, after
    /// every writer has drained ([db/repositories] D9). Leaves a clean,
    /// empty WAL so the next boot's `quick_check` reads only the main
    /// database file.
    pub checkpoint_on_shutdown: bool,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: "sqlite://data/falcon.sqlite?mode=rwc".to_string(),
            max_connections: 16,
            auto_migrate: true,
            wal_autocheckpoint_pages: 1000,
            journal_size_limit_bytes: 67_108_864,
            checkpoint_on_shutdown: true,
        }
    }
}

/// Global RTSP ingest tuning ([stream/ingest](../../docs/stream/ingest.md)).
///
/// These bound how long a camera session may sit in an undetectable-failure
/// state: without them, a half-open TCP connection or a camera that stops
/// sending frames would hang the session until the OS gave up.
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct IngestConfig {
    /// Budget for *each* RTSP setup phase (DESCRIBE, SETUP, PLAY). On
    /// expiry the attempt fails with `StreamError::Timeout` and the camera
    /// supervisor retries with backoff.
    #[serde(with = "humantime_serde_compat")]
    pub connect_timeout: Duration,
    /// Maximum silence between demuxed frames before the session is
    /// declared dead and torn down for supervisor-driven reconnect.
    #[serde(with = "humantime_serde_compat")]
    pub read_timeout: Duration,
    /// Consecutive malformed access units tolerated (each skipped and
    /// counted) before the session is torn down
    /// ([stream/ingest](../../docs/stream/ingest.md) invalid-frame gate).
    pub max_consecutive_invalid_frames: u32,
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(30),
            max_consecutive_invalid_frames: 30,
        }
    }
}

/// `[decode]` — keyframe decode backend selection for CV analysis
/// ([cv/pipeline](../../docs/cv/pipeline.md) D6). Decode is for *analysis
/// only* — detection, face recognition, and the luma motion gate; no decoded
/// pixel is ever re-encoded.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct DecodeConfig {
    /// Which production `KeyframeDecoder` the composition root selects.
    /// Selection happens once at startup and never re-runs per keyframe.
    pub backend: DecodeBackend,
}

/// `decode.backend` values ([cv/pipeline](../../docs/cv/pipeline.md) D6):
///
/// - `auto` (default): probe for a usable NVDEC device once at startup; on
///   success use the NVDEC backend, otherwise fall back to the CPU backend
///   with a loud `WARN` naming the probe-failure reason and a degraded
///   `cv:decode` health component.
/// - `nvdec`: require NVDEC — a failed probe is a **startup abort**, never a
///   silent fallback.
/// - `cpu`: use the CPU backend unconditionally; no probe is run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecodeBackend {
    #[default]
    Auto,
    Nvdec,
    Cpu,
}

impl DecodeBackend {
    /// The config-file spelling of the variant (`auto` / `nvdec` / `cpu`),
    /// for logs and health-event details.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Nvdec => "nvdec",
            Self::Cpu => "cpu",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct DetectionConfig {
    /// Master switch.
    pub enabled: bool,
    /// Run detection at most this often per camera.
    #[serde(with = "humantime_serde_compat")]
    pub interval: Duration,
    /// Path to the YOLO ONNX model.
    pub model_path: PathBuf,
    /// Optional SHA-256 of the ONNX model (lowercase hex). Verified at startup.
    pub model_sha256: Option<String>,
    /// Minimum confidence to publish a detection.
    #[validate(range(min = 0.0, max = 1.0))]
    pub confidence_threshold: f32,
    /// Debounce per (camera, label) so a still scene of the same person
    /// doesn't flood subscribers.
    #[serde(with = "humantime_serde_compat")]
    pub event_debounce: Duration,
    /// Consecutive keyframe-decode failures per camera before the
    /// `cv:camera:{id}` health component degrades (first success recovers).
    /// `0` disables the degradation signal (failures are still counted).
    pub decode_failure_threshold: u32,
    /// Capacity of the deferred-write queue holding detection/face rows
    /// whose DB insert failed (shared across kinds). Overflow drops the
    /// oldest entry loudly and degrades `cv:persistence`.
    pub write_retry_capacity: u32,
    /// Deferred rows older than this are dropped (loudly) instead of
    /// retried forever.
    #[serde(with = "humantime_serde_compat")]
    pub write_retry_max_age: Duration,
}

impl Default for DetectionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: Duration::from_millis(500),
            model_path: PathBuf::from("models/yolov8n.onnx"),
            model_sha256: None,
            confidence_threshold: 0.45,
            event_debounce: Duration::from_secs(10),
            decode_failure_threshold: 10,
            write_retry_capacity: 512,
            write_retry_max_age: Duration::from_secs(300),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct FaceConfig {
    pub enabled: bool,
    /// Path to the face detector ONNX (e.g. RetinaFace or BlazeFace).
    pub detector_model_path: PathBuf,
    pub detector_model_sha256: Option<String>,
    /// Path to the face embedding ONNX (e.g. ArcFace).
    pub embedder_model_path: PathBuf,
    pub embedder_model_sha256: Option<String>,
    /// Cosine-similarity threshold above which a face matches an identity.
    #[validate(range(min = 0.0, max = 1.0))]
    pub match_threshold: f32,
    /// Minimum face detection confidence.
    #[validate(range(min = 0.0, max = 1.0))]
    pub detector_confidence: f32,
}

impl Default for FaceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            detector_model_path: PathBuf::from("models/retinaface.onnx"),
            detector_model_sha256: None,
            embedder_model_path: PathBuf::from("models/arcface.onnx"),
            embedder_model_sha256: None,
            match_threshold: 0.55,
            detector_confidence: 0.7,
        }
    }
}

/// `[audio]` — sound-event classification ([cv/audio](../../docs/cv/audio.md),
/// [configuration](../../docs/configuration.md)). The whole subsystem is
/// **off by default** (cv/audio.md D7): with `enabled = false` nothing is
/// demuxed, no model is loaded, and every other key in this section is inert.
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
#[validate(schema(function = "validate_audio_config"))]
pub struct AudioConfig {
    /// Master switch for audio demux and classification.
    pub enabled: bool,
    /// Path to the YAMNet ONNX model.
    pub model_path: PathBuf,
    /// Optional SHA-256 of the ONNX model (lowercase hex). Verified at
    /// startup; a mismatch aborts (cv/models.md D2).
    pub model_sha256: Option<String>,
    /// Minimum mapped-class score to emit a sound event.
    #[validate(range(min = 0.0, max = 1.0))]
    pub confidence_threshold: f32,
    /// Debounce per (camera, class) — longer than detection's because a
    /// siren is continuous for minutes (cv/audio.md D2).
    #[serde(with = "humantime_serde_compat")]
    pub event_debounce: Duration,
    /// Let a sound event force the motion gate open; inert while
    /// `enabled = false`.
    pub trigger_recording: bool,
    /// Classes that may trigger recording. Legal values are the four pinned
    /// class names (`sharp_sound`, `alarm`, `glass_break`, `speech`);
    /// anything else is a load error.
    pub trigger_classes: Vec<String>,
    /// How long a triggering event holds the motion gate open.
    #[serde(with = "humantime_serde_compat")]
    pub trigger_cooldown: Duration,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model_path: PathBuf::from("models/yamnet.onnx"),
            model_sha256: None,
            confidence_threshold: 0.60,
            event_debounce: Duration::from_secs(30),
            trigger_recording: true,
            // `speech` deliberately excluded: far too common to gate
            // recording on (cv/audio.md "Audio-triggered recording").
            trigger_classes: vec![
                "sharp_sound".to_string(),
                "alarm".to_string(),
                "glass_break".to_string(),
            ],
            trigger_cooldown: Duration::from_secs(30),
        }
    }
}

/// A misspelled trigger class must be a startup error, not a silently dead
/// trigger — a class that can never fire means a sound that never records
/// (the `deny_unknown_fields` spirit, configuration.md D2).
fn validate_audio_config(cfg: &AudioConfig) -> Result<(), ValidationError> {
    for class in &cfg.trigger_classes {
        if crate::event_bus::AudioClass::parse(class).is_none() {
            return Err(ValidationError::new("audio_trigger_class").with_message(
                format!(
                    "audio.trigger_classes entry `{class}` is not a pinned audio class \
                     (sharp_sound, alarm, glass_break, speech)"
                )
                .into(),
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct AuthConfig {
    /// Master switch. When `false` (and `dev-noauth` feature is compiled in),
    /// the server skips JWT verification entirely. Refuses to start in
    /// release builds.
    pub enabled: bool,
    /// OIDC issuer URL (the one used in the `iss` claim and for discovery).
    pub issuer: Option<Url>,
    /// Expected `aud` claim.
    pub audience: Option<String>,
    /// How long to cache the JWKS document before refetching.
    #[serde(with = "humantime_serde_compat")]
    pub jwks_cache_ttl: Duration,
    /// Maximum allowed clock skew when validating `iat`/`exp` claims.
    #[serde(with = "humantime_serde_compat")]
    pub clock_skew: Duration,
    /// The public OIDC client id the first-party web frontend uses for its
    /// browser Authorization Code + PKCE login
    /// ([api/auth](../../docs/api/auth.md), [server/ops-ui](../../docs/server/ops-ui.md)).
    /// Served to the browser as static configuration in the app shell — a
    /// client identifier, never a secret (public clients have none; PKCE
    /// replaces it). Default `"falcon-web"`, matching the dev-stack dex
    /// client (`deploy/dex.yaml`).
    pub browser_client_id: Option<String>,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            issuer: None,
            audience: None,
            jwks_cache_ttl: Duration::from_secs(600),
            clock_skew: Duration::from_secs(30),
            browser_client_id: Some("falcon-web".to_string()),
        }
    }
}

/// `[mqtt]` — the optional MQTT publisher ([server/mqtt](../../docs/server/mqtt.md)).
/// Presence of the section enables it.
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
#[validate(schema(function = "validate_mqtt_config"))]
pub struct MqttConfig {
    /// Broker address as `host:port` (plain TCP).
    #[validate(length(min = 3))]
    pub broker: String,
    /// MQTT client identifier.
    #[validate(length(min = 1))]
    pub client_id: String,
    /// Topic prefix for everything Falcon publishes.
    #[validate(length(min = 1))]
    pub topic_prefix: String,
    /// Optional credentials; the password is read from the env var named by
    /// `password_env` (secrets never sit in TOML, D5).
    pub username: Option<String>,
    pub password_env: Option<String>,
    /// Publish Home Assistant MQTT-discovery configs on connect.
    pub ha_discovery: bool,
    /// Home Assistant discovery topic prefix.
    #[validate(length(min = 1))]
    pub ha_discovery_prefix: String,
}

impl Default for MqttConfig {
    fn default() -> Self {
        Self {
            broker: "localhost:1883".to_string(),
            client_id: "falcon".to_string(),
            topic_prefix: "falcon".to_string(),
            username: None,
            password_env: None,
            ha_discovery: true,
            ha_discovery_prefix: "homeassistant".to_string(),
        }
    }
}

fn validate_mqtt_config(mqtt: &MqttConfig) -> Result<(), ValidationError> {
    if mqtt.username.is_some() && mqtt.password_env.is_none() {
        return Err(ValidationError::new(
            "mqtt.username requires mqtt.password_env",
        ));
    }
    if !mqtt.broker.contains(':') {
        return Err(ValidationError::new("mqtt.broker must be host:port"));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
#[validate(schema(function = "validate_camera_config"))]
pub struct CameraConfig {
    pub id: CameraId,
    #[validate(length(min = 1))]
    pub name: String,
    /// Where to pull frames from. `rtsp://` selects the production RTSP
    /// ingest; `synthetic://` selects the built-in test-pattern generator
    /// (dev/test/bench), whose cadence is tunable via
    /// `?fps=<1..=240>&keyframe_every=<1..=3600>` query parameters. No other
    /// scheme exists.
    pub url: Url,
    /// Optional basic/digest credentials. The password is read from the env
    /// var named here so secrets never sit in the TOML.
    pub username: Option<String>,
    pub password_env: Option<String>,
    /// Optional ONVIF device-service endpoint for this camera
    /// (conventionally `http://<host>/onvif/device_service`), consumed by
    /// the PTZ mutation backend ([api/graphql] PTZ, [stream/onvif] D7).
    /// **PTZ is opt-in per camera**: absent means the camera advertises no
    /// PTZ capability and the PTZ surface refuses commands with a typed
    /// error instead of timing out against a host that never spoke ONVIF.
    /// ONVIF requests authenticate with the same `username`/`password_env`
    /// pair as RTSP (stream/onvif.md D3).
    #[serde(default)]
    pub onvif_url: Option<Url>,
    /// Subscribe to the camera's ONVIF pull-point event stream and feed its
    /// motion notifications into recording ([stream/recording] "ONVIF
    /// -triggered force-open"). Requires `onvif_url`: capability is declared,
    /// never guessed from the RTSP host ([stream/onvif] D7).
    ///
    /// With `motion_gating = true` the device's motion reinforces Falcon's
    /// own visual gate and takes over if that analysis turns out to be
    /// impossible for the camera's codec; with `motion_gating = false` it
    /// becomes the gate outright.
    #[serde(default)]
    pub onvif_events: bool,
    /// Preferred RTP transport.
    #[serde(default)]
    pub transport: RtspTransport,
    /// Target segment duration in seconds. Real segment length is rounded to
    /// the nearest keyframe boundary.
    #[validate(range(min = 1.0, max = 60.0))]
    pub segment_duration_seconds: f32,
    /// Serve this camera's live stream as Low-Latency HLS
    /// ([stream/hls] D1).
    ///
    /// Off by default, and deliberately so. Turning it on changes the shape
    /// of every segment this camera writes — one `moof`+`mdat` becomes a run
    /// of parts — and adds `EXT-X-PART` rows plus blocking playlist reload
    /// to its live playlist. Falcon has no browser harness, so the playlists
    /// are verified against the RFC's text and the muxer against a demuxer,
    /// never against a real player ([feature-inventory] LL-HLS). Shipping
    /// that on by default would apply an unvalidated format change to
    /// footage that is already written and cannot be re-recorded; flipping
    /// the default later, once a player has confirmed it, costs one line.
    ///
    /// With this off the recorder emits exactly one part per segment, which
    /// is byte-identical to the pre-LL-HLS output.
    #[serde(default)]
    pub llhls: bool,
    /// Target length of one LL-HLS partial segment, in seconds
    /// ([stream/hls] `EXT-X-PART`). The live-edge latency floor: a player
    /// can start playing a part as soon as it is muxed rather than waiting
    /// for the whole segment. Parts are held in memory and never written to
    /// storage, so lowering this costs CPU and RAM, never disk writes
    /// ([operations/host-setup] "Write budget").
    #[serde(default = "default_part_duration_seconds")]
    #[validate(range(min = 0.1, max = 4.0))]
    pub part_duration_seconds: f32,
    /// Keep at most this many days of recordings. 0 = forever.
    #[validate(range(min = 0, max = 3650))]
    pub retention_days: u32,
    /// Run motion gating before recording? Off = always record.
    pub motion_gating: bool,
    /// Fraction of the analysis pixels that must change before the gate
    /// fires ([stream/recording] `LumaDeltaGate`). Per-zone overrides arrive
    /// with motion zones; today this is the whole-frame sensitivity.
    #[serde(default = "default_motion_sensitivity")]
    #[validate(range(exclusive_min = 0.0, max = 1.0))]
    pub motion_sensitivity: f32,
    /// Per-pixel absolute luma delta (of 0..255) counted as changed; below
    /// it is sensor noise ([stream/recording] `LumaDeltaGate`).
    #[serde(default = "default_motion_luma_threshold")]
    #[validate(range(min = 1, max = 255))]
    pub motion_luma_threshold: u8,
    /// Media time that must pass with no confirmed motion before the gate
    /// returns to idle ([stream/recording] cooldown & hysteresis).
    #[serde(default = "default_motion_cooldown_seconds")]
    #[validate(range(min = 0.0, max = 3600.0))]
    pub motion_cooldown_seconds: f64,
    /// Named polygon motion zones ([stream/recording] "Per-camera polygon
    /// zones"). Empty (the default) = one implicit zone covering the whole
    /// frame at `motion_sensitivity`; zones are opt-in refinement.
    #[serde(default)]
    pub zones: Vec<ZoneConfig>,
    /// Run object/face detection on this camera?
    pub detection_enabled: bool,
    /// Run face recognition on this camera?
    pub face_enabled: bool,
}

/// One named motion zone: a polygon in normalized `[0, 1]` frame coordinates
/// (origin top-left, resolution-independent) with an optional per-zone
/// sensitivity override ([stream/recording] "Per-camera polygon zones",
/// [configuration](../../docs/configuration.md) `cameras.<label>.zones`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZoneConfig {
    /// Zone label, used in logs and the `zone` metric label; non-empty and
    /// unique within the camera.
    pub name: String,
    /// At least 3 vertices, every coordinate in `[0.0, 1.0]`.
    pub polygon: Vec<[f64; 2]>,
    /// Per-zone override of the firing fraction, in `(0.0, 1.0]`; inherits
    /// the camera's `motion_sensitivity` when absent.
    pub sensitivity: Option<f32>,
}

fn default_part_duration_seconds() -> f32 {
    0.5
}

fn default_motion_sensitivity() -> f32 {
    0.02
}

fn default_motion_luma_threshold() -> u8 {
    12
}

fn default_motion_cooldown_seconds() -> f64 {
    10.0
}

fn validate_camera_config(camera: &CameraConfig) -> Result<(), ValidationError> {
    if camera.username.is_some() && camera.password_env.is_none() {
        return Err(ValidationError::new(
            "camera.username requires camera.password_env",
        ));
    }
    if camera.part_duration_seconds > camera.segment_duration_seconds {
        return Err(ValidationError::new(
            "camera.part_duration_seconds must not exceed camera.segment_duration_seconds",
        ));
    }
    validate_camera_zones(&camera.zones)?;
    if camera.onvif_events && camera.onvif_url.is_none() {
        return Err(ValidationError::new(
            "camera.onvif_events requires camera.onvif_url",
        ));
    }
    if let Some(onvif_url) = &camera.onvif_url
        && !matches!(onvif_url.scheme(), "http" | "https")
    {
        return Err(ValidationError::new(
            "camera.onvif_url scheme must be http or https",
        ));
    }
    match camera.url.scheme() {
        "rtsp" => Ok(()),
        "synthetic" => validate_synthetic_url(&camera.url),
        _ => Err(ValidationError::new(
            "camera.url scheme must be rtsp or synthetic",
        )),
    }
}

/// Load-time motion-zone validation ([stream/recording] "Per-camera polygon
/// zones", [configuration](../../docs/configuration.md)
/// `cameras.<label>.zones`): names non-empty and
/// unique, polygons non-degenerate with in-range coordinates, sensitivities
/// in `(0.0, 1.0]`, and — the rasterization rule — every polygon must cover
/// at least one pixel at the analysis resolution. A zone that can never fire
/// means a camera that never records, so an empty mask is a load error, not
/// a silently dead zone. The offending camera key is prepended by
/// [`FalconConfig::load`]'s per-camera wrapper.
///
/// Public because the GraphQL zone mutations (api/graphql.md) apply exactly
/// this validation — same rules, same pinned messages — to zones arriving
/// over the wire before persisting them.
pub fn validate_camera_zones(zones: &[ZoneConfig]) -> Result<(), ValidationError> {
    let mut seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for zone in zones {
        if zone.name.is_empty() {
            return Err(ValidationError::new("zone_name_empty")
                .with_message("zone name must be non-empty".into()));
        }
        if !seen.insert(&zone.name) {
            return Err(ValidationError::new("zone_name_duplicate").with_message(
                format!(
                    "zone \"{}\": duplicate zone name within the camera",
                    zone.name
                )
                .into(),
            ));
        }
        if zone.polygon.len() < 3 {
            return Err(
                ValidationError::new("zone_polygon_degenerate").with_message(
                    format!(
                        "zone \"{}\": polygon must have at least 3 vertices",
                        zone.name
                    )
                    .into(),
                ),
            );
        }
        if zone
            .polygon
            .iter()
            .flatten()
            .any(|c| !(0.0..=1.0).contains(c))
        {
            return Err(
                ValidationError::new("zone_polygon_out_of_range").with_message(
                    format!(
                        "zone \"{}\": polygon coordinates must be within [0.0, 1.0]",
                        zone.name
                    )
                    .into(),
                ),
            );
        }
        if zone.sensitivity.is_some_and(|s| !(s > 0.0 && s <= 1.0)) {
            return Err(
                ValidationError::new("zone_sensitivity_out_of_range").with_message(
                    format!("zone \"{}\": sensitivity must be in (0.0, 1.0]", zone.name).into(),
                ),
            );
        }
        let mask = crate::zones::rasterize_polygon(
            &zone.polygon,
            crate::zones::ZONE_ANALYSIS_WIDTH,
            crate::zones::ZONE_ANALYSIS_HEIGHT,
        );
        if mask.is_empty() {
            return Err(ValidationError::new("zone_mask_empty").with_message(
                format!(
                    "zone \"{}\": polygon rasterizes to an empty mask at the {}x{} analysis \
                     resolution — the zone could never fire",
                    zone.name,
                    crate::zones::ZONE_ANALYSIS_WIDTH,
                    crate::zones::ZONE_ANALYSIS_HEIGHT,
                )
                .into(),
            ));
        }
    }
    Ok(())
}

/// Load-time validation of a `synthetic://` camera URL's query parameters, in
/// the same spirit as `deny_unknown_fields`: only `fps` (1..=240) and
/// `keyframe_every` (1..=3600) exist, and a typo'd or out-of-range parameter
/// is a startup error, not a silently applied default. The composition root
/// re-parses the (now known-valid) parameters when building the ingest.
fn validate_synthetic_url(url: &Url) -> Result<(), ValidationError> {
    for (key, value) in url.query_pairs() {
        let valid = match key.as_ref() {
            "fps" => value.parse::<u32>().is_ok_and(|v| (1..=240).contains(&v)),
            "keyframe_every" => value.parse::<u32>().is_ok_and(|v| (1..=3600).contains(&v)),
            _ => {
                return Err(ValidationError::new(
                    "synthetic camera URL accepts only fps and keyframe_every parameters",
                ));
            }
        };
        if !valid {
            return Err(ValidationError::new(
                "synthetic camera URL parameter out of range (fps 1..=240, keyframe_every 1..=3600)",
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RtspTransport {
    #[default]
    Tcp,
    Udp,
}

/// `humantime_serde` is convenient but adds another dep; this small adapter
/// supports strings like `"500ms"` / `"10s"` / `"15m"` and plain seconds.
mod humantime_serde_compat {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(value: &Duration, ser: S) -> Result<S::Ok, S::Error> {
        let ms = value.as_millis();
        if ms.is_multiple_of(1_000) {
            format!("{}s", ms / 1_000).serialize(ser)
        } else {
            format!("{ms}ms").serialize(ser)
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Duration, D::Error> {
        use serde::de::Error;
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Str(String),
            Number(u64),
        }
        match Repr::deserialize(de)? {
            Repr::Number(secs) => Ok(Duration::from_secs(secs)),
            Repr::Str(s) => parse(&s).map_err(D::Error::custom),
        }
    }

    fn parse(s: &str) -> Result<Duration, String> {
        let s = s.trim();
        if let Some(rest) = s.strip_suffix("ms") {
            return rest
                .trim()
                .parse::<u64>()
                .map(Duration::from_millis)
                .map_err(|e| format!("invalid milliseconds in {s:?}: {e}"));
        }
        if let Some(rest) = s.strip_suffix('s') {
            return rest
                .trim()
                .parse::<u64>()
                .map(Duration::from_secs)
                .map_err(|e| format!("invalid seconds in {s:?}: {e}"));
        }
        if let Some(rest) = s.strip_suffix('m') {
            return rest
                .trim()
                .parse::<u64>()
                .map_err(|e| format!("invalid minutes in {s:?}: {e}"))
                .and_then(|m| checked_secs(m, 60, s))
                .map(Duration::from_secs);
        }
        if let Some(rest) = s.strip_suffix('h') {
            return rest
                .trim()
                .parse::<u64>()
                .map_err(|e| format!("invalid hours in {s:?}: {e}"))
                .and_then(|h| checked_secs(h, 3_600, s))
                .map(Duration::from_secs);
        }
        if let Some(rest) = s.strip_suffix('d') {
            return rest
                .trim()
                .parse::<u64>()
                .map_err(|e| format!("invalid days in {s:?}: {e}"))
                .and_then(|d| checked_secs(d, 86_400, s))
                .map(Duration::from_secs);
        }
        // Fall back to plain integer seconds.
        s.parse::<u64>()
            .map(Duration::from_secs)
            .map_err(|e| format!("invalid duration {s:?}: {e}"))
    }

    /// `value * unit_secs` with overflow reported as a malformed-duration
    /// error (the same path as any other unparseable string) rather than an
    /// arithmetic panic/wrap.
    fn checked_secs(value: u64, unit_secs: u64, input: &str) -> Result<u64, String> {
        value
            .checked_mul(unit_secs)
            .ok_or_else(|| format!("duration {input:?} overflows the representable range"))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use figment::Jail;

    use super::*;

    // All tests that touch `FalconConfig::load` go through `Jail::expect_with`
    // so they share the same global lock and never see leaked `FALCON_*` env
    // vars from sibling tests.

    #[test]
    fn defaults_validate_and_have_sensible_shape() {
        Jail::expect_with(|_jail| {
            let cfg = FalconConfig::default();
            cfg.validate()
                .map_err(|e| figment::Error::from(e.to_string()))?;
            assert_eq!(cfg.server.bind, "127.0.0.1:3000");
            assert!(cfg.cameras.is_empty());
            assert!(cfg.storage.fallback_budget.as_secs() == 10);
            Ok(())
        });
    }

    /// The WAL checkpoint policy is a pinned durability contract
    /// ([db/repositories] D9), not an incidental default: `1000` reproduces
    /// SQLite's implicit auto-checkpoint, `journal_size_limit_bytes` caps a
    /// `-wal` that would otherwise never shrink, and shutdown truncates.
    #[test]
    fn database_checkpoint_defaults_are_pinned() {
        let db = DatabaseConfig::default();
        assert_eq!(db.wal_autocheckpoint_pages, 1000);
        assert_eq!(db.journal_size_limit_bytes, 67_108_864);
        assert!(db.checkpoint_on_shutdown);
    }

    /// Out-of-range checkpoint tuning must fail at load, not silently clamp.
    #[test]
    fn database_checkpoint_bounds_are_validated() {
        let cfg = DatabaseConfig {
            wal_autocheckpoint_pages: 1_000_001,
            ..DatabaseConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    /// LL-HLS is opt-in: a camera nobody configured must serve plain HLS,
    /// because turning it on changes the on-disk shape of every segment that
    /// camera writes ([stream/hls.md] D1).
    #[test]
    fn llhls_is_off_unless_a_camera_asks_for_it() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false
                    [cameras.front]
                    id = "11111111-1111-1111-1111-111111111111"
                    name = "front"
                    url = "rtsp://example/stream"
                    retention_days = 7
                    motion_gating = false
                    segment_duration_seconds = 2.0
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let cfg = FalconConfig::load(Some(Path::new("config.toml")))
                .map_err(|e| figment::Error::from(e.to_string()))?;
            let camera = &cfg.cameras["front"];
            assert!(!camera.llhls, "llhls must default off");
            assert!(
                (camera.part_duration_seconds - 0.5).abs() < f32::EPSILON,
                "the part target keeps its pinned default"
            );
            Ok(())
        });
    }

    /// The struct every cross-field test starts from.
    fn sample_camera() -> CameraConfig {
        CameraConfig {
            id: CameraId::new(),
            name: "x".into(),
            url: Url::parse("rtsp://example/stream").unwrap(),
            username: None,
            password_env: None,
            onvif_url: None,
            onvif_events: false,
            transport: RtspTransport::Tcp,
            segment_duration_seconds: 2.0,
            llhls: false,
            part_duration_seconds: 0.5,
            retention_days: 1,
            motion_gating: false,
            motion_sensitivity: 0.02,
            motion_luma_threshold: 12,
            motion_cooldown_seconds: 10.0,
            zones: Vec::new(),
            detection_enabled: false,
            face_enabled: false,
        }
    }

    /// The two cross-field rules S78-S80 introduced must fail at load rather
    /// than produce a playlist that promises what the recorder cannot cut, or
    /// a subscription with nowhere to connect.
    #[test]
    fn camera_cross_field_rules_are_enforced() {
        let base = sample_camera();

        let mut too_long = base.clone();
        too_long.part_duration_seconds = 3.0;
        assert!(
            validate_camera_config(&too_long).is_err(),
            "a part longer than its segment must be refused"
        );

        let mut events_without_url = base.clone();
        events_without_url.onvif_events = true;
        events_without_url.onvif_url = None;
        assert!(
            validate_camera_config(&events_without_url).is_err(),
            "onvif_events without onvif_url must be refused"
        );

        assert!(validate_camera_config(&base).is_ok());
    }

    /// S68: the `[audio]` defaults are the pinned ones (configuration.md) —
    /// off by default (cv/audio.md D7), 30s debounce/cooldown, and the three
    /// non-speech trigger classes.
    #[test]
    fn audio_defaults_are_pinned() {
        let audio = AudioConfig::default();
        assert!(!audio.enabled, "audio must be off by default (D7)");
        assert_eq!(audio.model_path, PathBuf::from("models/yamnet.onnx"));
        assert!((audio.confidence_threshold - 0.60).abs() < f32::EPSILON);
        assert_eq!(audio.event_debounce, Duration::from_secs(30));
        assert!(audio.trigger_recording);
        assert_eq!(
            audio.trigger_classes,
            vec!["sharp_sound", "alarm", "glass_break"],
            "speech must not trigger recording by default"
        );
        assert_eq!(audio.trigger_cooldown, Duration::from_secs(30));
        assert!(audio.validate().is_ok());
    }

    /// S68: a misspelled trigger class is a load error, not a silently dead
    /// trigger.
    #[test]
    fn audio_rejects_unknown_trigger_class() {
        let audio = AudioConfig {
            trigger_classes: vec!["glass_brake".to_string()],
            ..AudioConfig::default()
        };
        let err = audio.validate().expect_err("must reject unknown class");
        assert!(err.to_string().contains("glass_brake"));
    }

    #[test]
    fn toml_round_trip_with_camera() {
        Jail::expect_with(|jail| {
            // Encryption is enabled below, so the referenced key must be
            // present. The var name is deliberately *not* `FALCON_`-prefixed:
            // figment's `Env::prefixed("FALCON_")` provider would otherwise try
            // to parse it as a config key and trip `deny_unknown_fields`.
            jail.set_env(
                "TEST_MASTER_KEY",
                "dGVzdC1tYXN0ZXIta2V5LTMyLWJ5dGVzLXBhZA==",
            );
            jail.create_file(
                "config.toml",
                r#"
                    [server]
                    bind = "127.0.0.1:8081"
                    enable_playground = false

                    [auth]
                    enabled = false

                    [storage.primary]
                    kind = "filesystem"
                    root = "/var/lib/falcon/segments"

                    [storage]
                    fallback_budget = "8s"

                    [storage.encryption]
                    enabled = true
                    [storage.encryption.key_vault]
                    source = "env"
                    var = "TEST_MASTER_KEY"

                    [cameras.front_door]
                    id = "0192f7b8-7c80-7000-8000-000000000001"
                    name = "Front door"
                    url = "rtsp://cam-1.lan:554/h264/main"
                    segment_duration_seconds = 2.0
                    retention_days = 30
                    motion_gating = false
                    detection_enabled = true
                    face_enabled = true
                "#,
            )?;
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert_eq!(cfg.server.bind, "127.0.0.1:8081");
            assert!(!cfg.server.enable_playground);
            assert_eq!(cfg.storage.fallback_budget, Duration::from_secs(8));
            assert!(cfg.storage.encryption.enabled);
            assert_eq!(cfg.cameras.len(), 1);
            let cam = &cfg.cameras["front_door"];
            assert_eq!(cam.name, "Front door");
            assert_eq!(cam.url.scheme(), "rtsp");
            assert_eq!(cam.retention_days, 30);
            Ok(())
        });
    }

    #[test]
    fn env_var_override_wins_over_toml() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [server]
                    bind = "127.0.0.1:8081"

                    [auth]
                    enabled = false
                "#,
            )?;
            jail.set_env("FALCON_SERVER__BIND", "0.0.0.0:9090");
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert_eq!(cfg.server.bind, "0.0.0.0:9090");
            Ok(())
        });
    }

    /// `FALCON_CONFIG` and `FALCON_MASTER_KEY` share the config env prefix but
    /// are not config keys (the CLI config path and the default encryption key
    /// vault var). Loading must ignore them instead of tripping
    /// `deny_unknown_fields` — the documented compose deployment sets both.
    #[test]
    fn reserved_falcon_env_vars_do_not_break_load() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false
                "#,
            )?;
            jail.set_env("FALCON_CONFIG", "/etc/falcon/config.toml");
            jail.set_env("FALCON_MASTER_KEY", "c2VjcmV0LW1hc3Rlci1rZXktbWF0ZXJpYWw=");
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert!(!cfg.auth.enabled);
            Ok(())
        });
    }

    #[test]
    fn rejects_invalid_camera_url() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [cameras.bad]
                    id = "0192f7b8-7c80-7000-8000-000000000002"
                    name = "x"
                    url = "ftp://nope/"
                    segment_duration_seconds = 2.0
                    retention_days = 1
                    motion_gating = false
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(matches!(err, ConfigError::Validation(_)));
            Ok(())
        });
    }

    /// S64 (configuration.md `[cameras.<label>]`): the motion-gate keys are
    /// optional with the documented defaults — an existing config without
    /// them keeps loading, and the defaults match the pinned gate thresholds.
    #[test]
    fn motion_keys_default_to_documented_values() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [cameras.cam]
                    id = "0192f7b8-7c80-7000-8000-000000000010"
                    name = "cam"
                    url = "synthetic://test/stream"
                    segment_duration_seconds = 2.0
                    retention_days = 1
                    motion_gating = true
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            let cam = cfg.cameras.get("cam").unwrap();
            assert!((cam.motion_sensitivity - 0.02).abs() < f32::EPSILON);
            assert_eq!(cam.motion_luma_threshold, 12);
            assert!((cam.motion_cooldown_seconds - 10.0).abs() < f64::EPSILON);
            Ok(())
        });
    }

    /// S64: out-of-range motion keys are load errors, not silently clamped —
    /// `motion_sensitivity` must be in `(0.0, 1.0]` (0 would mean "every
    /// keyframe is motion") and `motion_luma_threshold` in `[1, 255]`.
    #[test]
    fn out_of_range_motion_keys_are_rejected() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [cameras.cam]
                    id = "0192f7b8-7c80-7000-8000-000000000011"
                    name = "cam"
                    url = "synthetic://test/stream"
                    segment_duration_seconds = 2.0
                    retention_days = 1
                    motion_gating = true
                    motion_sensitivity = 0.0
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(matches!(err, ConfigError::Validation(_)));
            Ok(())
        });
    }

    /// A camera used by the zone tests below; `motion_gating = true` with two
    /// documented-shape zones ([configuration] `cameras.<label>.zones`).
    fn zoned_camera_toml(zones: &str) -> String {
        format!(
            r#"
                [auth]
                enabled = false

                [cameras.driveway]
                id = "0192f7b8-7c80-7000-8000-000000000020"
                name = "Driveway"
                url = "synthetic://test/stream"
                segment_duration_seconds = 2.0
                retention_days = 1
                motion_gating = true
                detection_enabled = false
                face_enabled = false
                {zones}
            "#
        )
    }

    /// S65 (configuration.md `cameras.<label>.zones`): the documented
    /// `[[cameras.X.zones]]` shape parses — `name` + `polygon` + optional
    /// `sensitivity`, with an absent sensitivity inheriting
    /// `motion_sensitivity` (represented as `None` until wiring resolves it).
    #[test]
    fn zones_parse_with_documented_shape() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                &zoned_camera_toml(
                    r#"
                    [[cameras.driveway.zones]]
                    name = "driveway"
                    polygon = [[0.05, 0.55], [0.95, 0.55], [0.95, 0.98], [0.05, 0.98]]
                    sensitivity = 0.015

                    [[cameras.driveway.zones]]
                    name = "front-door"
                    polygon = [[0.40, 0.20], [0.62, 0.20], [0.62, 0.70], [0.40, 0.70]]
                    "#,
                ),
            )?;
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            let cam = &cfg.cameras["driveway"];
            assert_eq!(cam.zones.len(), 2);
            assert_eq!(cam.zones[0].name, "driveway");
            assert_eq!(cam.zones[0].polygon.len(), 4);
            assert!((cam.zones[0].sensitivity.unwrap() - 0.015).abs() < f32::EPSILON);
            assert_eq!(cam.zones[1].name, "front-door");
            assert!(
                cam.zones[1].sensitivity.is_none(),
                "absent sensitivity inherits motion_sensitivity at wiring time"
            );
            Ok(())
        });
    }

    /// S65: an absent `zones` key stays the empty list — the implicit
    /// whole-frame zone; existing zoneless configs keep loading unchanged.
    #[test]
    fn absent_zones_default_to_empty() {
        Jail::expect_with(|jail| {
            jail.create_file("config.toml", &zoned_camera_toml(""))?;
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert!(cfg.cameras["driveway"].zones.is_empty());
            Ok(())
        });
    }

    /// S65: degenerate (< 3 vertices), out-of-range, bad-sensitivity,
    /// duplicate-name, and empty-name zones are load errors with messages
    /// naming the camera and the zone — never silently dead zones.
    #[test]
    fn invalid_zones_are_load_errors_with_pinned_messages() {
        let cases = [
            (
                r#"
                [[cameras.driveway.zones]]
                name = "gate"
                polygon = [[0.1, 0.1], [0.9, 0.9]]
                "#,
                "zone \"gate\": polygon must have at least 3 vertices",
            ),
            (
                r#"
                [[cameras.driveway.zones]]
                name = "gate"
                polygon = [[0.1, 0.1], [1.2, 0.1], [0.5, 0.9]]
                "#,
                "zone \"gate\": polygon coordinates must be within [0.0, 1.0]",
            ),
            (
                r#"
                [[cameras.driveway.zones]]
                name = "gate"
                polygon = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]
                sensitivity = 0.0
                "#,
                "zone \"gate\": sensitivity must be in (0.0, 1.0]",
            ),
            (
                r#"
                [[cameras.driveway.zones]]
                name = "gate"
                polygon = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]

                [[cameras.driveway.zones]]
                name = "gate"
                polygon = [[0.2, 0.2], [0.8, 0.2], [0.5, 0.8]]
                "#,
                "zone \"gate\": duplicate zone name within the camera",
            ),
            (
                r#"
                [[cameras.driveway.zones]]
                name = ""
                polygon = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]
                "#,
                "zone name must be non-empty",
            ),
        ];
        for (zones, expected) in cases {
            Jail::expect_with(|jail| {
                jail.create_file("config.toml", &zoned_camera_toml(zones))?;
                let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
                assert!(matches!(err, ConfigError::Validation(_)), "{err:?}");
                let msg = err.to_string();
                assert!(msg.contains(expected), "expected {expected:?} in {msg:?}");
                assert!(
                    msg.contains("cameras.driveway"),
                    "message must name the camera: {msg:?}"
                );
                Ok(())
            });
        }
    }

    /// S65 (configuration.md zone rasterization rule): a polygon that
    /// rasterizes to an empty mask at the 320x180 analysis resolution — too
    /// small or too degenerate to contain any pixel center — is a load
    /// error naming the camera and zone, not a silently dead zone.
    #[test]
    fn sub_pixel_zone_is_a_load_error() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                &zoned_camera_toml(
                    r#"
                    [[cameras.driveway.zones]]
                    name = "sliver"
                    polygon = [[0.5, 0.5], [0.5005, 0.5], [0.5, 0.5005]]
                    "#,
                ),
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains(
                    "zone \"sliver\": polygon rasterizes to an empty mask at the 320x180 \
                     analysis resolution"
                ),
                "{msg:?}"
            );
            assert!(msg.contains("cameras.driveway"), "{msg:?}");
            Ok(())
        });
    }

    /// A misspelled zone key trips `deny_unknown_fields` like every other
    /// section.
    #[test]
    fn unknown_zone_key_is_rejected() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                &zoned_camera_toml(
                    r#"
                    [[cameras.driveway.zones]]
                    name = "gate"
                    points = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]
                    "#,
                ),
            )?;
            assert!(FalconConfig::load(Some(Path::new("config.toml"))).is_err());
            Ok(())
        });
    }

    /// `http`/`https` were dropped from the accepted camera schemes: no HTTP
    /// ingest exists, and pre-S31 such URLs silently recorded a synthetic test
    /// pattern (configuration.md `[cameras.<label>]`).
    #[test]
    fn rejects_http_camera_url() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [cameras.bad]
                    id = "0192f7b8-7c80-7000-8000-000000000003"
                    name = "x"
                    url = "https://cam.example/mjpeg"
                    segment_duration_seconds = 2.0
                    retention_days = 1
                    motion_gating = false
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(matches!(err, ConfigError::Validation(_)));
            assert!(
                err.to_string()
                    .contains("camera.url scheme must be rtsp or synthetic"),
                "{err}"
            );
            Ok(())
        });
    }

    #[test]
    fn synthetic_camera_url_round_trips_with_parameters() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [cameras.bench]
                    id = "0192f7b8-7c80-7000-8000-000000000004"
                    name = "bench"
                    url = "synthetic://cam/stream?fps=12&keyframe_every=24"
                    segment_duration_seconds = 2.0
                    retention_days = 1
                    motion_gating = false
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            let cam = &cfg.cameras["bench"];
            assert_eq!(cam.url.scheme(), "synthetic");
            assert_eq!(cam.url.query(), Some("fps=12&keyframe_every=24"));
            Ok(())
        });
    }

    #[test]
    fn rejects_unknown_or_out_of_range_synthetic_parameters() {
        for url in [
            "synthetic://cam?fps=0",
            "synthetic://cam?fps=1000",
            "synthetic://cam?keyframe_every=abc",
            "synthetic://cam?color=blue",
        ] {
            let camera = CameraConfig {
                id: CameraId::new(),
                name: "x".into(),
                url: Url::parse(url).unwrap(),
                username: None,
                password_env: None,
                onvif_url: None,
                onvif_events: false,
                transport: RtspTransport::Tcp,
                segment_duration_seconds: 2.0,
                llhls: false,
                part_duration_seconds: 0.5,
                retention_days: 1,
                motion_gating: false,
                motion_sensitivity: 0.02,
                motion_luma_threshold: 12,
                motion_cooldown_seconds: 10.0,
                zones: Vec::new(),
                detection_enabled: false,
                face_enabled: false,
            };
            assert!(camera.validate().is_err(), "{url} must be rejected");
        }
    }

    /// S75 (configuration.md `cameras.<label>.onvif_url`): the optional
    /// ONVIF device-service endpoint parses from TOML and defaults to
    /// absent — PTZ is opt-in per camera.
    #[test]
    fn onvif_url_parses_and_defaults_to_absent() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [cameras.front]
                    id = "0192f7b8-7c80-7000-8000-000000000021"
                    name = "Front"
                    url = "rtsp://cam.lan/main"
                    onvif_url = "http://cam.lan/onvif/device_service"
                    segment_duration_seconds = 2.0
                    retention_days = 1
                    motion_gating = false
                    detection_enabled = false
                    face_enabled = false

                    [cameras.back]
                    id = "0192f7b8-7c80-7000-8000-000000000022"
                    name = "Back"
                    url = "rtsp://cam2.lan/main"
                    segment_duration_seconds = 2.0
                    retention_days = 1
                    motion_gating = false
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert_eq!(
                cfg.cameras["front"].onvif_url.as_ref().unwrap().as_str(),
                "http://cam.lan/onvif/device_service"
            );
            assert!(
                cfg.cameras["back"].onvif_url.is_none(),
                "absent onvif_url means no PTZ capability"
            );
            Ok(())
        });
    }

    /// S75: a non-HTTP(S) `onvif_url` is a load error with the pinned
    /// message — ONVIF device services speak SOAP over HTTP(S) only.
    #[test]
    fn onvif_url_rejects_non_http_schemes() {
        let mut camera = CameraConfig {
            id: CameraId::new(),
            name: "x".into(),
            url: Url::parse("rtsp://cam.lan/main").unwrap(),
            username: None,
            password_env: None,
            onvif_url: Some(Url::parse("rtsp://cam.lan/onvif").unwrap()),
            onvif_events: false,
            transport: RtspTransport::Tcp,
            segment_duration_seconds: 2.0,
            llhls: false,
            part_duration_seconds: 0.5,
            retention_days: 1,
            motion_gating: false,
            motion_sensitivity: 0.02,
            motion_luma_threshold: 12,
            motion_cooldown_seconds: 10.0,
            zones: Vec::new(),
            detection_enabled: false,
            face_enabled: false,
        };
        let err = camera.validate().unwrap_err();
        assert!(
            err.to_string()
                .contains("camera.onvif_url scheme must be http or https"),
            "{err}"
        );
        camera.onvif_url = Some(Url::parse("https://cam.lan/onvif/device_service").unwrap());
        camera.validate().unwrap();
    }

    /// A unit multiplier that overflows `u64` seconds must surface as a clean
    /// `ConfigError::Parse` (the malformed-duration path), never as an
    /// arithmetic overflow panic/wrap.
    #[test]
    fn absurd_duration_multiplier_is_clean_parse_error() {
        Jail::expect_with(|jail| {
            // 1e19 fits in u64, but * 60 does not.
            jail.create_file(
                "config.toml",
                r#"
                    [storage]
                    fallback_budget = "10000000000000000000m"
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(
                matches!(err, ConfigError::Parse(_)),
                "expected parse error, got {err:?}"
            );
            Ok(())
        });
    }

    /// `decode.backend` defaults to `auto` ([cv/pipeline] D6: the common
    /// deployment has no GPU and must keep working, while GPU deployments
    /// should not need opt-in to benefit).
    #[test]
    fn decode_backend_defaults_to_auto() {
        Jail::expect_with(|_| {
            let cfg = FalconConfig::default();
            assert_eq!(cfg.decode.backend, DecodeBackend::Auto);
            assert_eq!(cfg.decode.backend.as_str(), "auto");
            Ok(())
        });
    }

    #[test]
    fn decode_backend_parses_all_documented_values() {
        for (raw, expected) in [
            ("auto", DecodeBackend::Auto),
            ("nvdec", DecodeBackend::Nvdec),
            ("cpu", DecodeBackend::Cpu),
        ] {
            Jail::expect_with(|jail| {
                jail.create_file(
                    "config.toml",
                    &format!(
                        r#"
                            [auth]
                            enabled = false

                            [decode]
                            backend = "{raw}"
                        "#
                    ),
                )?;
                let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
                assert_eq!(cfg.decode.backend, expected, "{raw}");
                assert_eq!(cfg.decode.backend.as_str(), raw);
                Ok(())
            });
        }
    }

    /// An unknown backend value is a load error, not a silent default — the
    /// same `deny_unknown_fields` spirit as every other key (D2).
    #[test]
    fn decode_backend_rejects_unknown_value() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [decode]
                    backend = "vaapi"
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(matches!(err, ConfigError::Parse(_)), "got {err:?}");
            Ok(())
        });
    }

    /// A typo'd key inside `[decode]` must fail load (`deny_unknown_fields`).
    #[test]
    fn decode_section_rejects_unknown_keys() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [decode]
                    backned = "auto"
                "#,
            )?;
            assert!(FalconConfig::load(Some(Path::new("config.toml"))).is_err());
            Ok(())
        });
    }

    #[test]
    fn decode_backend_env_override_wins() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [decode]
                    backend = "cpu"
                "#,
            )?;
            jail.set_env("FALCON_DECODE__BACKEND", "nvdec");
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert_eq!(cfg.decode.backend, DecodeBackend::Nvdec);
            Ok(())
        });
    }

    #[test]
    fn missing_path_returns_friendly_error() {
        Jail::expect_with(|_| {
            let err = FalconConfig::load(Some(Path::new("/nope/does-not-exist.toml"))).unwrap_err();
            assert!(matches!(err, ConfigError::Read { .. }));
            Ok(())
        });
    }

    #[test]
    fn encryption_enabled_with_missing_key_errors_at_load() {
        Jail::expect_with(|jail| {
            // Encryption enabled, but the referenced env var is never set, so
            // the key is missing and `load` must reject the config. The var
            // name avoids the `FALCON_` prefix so figment's env provider does
            // not treat it as a config key.
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [storage.encryption]
                    enabled = true
                    [storage.encryption.key_vault]
                    source = "env"
                    var = "TEST_MASTER_KEY_ABSENT"
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(
                matches!(err, ConfigError::Validation(_)),
                "expected validation error, got {err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains("TEST_MASTER_KEY_ABSENT"),
                "message should name the missing env var, got: {msg}"
            );

            // Setting the env var to an empty value is still rejected.
            jail.set_env("TEST_MASTER_KEY_ABSENT", "");
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(
                matches!(err, ConfigError::Validation(_)),
                "empty env var must error, got {err:?}"
            );

            // A non-empty value loads cleanly.
            jail.set_env("TEST_MASTER_KEY_ABSENT", "not-empty");
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert!(cfg.storage.encryption.enabled);
            Ok(())
        });
    }

    #[test]
    fn trusted_proxies_parse_cidrs_and_bare_addresses() {
        let entries = vec![
            "127.0.0.1".to_string(),
            "10.0.0.0/8".to_string(),
            "::1".to_string(),
            "fd00::/8".to_string(),
        ];
        let nets = parse_trusted_proxies(&entries).unwrap();
        assert_eq!(nets.len(), 4);
        // A bare address is a host network: /32 for IPv4, /128 for IPv6.
        assert_eq!(nets[0].prefix_len(), 32);
        assert_eq!(nets[2].prefix_len(), 128);
        assert!(nets[1].contains(&"10.1.2.3".parse::<std::net::IpAddr>().unwrap()));
    }

    #[test]
    fn unparseable_trusted_proxy_entry_is_a_startup_validation_error() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [server]
                    trusted_proxies = ["127.0.0.1/32", "not-a-cidr"]
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(
                matches!(err, ConfigError::Validation(_)),
                "expected validation error, got {err:?}"
            );
            assert!(
                err.to_string().contains("not-a-cidr"),
                "error must name the offending entry, got: {err}"
            );
            Ok(())
        });
    }

    #[test]
    fn allowed_hosts_load_from_toml_and_from_the_env_list_form() {
        assert!(ServerConfig::default().allowed_hosts.is_empty());
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [server]
                    allowed_hosts = ["nvr.example.com"]
                "#,
            )?;
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert_eq!(cfg.server.allowed_hosts, ["nvr.example.com"]);
            // The form deploy/compose.yaml sets: figment parses the bracketed
            // value as a list of strings, and the variable wins over the file.
            jail.set_env("FALCON_SERVER__ALLOWED_HOSTS", r#"["falcon"]"#);
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert_eq!(cfg.server.allowed_hosts, ["falcon"]);
            jail.set_env(
                "FALCON_SERVER__ALLOWED_HOSTS",
                r#"["falcon", "falcon-cuda"]"#,
            );
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert_eq!(cfg.server.allowed_hosts, ["falcon", "falcon-cuda"]);
            Ok(())
        });
    }

    #[test]
    fn allows_host_takes_ip_literals_localhost_names_and_listed_entries() {
        let server = ServerConfig {
            allowed_hosts: vec!["nvr.example.com".to_string()],
            ..ServerConfig::default()
        };
        for host in [
            "127.0.0.1",
            "::1",
            "localhost",
            "LocalHost",
            "a.localhost",
            "localhost.",
            "nvr.example.com",
            "NVR.Example.com",
            "nvr.example.com.",
        ] {
            assert!(server.allows_host(host), "{host:?} must be allowed");
        }
        for host in [
            ".localhost",
            "notlocalhost",
            "localhost.example",
            "sub.nvr.example.com",
            "nvr.example.com..",
            ".",
            "",
            // Not the host part of an authority.
            "localhost:3000",
            "[::1]",
            // `*.localhost` names are bare hostnames too.
            "..localhost",
            "x@y.localhost",
            "a/b.localhost",
        ] {
            assert!(!server.allows_host(host), "{host:?} must be refused");
        }
    }

    proptest::proptest! {
        /// An entry matches every ASCII case variant of itself, with or
        /// without one trailing `.`.
        #[test]
        fn allows_host_accepts_every_case_variant_of_an_entry(
            entry in "[a-z][a-z0-9-]{0,10}(\\.[a-z][a-z0-9-]{0,10}){0,3}",
            upper in proptest::collection::vec(proptest::bool::ANY, 48),
            trailing_dot in proptest::bool::ANY,
        ) {
            let server = ServerConfig {
                allowed_hosts: vec![entry.clone()],
                ..ServerConfig::default()
            };
            let mut variant: String = entry
                .chars()
                .zip(upper.iter().cycle())
                .map(|(c, &up)| if up { c.to_ascii_uppercase() } else { c })
                .collect();
            if trailing_dot {
                variant.push('.');
            }
            proptest::prop_assert!(server.allows_host(&variant), "{} vs {}", variant, entry);
        }
    }

    /// A hostname `server.bind` is the `Host` the server's own healthcheck
    /// and fallback URLs send, so it must be listed; IP and `localhost`
    /// binds need nothing.
    #[test]
    fn a_hostname_bind_must_be_listed_in_allowed_hosts() {
        let load = |bind: &str, allowed_hosts: &str, env: Option<&str>| {
            let mut result = None;
            Jail::expect_with(|jail| {
                jail.create_file(
                    "config.toml",
                    &format!(
                        "[auth]\nenabled = false\n\n\
                         [server]\nbind = \"{bind}\"\nallowed_hosts = {allowed_hosts}\n"
                    ),
                )?;
                if let Some(env) = env {
                    jail.set_env("FALCON_SERVER__ALLOWED_HOSTS", env);
                }
                result = Some(FalconConfig::load(Some(Path::new("config.toml"))).map(|_| ()));
                Ok(())
            });
            result.unwrap()
        };
        let err = load("falcon.internal:3000", "[]", None).unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(_)),
            "expected validation error, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("server.bind") && msg.contains("server.allowed_hosts"),
            "error must name both keys, got: {msg}"
        );
        // The fully qualified form of the name is the same host.
        assert!(load("falcon.internal.:3000", "[]", None).is_err());
        assert!(load("falcon.internal:3000", r#"["Falcon.Internal"]"#, None).is_ok());
        assert!(load("falcon.internal:3000", "[]", Some(r#"["falcon.internal"]"#)).is_ok());
        for bind in [
            "127.0.0.1:3000",
            "0.0.0.0:3000",
            "[::1]:3000",
            "localhost:3000",
            "cam.localhost:3000",
        ] {
            assert!(load(bind, "[]", None).is_ok(), "bind {bind}");
        }
    }

    #[test]
    fn an_allowed_hosts_entry_that_is_not_a_bare_hostname_fails_load() {
        for entry in [
            "nvr.example.com:443",
            "https://nvr.example.com",
            "*.example.com",
            "nvr.example.com/ui",
            "",
            ".example.com",
            "nvr.example.com.",
            ".",
            "a..b",
            "café.example",
            "10.0.0.300",
            "nvr.123",
            "192.168.1.10",
        ] {
            Jail::expect_with(|jail| {
                jail.create_file(
                    "config.toml",
                    &format!(
                        "[auth]\nenabled = false\n\n\
                         [server]\nallowed_hosts = [\"ok.example.com\", \"{entry}\"]\n"
                    ),
                )?;
                let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
                assert!(
                    matches!(err, ConfigError::Validation(_)),
                    "{entry:?}: expected validation error, got {err:?}"
                );
                let msg = err.to_string();
                assert!(
                    msg.contains("server.allowed_hosts") && msg.contains(&format!("`{entry}`")),
                    "{entry:?}: error must name the key and the entry, got: {msg}"
                );
                Ok(())
            });
        }
    }

    #[test]
    fn auth_enabled_without_issuer_errors_at_load() {
        Jail::expect_with(|jail| {
            // `auth.enabled` defaults to true with no issuer/audience; a
            // from-defaults start must fail at load with an actionable message.
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = true
                    audience = "falcon"
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(
                matches!(err, ConfigError::Validation(_)),
                "expected validation error, got {err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains(
                    "auth.enabled = true requires auth.issuer and auth.audience to be set; \
                     set both, or set auth.enabled = false (with the dev-noauth feature) to \
                     skip JWT verification"
                ),
                "auth error must name both keys and the escape hatch, got: {msg}"
            );
            Ok(())
        });
    }
}
