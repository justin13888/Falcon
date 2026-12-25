//! Layered configuration loading.
//!
//! Sources, in increasing precedence:
//! 1. Built-in defaults (this file).
//! 2. The TOML file at `--config <path>` (or `FALCON_CONFIG` env var).
//! 3. Environment variables with the `FALCON_` prefix, using `__` to
//!    separate nested keys, e.g. `FALCON_SERVER__BIND=0.0.0.0:3001`.
//!
//! Layers merge key by key, except a tagged enum (`storage.primary`'s
//! `kind`, the key vault's `source`): a layer naming a different variant
//! replaces the lower layers' value wholesale.
//!
//! Everything in this file is `serde::Deserialize` + `validator::Validate`
//! so a single `cargo run -- config validate` catches bad configurations
//! before any service starts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use figment::providers::{Env, Format, Serialized, Toml};
use figment::{Figment, Provider};
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use url::Url;
use validator::{Validate, ValidationError, ValidationErrors};

use crate::error::ConfigError;
use crate::ids::CameraId;
use crate::recording::{RecordingSettings, validate_recording_settings};

mod cluster;
mod descriptions;
mod search;
mod settings;

pub use cluster::ClusterConfig;
pub use descriptions::DescriptionConfig;
pub use search::SearchConfig;
pub use settings::{CameraIdentity, CameraSettings, RuntimeSettings};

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
fn moved_section(data: &FigmentData) -> Option<&'static str> {
    MOVED_TO_DATABASE
        .iter()
        .copied()
        .find(|key| data.values().any(|dict| dict.contains_key(*key)))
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

    fn check(&self) -> Result<(), ConfigError> {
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

/// Config keys holding an internally tagged enum, with their tag field.
///
/// Figment merges dictionaries key by key, so a layer that switches such a
/// key to another variant would inherit the lower layers' fields for the old
/// variant, which `deny_unknown_fields` refuses (issue #101). Lists such as
/// `storage.fallbacks` are replaced whole by figment and need no entry.
const TAGGED_ENUM_KEYS: &[(&str, &str)] = &[
    ("storage.primary", "kind"),
    ("storage.encryption.key_vault", "source"),
];

/// For each layer, lowest precedence first, the tagged-enum keys it must
/// drop: those a higher layer switches to a different variant. A layer that
/// names no tag, or the same tag, still merges key by key, so
/// `FALCON_STORAGE__PRIMARY__ROOT` alone overrides the default root.
fn stale_tagged_keys<const N: usize>(layers: &[Option<FigmentData>; N]) -> [Vec<&'static str>; N] {
    let mut stale: [Vec<&'static str>; N] = std::array::from_fn(|_| Vec::new());
    for &(key, tag) in TAGGED_ENUM_KEYS {
        let mut current: Option<&str> = None;
        for (index, layer) in layers.iter().enumerate() {
            let Some(found) = layer.as_ref().and_then(|data| tag_in(data, key, tag)) else {
                continue;
            };
            if current.is_some_and(|current| current != found) {
                for lower in &mut stale[..index] {
                    if !lower.contains(&key) {
                        lower.push(key);
                    }
                }
            }
            current = Some(found);
        }
    }
    stale
}

/// One provider's data: a dictionary per profile.
type FigmentData = figment::value::Map<figment::Profile, figment::value::Dict>;

/// The string tag a layer sets at `key.tag`, in any profile.
fn tag_in<'a>(data: &'a FigmentData, key: &str, tag: &str) -> Option<&'a str> {
    data.values().find_map(|dict| {
        let mut segments = key.split('.');
        let mut value = dict.get(segments.next()?)?;
        for segment in segments {
            value = value.as_dict()?.get(segment)?;
        }
        value.as_dict()?.get(tag)?.as_str()
    })
}

/// A provider with some dotted keys removed from its data, so a higher
/// layer's variant replaces them wholesale instead of merging into them.
/// Metadata passes through, so errors still name the original source.
struct Pruned<P> {
    inner: P,
    keys: Vec<&'static str>,
}

impl<P> Pruned<P> {
    fn new(inner: P, keys: Vec<&'static str>) -> Self {
        Self { inner, keys }
    }
}

impl<P: Provider> Provider for Pruned<P> {
    fn metadata(&self) -> figment::Metadata {
        self.inner.metadata()
    }

    fn data(&self) -> Result<FigmentData, figment::Error> {
        let mut data = self.inner.data()?;
        for dict in data.values_mut() {
            for key in &self.keys {
                remove_dotted(dict, key);
            }
        }
        Ok(data)
    }

    fn profile(&self) -> Option<figment::Profile> {
        self.inner.profile()
    }
}

/// Remove the dotted `key` from `dict`, if every parent along it is a
/// dictionary.
fn remove_dotted(dict: &mut figment::value::Dict, key: &str) {
    match key.split_once('.') {
        None => {
            dict.remove(key);
        }
        Some((head, rest)) => {
            if let Some(figment::value::Value::Dict(_, child)) = dict.get_mut(head) {
                remove_dotted(child, rest);
            }
        }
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

impl DatabaseConfig {
    /// The SQLite file `url` names, or `None` for an in-memory database or
    /// PostgreSQL.
    #[must_use]
    pub fn sqlite_path(&self) -> Option<PathBuf> {
        sqlite_path(&self.url)
    }
}

fn sqlite_path(url: &str) -> Option<PathBuf> {
    let rest = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("sqlite:"))?;
    let path = rest.split('?').next().unwrap_or_default();
    (!path.is_empty() && path != ":memory:").then(|| PathBuf::from(path))
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
#[validate(schema(function = "validate_server_config"))]
pub struct ServerConfig {
    /// `host:port` to bind the HTTP/GraphQL/HLS server.
    #[validate(length(min = 3))]
    pub bind: String,
    /// `host:port` of the operations listener (adr/0076): `/metrics`, served
    /// nowhere else, and the `/livez`, `/readyz` and `/startupz` probes. It
    /// binds before anything else is wired, so a startup probe can watch a
    /// slow boot. Unauthenticated by design: scope it with network policy.
    #[validate(length(min = 3))]
    pub ops_bind: String,
    /// Origin (`https://…`) used when materializing absolute URLs (HLS
    /// playlist `liveStream` query, share links). Falls back to the bind
    /// address if unset.
    pub public_origin: Option<Url>,
    /// Comma-separated CORS origins; empty means same-origin only.
    pub cors_allow_origins: Vec<Url>,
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
}

/// The ops listener is separate by definition (adr/0076): naming the main
/// bind again would only fail later, at bind time, with "address in use".
/// Port `0` asks the OS for a fresh port on each bind, so it never collides.
fn validate_server_config(cfg: &ServerConfig) -> Result<(), ValidationError> {
    let ephemeral = cfg
        .bind
        .rsplit_once(':')
        .is_some_and(|(_, port)| port == "0");
    if cfg.ops_bind == cfg.bind && !ephemeral {
        return Err(ValidationError::new("ops_bind").with_message(
            format!(
                "server.ops_bind must differ from server.bind (`{}`): /metrics and the \
                 probes are served on their own listener",
                cfg.bind
            )
            .into(),
        ));
    }
    Ok(())
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:3000".to_string(),
            ops_bind: "0.0.0.0:9464".to_string(),
            public_origin: None,
            cors_allow_origins: Vec::new(),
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

/// Bounds on `storage.chunk_duration`: a chunk must hold at least one 2 s
/// fragment, and at most five minutes. A seal through a backend that cannot
/// stream (a redundant stack) holds the chunk in memory, about
/// 300 MB for an 8 Mbps main stream at the cap, and the spool holds that
/// much footage per camera that no backend has yet.
fn validate_chunk_duration(duration: &Duration) -> Result<(), ValidationError> {
    if (Duration::from_secs(2)..=Duration::from_secs(300)).contains(duration) {
        Ok(())
    } else {
        Err(ValidationError::new("chunk_duration")
            .with_message("storage.chunk_duration must be between 2s and 5m".into()))
    }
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
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            log_filter: "info,falcon=debug".to_string(),
            log_json: false,
            otlp_endpoint: None,
            service_name: "falcon".to_string(),
            trace_sample_ratio: 1.0,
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
    /// Off-site stores that get a copy of everything stored, through an
    /// outbox in the database that retries until each has it (adr/0063). One
    /// that is down never blocks recording; one added later is sent the
    /// footage already recorded.
    pub replicas: Vec<StorageBackendConfig>,
    /// Scheduled database snapshots, which follow the footage to `replicas`.
    #[validate(nested)]
    pub snapshots: SnapshotConfig,
    /// Maximum wall-clock budget for the primary→fallback chain before a
    /// segment write is declared failed. Matches the README's "10 s tolerance"
    /// promise.
    #[serde(with = "humantime_serde_compat")]
    pub fallback_budget: Duration,
    /// At-rest encryption settings. Disabled by default; recommended for prod.
    #[validate(nested)]
    pub encryption: EncryptionConfig,
    /// Media length of one chunk, the object footage is stored as (adr/0008):
    /// about thirty 2 s fragments at the default 60 s. Longer chunks mean
    /// fewer objects and uploads; shorter ones mean less footage held only in
    /// the spool. Between 2 s and 5 min.
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_chunk_duration"))]
    pub chunk_duration: Duration,
    /// Local directory where a camera's open chunk accumulates before it is
    /// sealed and uploaded. It holds at most one chunk per camera and is
    /// reconciled at boot after a crash. Entries live in its `open-chunks`
    /// subdirectory, the only part boot recovery lists and prunes; a
    /// `spool_dir` overlapping a filesystem storage root, or holding the
    /// database or key file, is refused at load. Unused with the `memory`
    /// backend, which spools in memory.
    pub spool_dir: PathBuf,
    /// The least free space eviction keeps on the primary backend's disk
    /// (`disk_evict_enabled`), however little the cameras write; usually
    /// `evict_horizon` asks for more. It never affects `/readyz` (adr/0076).
    /// Ignored unless the primary is a filesystem. Default 1 GiB.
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
    /// Disk eviction (adr/0066): when the primary's disk has less free space
    /// than `evict_horizon` of recording, or than `disk_min_free_bytes`,
    /// delete the oldest footage, event footage last and none under a
    /// retention hold, whatever the cameras' recording settings. Loud:
    /// degrades the `storage:disk` health component, publishes
    /// `footage_evicted` and counts every chunk. An NVR that stops recording
    /// is worse than one trimming its oldest footage; off, the disk goes on
    /// filling to its end.
    pub disk_evict_enabled: bool,
    /// How long recording must be able to go on, at the rate the cameras
    /// write now, in the space eviction keeps free; never more than half of
    /// what footage can use. `0s` leaves disks to `disk_min_free_bytes`.
    /// Default 1 h.
    #[serde(with = "humantime_serde_compat")]
    pub evict_horizon: Duration,
    /// How far past the point it starts at eviction goes on, so it does not
    /// start again at once; at most a tenth of `store_quota_bytes`. Default
    /// 512 MiB.
    pub disk_evict_hysteresis_bytes: u64,
    /// The most footage, in bytes, all cameras together may keep in the
    /// store: for object storage, which reports no free space. Eviction
    /// treats what is left of it as free space and keeps `evict_horizon` of
    /// that, with or without `disk_evict_enabled`. 0, the default, is no
    /// quota.
    pub store_quota_bytes: u64,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            primary: StorageBackendConfig::Filesystem {
                root: PathBuf::from("data/segments"),
            },
            fallbacks: Vec::new(),
            replicas: Vec::new(),
            snapshots: SnapshotConfig::default(),
            fallback_budget: Duration::from_secs(10),
            encryption: EncryptionConfig::default(),
            chunk_duration: Duration::from_secs(60),
            spool_dir: PathBuf::from("data/spool"),
            disk_min_free_bytes: 1_073_741_824,
            fsync_on_write: true,
            orphan_sweep_enabled: true,
            orphan_grace: Duration::from_secs(3600),
            orphan_sweep_interval: Duration::from_secs(21_600),
            orphan_max_delete_per_sweep: 100,
            disk_evict_enabled: true,
            evict_horizon: Duration::from_secs(3600),
            disk_evict_hysteresis_bytes: 536_870_912,
            store_quota_bytes: 0,
        }
    }
}

/// Scheduled snapshots of a SQLite database (adr/0063), sealed under the
/// master key (`storage.encryption.key_vault`, read even with footage
/// encryption off) and stored beside the footage, from where they replicate
/// like it. Taken only with a replica configured; PostgreSQL is backed up
/// with its own tools.
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct SnapshotConfig {
    pub enabled: bool,
    /// Time between snapshots, and so how much of the footage index losing
    /// the server can lose. Each one writes the whole database. At least a
    /// minute; default an hour.
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_snapshot_interval"))]
    pub interval: Duration,
    /// How many snapshots are kept; the oldest go first. Default 24.
    #[validate(range(min = 1))]
    pub keep: u32,
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: Duration::from_secs(3600),
            keep: 24,
        }
    }
}

fn validate_snapshot_interval(interval: &Duration) -> Result<(), ValidationError> {
    if *interval < Duration::from_secs(60) {
        return Err(ValidationError::new("snapshot_interval")
            .with_message("storage.snapshots.interval must be at least 1m".into()));
    }
    Ok(())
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
    /// Database URL; its scheme picks the backend (adr/0006): SQLite for a
    /// single node, e.g. `sqlite://data/falcon.sqlite?mode=rwc`, or
    /// PostgreSQL for HA, e.g. `postgres://falcon:secret@db/falcon`.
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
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

/// Which ONNX Runtime execution provider runs the detector
/// (adr/0012-inference-runtime-models.pkl).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionProvider {
    /// OpenVINO when the loaded runtime offers it, otherwise the CPU
    /// provider.
    #[default]
    Auto,
    /// OpenVINO only: startup fails when the runtime lacks it.
    Openvino,
    /// The default CPU provider only.
    Cpu,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct DetectionConfig {
    /// Master switch.
    pub enabled: bool,
    /// Frames per second each camera's analysis stream is sampled at
    /// (adr/0011-cpu-only-analysis.pkl). Every access unit is still decoded,
    /// because a P-frame needs its predecessors; only this many frames a
    /// second reach motion analysis and inference.
    #[validate(range(min = 0.5, max = 30.0))]
    pub analysis_fps: f32,
    /// Analysis lag, from a frame's arrival to its detections, past which a
    /// result is late. A camera whose results stay late is sampled less
    /// often until they come within half of this again (adr/0062).
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_analysis_lag_threshold"))]
    pub analysis_lag_threshold: Duration,
    /// Rate, in frames per second, late results never lower a camera's
    /// sampling below (adr/0062). At or above `analysis_fps`, the rate is
    /// never lowered.
    #[validate(range(min = 0.5, max = 30.0))]
    pub analysis_fps_floor: f32,
    /// Path to the detector ONNX model: a YOLO11n or YOLOv8n export. The
    /// default is the pinned `yolo11n` that `falcon models fetch` installs
    /// and the image bundles (adr/0055).
    pub model_path: PathBuf,
    /// Optional SHA-256 of the ONNX model (lowercase hex). Verified at startup.
    pub model_sha256: Option<String>,
    /// Square input side the detector model was exported at, in pixels.
    /// A multiple of 32, as YOLO's strides require.
    #[validate(range(min = 160, max = 1280), custom(function = "validate_input_size"))]
    pub input_size: u32,
    /// Execution provider selection (adr/0012).
    pub execution_provider: ExecutionProvider,
    /// OpenVINO `device_type` when OpenVINO runs: `CPU`, `GPU` (the Intel
    /// iGPU) or `AUTO`, which lets OpenVINO choose.
    #[validate(length(min = 1))]
    pub openvino_device: String,
    /// Cores the inference pool may use. `0` means every core but one, so
    /// the async runtime keeps headroom for recording and HTTP (adr/0011).
    #[validate(range(max = 256))]
    pub inference_threads: u32,
    /// Most regions, across cameras, run as one inference batch.
    #[validate(range(min = 1, max = 32))]
    pub max_batch: u32,
    /// Most regions, around tracked objects and motion, one analysed frame
    /// submits to inference; more are merged until this many remain
    /// (adr/0059).
    #[validate(range(min = 1, max = 16))]
    pub max_regions_per_frame: u32,
    /// Rows a frame is averaged down to before motion is looked for, as
    /// near as an integer factor comes (adr/0058). More finds smaller
    /// objects and lets more noise through.
    #[validate(range(min = 50, max = 720))]
    pub motion_frame_height: u32,
    /// Ask for a larger luma change in a contrasty scene, up to twice the
    /// camera's `motion_luma_threshold`, and ignore change beyond the
    /// scene's light and dark extremes (adr/0058).
    pub motion_contrast_normalization: bool,
    /// How long the motion background is learnt, with no motion reported,
    /// when analysis starts and after every lighting change (adr/0058).
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_motion_calibration"))]
    pub motion_calibration: Duration,
    /// Share of the unmasked frame that must change at once for the change
    /// to be lighting rather than motion (adr/0058).
    #[validate(range(min = 0.1, max = 1.0))]
    pub motion_lightswitch_fraction: f32,
    /// How long change must stay in place to become background and stop
    /// triggering inference (adr/0058).
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_motion_static_time"))]
    pub motion_static_time: Duration,
    /// Consecutive analysed frames with motion before the first is
    /// inferred (adr/0058).
    #[validate(range(min = 1, max = 30))]
    pub motion_min_frames: u32,
    /// Median confidence, over its latest frames, a tracked object needs to
    /// be reported (adr/0059).
    #[validate(range(min = 0.0, max = 1.0))]
    pub confidence_threshold: f32,
    /// Debounce per (camera, label) so a still scene of the same person
    /// doesn't flood subscribers.
    #[serde(with = "humantime_serde_compat")]
    pub event_debounce: Duration,
    /// How long a camera's review item stays open with none of its objects
    /// seen before it closes (adr/0038). Objects seen within it join the
    /// same item. At least one second, the granularity at which an open
    /// item is checked for having gone quiet.
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_review_gap"))]
    pub review_gap: Duration,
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
            analysis_fps: 5.0,
            analysis_lag_threshold: Duration::from_secs(1),
            analysis_fps_floor: 1.0,
            model_path: PathBuf::from("models/yolo11n.onnx"),
            model_sha256: None,
            input_size: 320,
            execution_provider: ExecutionProvider::Auto,
            openvino_device: "AUTO".to_string(),
            inference_threads: 0,
            max_batch: 4,
            max_regions_per_frame: 3,
            motion_frame_height: 100,
            motion_contrast_normalization: true,
            motion_calibration: Duration::from_secs(1),
            motion_lightswitch_fraction: 0.6,
            motion_static_time: Duration::from_secs(10),
            motion_min_frames: 2,
            confidence_threshold: 0.45,
            event_debounce: Duration::from_secs(10),
            review_gap: Duration::from_secs(30),
            decode_failure_threshold: 10,
            write_retry_capacity: 512,
            write_retry_max_age: Duration::from_secs(300),
        }
    }
}

impl DetectionConfig {
    /// The inference pool's core count: `inference_threads`, or every core
    /// but one (at least one) when it is `0` (adr/0011).
    #[must_use]
    pub fn resolved_inference_threads(&self, available_cores: usize) -> usize {
        match self.inference_threads {
            0 => available_cores.saturating_sub(1).max(1),
            n => n as usize,
        }
    }
}

/// Lower bound on `detection.review_gap`: a gap shorter than the
/// one-second review tick would close the open item on every analysed frame,
/// one review item per frame instead of per activity (adr/0038).
fn validate_review_gap(gap: &Duration) -> Result<(), ValidationError> {
    if *gap >= Duration::from_secs(1) {
        Ok(())
    } else {
        Err(ValidationError::new("review_gap")
            .with_message("detection.review_gap must be at least 1s".into()))
    }
}

/// Bounds on `detection.analysis_lag_threshold`: under a tenth of a second
/// a healthy pool reads as late, and past ten seconds a camera is all but
/// unwatched before anything is done about it (adr/0062).
fn validate_analysis_lag_threshold(lag: &Duration) -> Result<(), ValidationError> {
    if (Duration::from_millis(100)..=Duration::from_secs(10)).contains(lag) {
        Ok(())
    } else {
        Err(ValidationError::new("analysis_lag_threshold")
            .with_message("detection.analysis_lag_threshold must be between 100ms and 10s".into()))
    }
}

/// Upper bound on `detection.motion_calibration`: a camera sees no motion
/// for this long after every lighting change (adr/0058).
fn validate_motion_calibration(time: &Duration) -> Result<(), ValidationError> {
    if *time <= Duration::from_secs(60) {
        Ok(())
    } else {
        Err(ValidationError::new("motion_calibration")
            .with_message("detection.motion_calibration must be at most 60s".into()))
    }
}

/// Bounds on `detection.motion_static_time`: below a second a person who
/// pauses becomes background, and without an end a change that stays, like
/// a moved chair, would be inferred for good (adr/0058).
fn validate_motion_static_time(time: &Duration) -> Result<(), ValidationError> {
    if (Duration::from_secs(1)..=Duration::from_secs(3600)).contains(time) {
        Ok(())
    } else {
        Err(ValidationError::new("motion_static_time")
            .with_message("detection.motion_static_time must be between 1s and 1h".into()))
    }
}

fn validate_input_size(size: u32) -> Result<(), ValidationError> {
    if size.is_multiple_of(32) {
        Ok(())
    } else {
        Err(ValidationError::new("detection_input_size")
            .with_message("detection.input_size must be a multiple of 32".into()))
    }
}

/// Biometric data of people who never enrolled is kept for days, not years.
fn validate_memory_retention(time: &Duration) -> Result<(), ValidationError> {
    let hour = Duration::from_secs(60 * 60);
    if (hour..=24 * 90 * hour).contains(time) {
        Ok(())
    } else {
        Err(ValidationError::new("memory_retention")
            .with_message("face.memory_retention must be 1 hour to 90 days".into()))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct FaceConfig {
    pub enabled: bool,
    /// Path to the face detector ONNX: SCRFD or RetinaFace, told apart by
    /// the model's output heads. The default is the pinned `scrfd-500m`,
    /// which the image does not ship (adr/0055).
    pub detector_model_path: PathBuf,
    pub detector_model_sha256: Option<String>,
    /// Path to the face embedding ONNX: a 512-d ArcFace. The default is the
    /// pinned `arcface-mbf`, which the image does not ship (adr/0055).
    pub embedder_model_path: PathBuf,
    pub embedder_model_sha256: Option<String>,
    /// Least cosine similarity to an enrolled person that can name them.
    #[validate(range(min = 0.0, max = 1.0))]
    pub match_threshold: f32,
    /// How much more alike to that person than to the next-best one a face
    /// must be to be named (adr/0074).
    #[validate(range(min = 0.0, max = 1.0))]
    pub match_margin: f32,
    /// Below this similarity to everyone enrolled a face is unknown; from
    /// here up to `match_threshold` it cannot be told (adr/0074). A value
    /// above `match_threshold` counts as that threshold.
    #[validate(range(min = 0.0, max = 1.0))]
    pub unknown_threshold: f32,
    /// Usable frames of a person that must agree before they are known or
    /// unknown (adr/0074).
    #[validate(range(min = 1, max = 20))]
    pub match_frames: u32,
    /// Shorter side, in pixels of the analysed frame, below which a face is
    /// seen but not recognised by.
    #[validate(range(min = 0, max = 1000))]
    pub min_face_size: u32,
    /// Sharpness below which a face is seen but not recognised by: the
    /// variance of the Laplacian of its aligned crop.
    #[validate(range(min = 0.0))]
    pub min_sharpness: f32,
    /// Detection confidence below which a face is seen but not recognised
    /// by. `detector_confidence` is what it takes to be seen.
    #[validate(range(min = 0.0, max = 1.0))]
    pub recognition_confidence: f32,
    /// Keep the best view of people who were not recognised, sealed, so that
    /// an administrator can enroll them from it (adr/0074).
    pub memory_enabled: bool,
    /// How long such a face is kept.
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_memory_retention"))]
    pub memory_retention: Duration,
    /// How many are kept, the newest first.
    #[validate(range(min = 1, max = 1000))]
    pub memory_max_faces: u32,
    /// Minimum face detection confidence.
    #[validate(range(min = 0.0, max = 1.0))]
    pub detector_confidence: f32,
}

impl Default for FaceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            detector_model_path: PathBuf::from("models/scrfd-500m.onnx"),
            detector_model_sha256: None,
            embedder_model_path: PathBuf::from("models/arcface-mbf.onnx"),
            embedder_model_sha256: None,
            match_threshold: 0.55,
            match_margin: 0.1,
            unknown_threshold: 0.3,
            match_frames: 3,
            min_face_size: 40,
            min_sharpness: 30.0,
            recognition_confidence: 0.65,
            memory_enabled: false,
            memory_retention: Duration::from_secs(7 * 24 * 60 * 60),
            memory_max_faces: 500,
            detector_confidence: 0.5,
        }
    }
}

/// `[plates]`: licence plates read on tracked vehicles (adr/0080). Off by
/// default, and with `enabled = false` no model is loaded and no plate is
/// ever stored. It needs object detection, which finds the vehicles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct PlateConfig {
    pub enabled: bool,
    /// Path to the ONNX model that finds the plate on a vehicle. The default
    /// is the pinned `plate-detector`, which the image does not ship.
    pub detector_model_path: PathBuf,
    pub detector_model_sha256: Option<String>,
    /// Path to the ONNX model that reads it. The default is the pinned
    /// `plate-reader`, which the image does not ship.
    pub reader_model_path: PathBuf,
    pub reader_model_sha256: Option<String>,
    /// How sure the reader must be of every character for a read to count.
    #[validate(range(min = 0.0, max = 1.0))]
    pub min_confidence: f32,
    /// Reads of a vehicle that must agree, and be most of those that
    /// counted, before its plate is stored.
    #[validate(range(min = 1, max = 20))]
    pub match_frames: u32,
}

impl Default for PlateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            detector_model_path: PathBuf::from("models/plate-detector.onnx"),
            detector_model_sha256: None,
            reader_model_path: PathBuf::from("models/plate-reader.onnx"),
            reader_model_sha256: None,
            min_confidence: 0.9,
            match_frames: 3,
        }
    }
}

/// `[audio]` — sound-event classification ([cv/audio](../../docs/cv/audio.md),
/// [configuration](../../docs/configuration.md)). The whole subsystem is
/// **off by default** (cv/audio.md D7): with `enabled = false` nothing is
/// demuxed, no model is loaded, and every other key in this section is inert.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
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
    /// Most 0.96 s analysis windows, across cameras, run as one YAMNet
    /// batch. The default is one camera's 4.8 s buffer.
    #[validate(range(min = 1, max = 64))]
    pub max_batch: u32,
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
            max_batch: 9,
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
    /// every presented credential is the synthetic admin. A build without
    /// the feature refuses to start.
    pub enabled: bool,
    /// How long a login session lives from sign-in; it is not extended by
    /// use (adr/0039). Default 30 days.
    #[serde(with = "humantime_serde_compat")]
    pub session_ttl: Duration,
    /// Failed sign-ins within `login_window` that lock a username or a
    /// client address out until the window passes. Default 5.
    #[validate(range(min = 1))]
    pub login_max_failures: u32,
    /// The window failed sign-ins are counted over. Default 15 minutes.
    #[serde(with = "humantime_serde_compat")]
    pub login_window: Duration,
    /// OIDC issuer URL (the one used in the `iss` claim and for discovery).
    /// OIDC is optional: unset, only local accounts sign in. Set together
    /// with `audience`.
    pub issuer: Option<Url>,
    /// Expected `aud` claim. Set together with `issuer`.
    pub audience: Option<String>,
    /// The token claim whose values name the Falcon role an OIDC account
    /// holds (`viewer`, `operator` or `admin`; the highest wins). When the
    /// claim names none, the account keeps the role it has. Default
    /// `"roles"`.
    pub roles_claim: String,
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
    /// client (`deploy/dev/dex.yaml`).
    pub browser_client_id: Option<String>,
}

impl AuthConfig {
    /// Whether OIDC sign-in is configured.
    #[must_use]
    pub fn oidc_enabled(&self) -> bool {
        self.issuer.is_some()
    }

    /// The load-time auth rules; `Some(message)` names the first broken one.
    /// `issuer` and `audience` are set together, and the session and login
    /// windows are non-zero.
    #[must_use]
    pub fn load_time_violation(&self) -> Option<&'static str> {
        if self.issuer.is_some() != self.audience.is_some() {
            return Some(
                "auth.issuer and auth.audience enable OIDC together: set both, or neither \
                 for local accounts only",
            );
        }
        if self.session_ttl.is_zero() || self.login_window.is_zero() {
            return Some("auth.session_ttl and auth.login_window must be non-zero durations");
        }
        None
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            session_ttl: Duration::from_secs(30 * 24 * 60 * 60),
            login_max_failures: 5,
            login_window: Duration::from_secs(15 * 60),
            issuer: None,
            audience: None,
            roles_claim: "roles".to_string(),
            jwks_cache_ttl: Duration::from_secs(600),
            clock_skew: Duration::from_secs(30),
            browser_client_id: Some("falcon-web".to_string()),
        }
    }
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
    /// The camera's low-resolution substream, analysed instead of the
    /// recorded `url` (adr/0011-cpu-only-analysis.pkl): motion and object
    /// detection decode it continuously, so it should be H.264 at about
    /// 640x360. Same scheme rules and credentials as `url`. Absent, analysis
    /// falls back to the main stream's keyframes only: one frame per GOP,
    /// each decoded at full resolution.
    #[serde(default)]
    pub substream_url: Option<Url>,
    /// Optional basic/digest credentials, sealed in the database
    /// (adr/0046).
    pub username: Option<String>,
    /// Import only: `falcon config import` reads the password from the env
    /// var named here and seals it, so it never sits in a file. A camera
    /// read from the database never carries one.
    pub password_env: Option<String>,
    /// The camera's password, unsealed from the database (adr/0046). Held
    /// in memory only: it is never serialized, and its `Debug` is redacted.
    #[serde(skip)]
    pub password: Option<CameraPassword>,
    /// Optional ONVIF device-service endpoint for this camera
    /// (conventionally `http://<host>/onvif/device_service`), consumed by
    /// the pull-point event subscription (`onvif_events`, [stream/onvif]).
    /// **ONVIF is opt-in per camera**: absent means Falcon never speaks
    /// ONVIF to it. ONVIF requests authenticate with the same `username`/`password_env`
    /// pair as RTSP (stream/onvif.md D3).
    #[serde(default)]
    pub onvif_url: Option<Url>,
    /// Subscribe to the camera's ONVIF pull-point event stream and feed its
    /// motion notifications into recording ([stream/recording] "ONVIF
    /// -triggered force-open"). Requires `onvif_url`: capability is declared,
    /// never guessed from the RTSP host ([stream/onvif] D7).
    ///
    /// When the recording settings use `motion` mode the device's motion
    /// reinforces Falcon's own visual gate and takes over if that analysis
    /// turns out to be impossible for the camera's codec; otherwise it
    /// becomes the gate outright.
    #[serde(default)]
    pub onvif_events: bool,
    /// What tells the analysis pipeline where and when to look
    /// (adr/0035): Falcon's own Y-plane motion (`luma`, the default), the
    /// camera's ONVIF motion events (`onvif`), or either (`both`). `onvif`
    /// and `both` require `onvif_events`.
    #[serde(default)]
    pub motion_source: MotionSource,
    /// Seconds analysis continues after the device reports motion ended, so
    /// a subject that pauses is not lost between two alarms. Used by
    /// `motion_source = "onvif"` and `"both"`.
    #[serde(default = "default_onvif_motion_hold_seconds")]
    #[validate(range(min = 0.0, max = 3600.0))]
    pub onvif_motion_hold_seconds: f64,
    /// Seconds after which a device alarm that never reported motion ended
    /// is treated as over (ZoneMinder's `max_alarm_duration`); `0` never
    /// expires one. Only a fresh motion-start edge re-arms an expired
    /// alarm. Used by `motion_source = "onvif"` and `"both"`.
    #[serde(default = "default_onvif_max_alarm_seconds")]
    #[validate(range(min = 0.0, max = 86400.0))]
    pub onvif_max_alarm_seconds: f64,
    /// Preferred RTP transport.
    #[serde(default)]
    pub transport: RtspTransport,
    /// Target segment duration in seconds. Real segment length is rounded to
    /// the nearest keyframe boundary. Absent: 2 (adr/0046's defaults, the
    /// same an API-added camera gets).
    #[serde(default = "default_segment_duration_seconds")]
    #[validate(range(min = 1.0, max = 60.0))]
    pub segment_duration_seconds: f32,
    /// Serve this camera's live streams as Low-Latency HLS
    /// ([stream/hls] "Live"). On by default: `mise run e2e:live` holds it to
    /// two seconds from camera to screen in a real browser (adr/0068). Off
    /// serves plain HLS, several seconds behind; what is recorded is the
    /// same either way.
    #[serde(default = "default_llhls")]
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
    /// Recording mode, schedule and retention tiers (adr/0044). The recorder
    /// writes every frame; retention keeps what these settings say. A
    /// motion gate marking chunks runs whenever the mode, or any schedule
    /// window's mode, is `motion`.
    #[serde(default)]
    pub recording: RecordingSettings,
    /// Fraction of the analysis pixels that must change before the gate
    /// fires ([stream/recording] `LumaDeltaGate`). Per-zone overrides arrive
    /// with motion zones; today this is the whole-frame sensitivity.
    #[serde(default = "default_motion_sensitivity")]
    #[validate(range(exclusive_min = 0.0, max = 1.0))]
    pub motion_sensitivity: f32,
    /// Per-pixel absolute luma delta (of 0..255) counted as changed; below
    /// it is sensor noise ([stream/recording] `LumaDeltaGate`, and the
    /// analysis pipeline's motion regions, adr/0011).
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
    /// Named polygons analysis never sees (adr/0038): their pixels are
    /// blanked in every decoded analysis frame before motion detection and
    /// inference. Recorded footage is passthrough and is not masked.
    #[serde(default)]
    pub masks: Vec<MaskConfig>,
    /// Run object/face detection on this camera? On by default.
    #[serde(default = "default_true")]
    pub detection_enabled: bool,
    /// Run face recognition on this camera? On by default.
    #[serde(default = "default_true")]
    pub face_enabled: bool,
    /// Let people talk through the camera's speaker, over its ONVIF
    /// backchannel (adr/0082)? Off by default.
    #[serde(default)]
    pub talkback_enabled: bool,
}

/// A camera password held in memory: zeroized on drop, redacted in `Debug`
/// (adr/0046). It reaches RTSP and ONVIF requests and nothing else.
#[derive(Clone, PartialEq, Eq)]
pub struct CameraPassword(zeroize::Zeroizing<String>);

impl CameraPassword {
    #[must_use]
    pub fn new(password: impl Into<String>) -> Self {
        Self(zeroize::Zeroizing::new(password.into()))
    }

    /// The password itself, for the request that authenticates with it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for CameraPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CameraPassword(<redacted>)")
    }
}

/// One named zone: a polygon in normalized `[0, 1]` frame coordinates
/// (origin top-left, resolution-independent) with an optional per-zone
/// motion sensitivity override ([stream/recording] "Per-camera polygon
/// zones", [configuration](../../docs/configuration.md)
/// `cameras.<label>.zones`), and the object filters that decide which
/// tracked objects in it make a review item an alert (adr/0038).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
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
    /// Object labels the zone counts (`person`, `car`, ...). Empty, the
    /// default, counts every label.
    #[serde(default)]
    pub objects: Vec<String>,
    /// The smallest object the zone counts, as a fraction of the frame's
    /// area in `[0.0, 1.0)`. `0`, the default, counts any size.
    #[serde(default)]
    pub min_area: f32,
    /// Seconds an object must stay in the zone before it counts, in
    /// `[0, 86400]`. `0`, the default, counts it on entry.
    #[serde(default)]
    pub loitering_seconds: f64,
}

impl ZoneConfig {
    /// Whether the zone counts objects labelled `label`.
    #[must_use]
    pub fn counts_label(&self, label: &str) -> bool {
        self.objects.is_empty() || self.objects.iter().any(|o| o == label)
    }
}

/// One named analysis mask: a polygon in normalized `[0, 1]` frame
/// coordinates whose pixels analysis never sees (adr/0038).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaskConfig {
    /// Non-empty and unique within the camera.
    pub name: String,
    /// At least 3 vertices, every coordinate in `[0.0, 1.0]`.
    pub polygon: Vec<[f64; 2]>,
}

fn default_llhls() -> bool {
    true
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

pub(crate) const fn default_segment_duration_seconds() -> f32 {
    2.0
}

const fn default_true() -> bool {
    true
}

fn default_motion_cooldown_seconds() -> f64 {
    10.0
}

fn default_onvif_motion_hold_seconds() -> f64 {
    5.0
}

fn default_onvif_max_alarm_seconds() -> f64 {
    300.0
}

/// Which motion signal drives a camera's analysis (adr/0035).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionSource {
    /// Falcon's Y-plane motion regions on every sampled frame.
    #[default]
    Luma,
    /// The camera's ONVIF motion events: the analysis stream is decoded only
    /// while the device reports motion, and inference covers the whole
    /// frame.
    Onvif,
    /// Either signal triggers inference; the stream is always decoded.
    Both,
}

impl MotionSource {
    /// Whether this source consumes the device's ONVIF motion events.
    #[must_use]
    pub fn uses_onvif(self) -> bool {
        matches!(self, Self::Onvif | Self::Both)
    }
}

fn validate_camera_config(camera: &CameraConfig) -> Result<(), ValidationError> {
    if camera.username.is_some() && camera.password_env.is_none() && camera.password.is_none() {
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
    validate_camera_masks(&camera.masks)?;
    validate_recording_settings(&camera.recording)?;
    if camera.onvif_events && camera.onvif_url.is_none() {
        return Err(ValidationError::new(
            "camera.onvif_events requires camera.onvif_url",
        ));
    }
    if camera.motion_source.uses_onvif() && !camera.onvif_events {
        return Err(ValidationError::new(
            "camera.motion_source onvif or both requires camera.onvif_events",
        ));
    }
    if let Some(onvif_url) = &camera.onvif_url
        && !matches!(onvif_url.scheme(), "http" | "https")
    {
        return Err(ValidationError::new(
            "camera.onvif_url scheme must be http or https",
        ));
    }
    if let Some(substream) = &camera.substream_url {
        match substream.scheme() {
            "rtsp" => {}
            "synthetic" => validate_synthetic_url(substream)?,
            _ => {
                return Err(ValidationError::new(
                    "camera.substream_url scheme must be rtsp or synthetic",
                ));
            }
        }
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
        validate_named_polygon(PolygonKind::Zone, &zone.name, &zone.polygon, &mut seen)?;
        let invalid = |code: &'static str, what: &str| {
            Err(ValidationError::new(code)
                .with_message(format!("zone \"{}\": {what}", zone.name).into()))
        };
        if zone.sensitivity.is_some_and(|s| !(s > 0.0 && s <= 1.0)) {
            return invalid(
                "zone_sensitivity_out_of_range",
                "sensitivity must be in (0.0, 1.0]",
            );
        }
        if zone.objects.iter().any(String::is_empty) {
            return invalid("zone_object_empty", "object labels must be non-empty");
        }
        if !(0.0..1.0).contains(&zone.min_area) {
            return invalid(
                "zone_min_area_out_of_range",
                "min_area must be in [0.0, 1.0)",
            );
        }
        if !(0.0..=MAX_LOITERING_SECONDS).contains(&zone.loitering_seconds) {
            return invalid(
                "zone_loitering_out_of_range",
                "loitering_seconds must be in [0, 86400]",
            );
        }
    }
    Ok(())
}

/// The longest loitering time a zone may ask for: one day.
const MAX_LOITERING_SECONDS: f64 = 86_400.0;

/// Load-time analysis-mask validation (adr/0038): the same polygon rules
/// zones follow, so a mask that covers no pixel at the analysis resolution
/// is an error, not a silently inert mask.
///
/// Public because the REST mask operations apply exactly this validation
/// before persisting a camera's masks.
pub fn validate_camera_masks(masks: &[MaskConfig]) -> Result<(), ValidationError> {
    let mut seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for mask in masks {
        validate_named_polygon(PolygonKind::Mask, &mask.name, &mask.polygon, &mut seen)?;
    }
    Ok(())
}

/// What a validated polygon is, which picks its error codes and wording.
#[derive(Clone, Copy)]
enum PolygonKind {
    Zone,
    Mask,
}

impl PolygonKind {
    fn noun(self) -> &'static str {
        match self {
            Self::Zone => "zone",
            Self::Mask => "mask",
        }
    }

    /// The error codes for an empty name, a duplicate name, too few
    /// vertices, an out-of-range coordinate and an empty raster, in order.
    fn codes(self) -> [&'static str; 5] {
        match self {
            Self::Zone => [
                "zone_name_empty",
                "zone_name_duplicate",
                "zone_polygon_degenerate",
                "zone_polygon_out_of_range",
                "zone_mask_empty",
            ],
            Self::Mask => [
                "mask_name_empty",
                "mask_name_duplicate",
                "mask_polygon_degenerate",
                "mask_polygon_out_of_range",
                "mask_raster_empty",
            ],
        }
    }
}

/// The rules every named polygon follows: a non-empty name unique among its
/// kind, at least three vertices, every coordinate in `[0, 1]`, and at least
/// one pixel covered at the analysis resolution.
fn validate_named_polygon<'a>(
    kind: PolygonKind,
    name: &'a str,
    polygon: &[[f64; 2]],
    seen: &mut std::collections::BTreeSet<&'a str>,
) -> Result<(), ValidationError> {
    let noun = kind.noun();
    let [empty, duplicate, degenerate, out_of_range, raster_empty] = kind.codes();
    if name.is_empty() {
        return Err(ValidationError::new(empty)
            .with_message(format!("{noun} name must be non-empty").into()));
    }
    let invalid = |code: &'static str, what: String| {
        Err(ValidationError::new(code).with_message(format!("{noun} \"{name}\": {what}").into()))
    };
    if !seen.insert(name) {
        return invalid(
            duplicate,
            format!("duplicate {noun} name within the camera"),
        );
    }
    if polygon.len() < 3 {
        return invalid(degenerate, "polygon must have at least 3 vertices".into());
    }
    if polygon.iter().flatten().any(|c| !(0.0..=1.0).contains(c)) {
        return invalid(
            out_of_range,
            "polygon coordinates must be within [0.0, 1.0]".into(),
        );
    }
    let raster = crate::zones::rasterize_polygon(
        polygon,
        crate::zones::ZONE_ANALYSIS_WIDTH,
        crate::zones::ZONE_ANALYSIS_HEIGHT,
    );
    if raster.is_empty() {
        let consequence = match kind {
            PolygonKind::Zone => "the zone could never fire",
            PolygonKind::Mask => "the mask would hide nothing",
        };
        return invalid(
            raster_empty,
            format!(
                "polygon rasterizes to an empty mask at the {}x{} analysis resolution — {consequence}",
                crate::zones::ZONE_ANALYSIS_WIDTH,
                crate::zones::ZONE_ANALYSIS_HEIGHT,
            ),
        );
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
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
            assert_eq!(cfg.server.bind, "0.0.0.0:3000");
            assert_eq!(cfg.server.ops_bind, "0.0.0.0:9464");
            assert!(cfg.storage.fallback_budget.as_secs() == 10);
            Ok(())
        });
    }

    /// The ops listener is separate (adr/0076): naming the main bind again is
    /// a load error, while two ephemeral `:0` binds are two fresh ports.
    #[test]
    fn ops_bind_must_differ_from_the_main_bind() {
        let mut server = ServerConfig {
            ops_bind: "0.0.0.0:3000".to_string(),
            ..ServerConfig::default()
        };
        let err = server.validate().unwrap_err();
        assert!(err.to_string().contains("server.ops_bind"), "{err}");
        server.ops_bind = "0.0.0.0:3001".to_string();
        assert!(server.validate().is_ok());
        server.bind = "127.0.0.1:0".to_string();
        server.ops_bind = "127.0.0.1:0".to_string();
        assert!(server.validate().is_ok());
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

    /// A camera nobody configured is served as LL-HLS (adr/0068).
    #[test]
    fn llhls_is_on_unless_a_camera_turns_it_off() {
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
                    segment_duration_seconds = 2.0
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let cfg = ConfigImport::load(Path::new("config.toml"))
                .map_err(|e| figment::Error::from(e.to_string()))?;
            let camera = &cfg.cameras["front"];
            assert!(camera.llhls, "llhls must default on");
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
            substream_url: None,
            username: None,
            password_env: None,
            password: None,
            onvif_url: None,
            onvif_events: false,
            motion_source: MotionSource::Luma,
            onvif_motion_hold_seconds: 5.0,
            onvif_max_alarm_seconds: 300.0,
            transport: RtspTransport::Tcp,
            segment_duration_seconds: 2.0,
            llhls: false,
            part_duration_seconds: 0.5,
            recording: RecordingSettings::default(),
            motion_sensitivity: 0.02,
            motion_luma_threshold: 12,
            motion_cooldown_seconds: 10.0,
            zones: Vec::new(),
            masks: Vec::new(),
            detection_enabled: false,
            face_enabled: false,
            talkback_enabled: false,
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

        let mut bad_recording = base.clone();
        bad_recording.recording.event_days = 3651;
        assert_eq!(
            validate_camera_config(&bad_recording)
                .unwrap_err()
                .code
                .as_ref(),
            "recording_days_out_of_range",
            "a camera's recording settings are validated with it"
        );

        assert!(validate_camera_config(&base).is_ok());
    }

    /// A substream follows the main URL's scheme rules: rtsp, or synthetic
    /// with only the known parameters.
    #[test]
    fn substream_url_scheme_is_validated() {
        let mut camera = sample_camera();
        camera.substream_url = Some(Url::parse("rtsp://cam.lan/sub").unwrap());
        assert!(validate_camera_config(&camera).is_ok());

        camera.substream_url = Some(Url::parse("synthetic://sub/stream?fps=5").unwrap());
        assert!(validate_camera_config(&camera).is_ok());

        camera.substream_url = Some(Url::parse("synthetic://sub/stream?speed=5").unwrap());
        assert!(
            validate_camera_config(&camera).is_err(),
            "an unknown synthetic parameter must be refused on the substream too"
        );

        camera.substream_url = Some(Url::parse("http://cam.lan/sub").unwrap());
        assert!(validate_camera_config(&camera).is_err());
    }

    /// The analysis defaults are the CPU-first ones (adr/0011, adr/0012):
    /// 5 fps substream sampling, the pinned detector run at 320 pixels
    /// (adr/0055; INT8 is issue 116), OpenVINO when
    /// available, every core but one for inference.
    #[test]
    fn detection_defaults_are_cpu_first() {
        let detection = DetectionConfig::default();
        assert!((detection.analysis_fps - 5.0).abs() < f32::EPSILON);
        assert_eq!(detection.input_size, 320);
        assert_eq!(detection.model_path, PathBuf::from("models/yolo11n.onnx"));
        assert_eq!(detection.execution_provider, ExecutionProvider::Auto);
        assert_eq!(detection.inference_threads, 0);
        assert!(detection.validate().is_ok());
    }

    /// The face defaults are the pinned SCRFD and ArcFace pair (adr/0055)
    /// at SCRFD's own 0.5 score threshold.
    #[test]
    fn face_defaults_are_the_pinned_scrfd_pair() {
        let face = FaceConfig::default();
        assert!(face.enabled);
        assert_eq!(
            face.detector_model_path,
            PathBuf::from("models/scrfd-500m.onnx")
        );
        assert_eq!(
            face.embedder_model_path,
            PathBuf::from("models/arcface-mbf.onnx")
        );
        assert!((face.detector_confidence - 0.5).abs() < f32::EPSILON);
        assert!((face.match_threshold - 0.55).abs() < f32::EPSILON);
        assert!(face.validate().is_ok());
    }

    /// adr/0074: naming takes several frames and a margin unless configured
    /// otherwise, and settings stored before these keys gain the defaults.
    #[test]
    fn face_rules_default_and_have_bounds() {
        let stored: FaceConfig = serde_json::from_str(r#"{"match_threshold": 0.2}"#).unwrap();
        assert_eq!(
            stored,
            FaceConfig {
                match_threshold: 0.2,
                ..FaceConfig::default()
            }
        );
        assert!(stored.validate().is_ok());
        assert_eq!(stored.match_frames, 3);
        assert!(stored.match_margin > 0.0);
        assert!(!stored.memory_enabled, "keeping faces is opt-in");
        assert_eq!(stored.memory_retention, Duration::from_secs(7 * 86_400));
        for broken in [
            r#"{"match_frames": 0}"#,
            r#"{"match_frames": 21}"#,
            r#"{"match_margin": 1.5}"#,
            r#"{"unknown_threshold": -0.1}"#,
            r#"{"min_sharpness": -1.0}"#,
            r#"{"recognition_confidence": 1.1}"#,
            r#"{"memory_retention": "59m"}"#,
            r#"{"memory_retention": "91d"}"#,
            r#"{"memory_max_faces": 0}"#,
            r#"{"memory_max_faces": 1001}"#,
        ] {
            let config: FaceConfig = serde_json::from_str(broken).unwrap();
            assert!(config.validate().is_err(), "{broken}");
        }
    }

    #[test]
    fn inference_threads_leave_one_core_for_the_runtime() {
        let auto = DetectionConfig::default();
        assert_eq!(auto.resolved_inference_threads(4), 3);
        assert_eq!(auto.resolved_inference_threads(1), 1);
        assert_eq!(auto.resolved_inference_threads(0), 1);
        let pinned = DetectionConfig {
            inference_threads: 2,
            ..DetectionConfig::default()
        };
        assert_eq!(pinned.resolved_inference_threads(16), 2);
    }

    #[test]
    fn detection_bounds_are_validated() {
        for bad in [
            DetectionConfig {
                input_size: 330,
                ..DetectionConfig::default()
            },
            DetectionConfig {
                analysis_fps: 0.0,
                ..DetectionConfig::default()
            },
            DetectionConfig {
                max_batch: 0,
                ..DetectionConfig::default()
            },
            DetectionConfig {
                openvino_device: String::new(),
                ..DetectionConfig::default()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?} must be refused");
        }
    }

    /// The motion knobs (adr/0058) accept their documented bounds and
    /// nothing past them.
    #[test]
    fn motion_knobs_are_bounded() {
        type Set = fn(&mut DetectionConfig);
        let accepted: [Set; 10] = [
            |c| c.motion_frame_height = 50,
            |c| c.motion_frame_height = 720,
            |c| c.motion_calibration = Duration::ZERO,
            |c| c.motion_calibration = Duration::from_secs(60),
            |c| c.motion_lightswitch_fraction = 0.1,
            |c| c.motion_lightswitch_fraction = 1.0,
            |c| c.motion_static_time = Duration::from_secs(1),
            |c| c.motion_static_time = Duration::from_secs(3600),
            |c| c.motion_min_frames = 1,
            |c| c.motion_min_frames = 30,
        ];
        let refused: [Set; 9] = [
            |c| c.motion_frame_height = 49,
            |c| c.motion_frame_height = 721,
            |c| c.motion_calibration = Duration::from_millis(60_001),
            |c| c.motion_lightswitch_fraction = 0.09,
            |c| c.motion_lightswitch_fraction = 1.01,
            |c| c.motion_static_time = Duration::from_millis(999),
            |c| c.motion_static_time = Duration::from_millis(3_600_001),
            |c| c.motion_min_frames = 0,
            |c| c.motion_min_frames = 31,
        ];
        let valid = |set: &Set| {
            let mut config = DetectionConfig::default();
            set(&mut config);
            config.validate().is_ok()
        };
        for (i, set) in accepted.iter().enumerate() {
            assert!(valid(set), "accepted case {i}");
        }
        for (i, set) in refused.iter().enumerate() {
            assert!(!valid(set), "refused case {i}");
        }
    }

    /// The rate-shedding knobs (adr/0062) accept their documented bounds and
    /// nothing past them; a floor above the rate is allowed, and turns
    /// shedding off.
    #[test]
    fn shedding_knobs_are_bounded() {
        let config = |millis, fps_floor| DetectionConfig {
            analysis_lag_threshold: Duration::from_millis(millis),
            analysis_fps_floor: fps_floor,
            ..DetectionConfig::default()
        };
        for (millis, fps_floor) in [(100, 0.5), (10_000, 30.0)] {
            let config = config(millis, fps_floor);
            assert!(config.validate().is_ok(), "{millis} ms, {fps_floor} fps");
        }
        for (millis, fps_floor) in [(99, 1.0), (10_001, 1.0), (1_000, 0.49), (1_000, 30.1)] {
            let config = config(millis, fps_floor);
            assert!(config.validate().is_err(), "{millis} ms, {fps_floor} fps");
        }
    }

    /// A review gap below the one-second review tick would close the open
    /// item on every analysed frame, one item per frame rather than per
    /// activity, so it is refused at load (adr/0038).
    #[test]
    fn review_gap_is_at_least_one_second() {
        for (gap, ok) in [
            (Duration::ZERO, false),
            (Duration::from_millis(999), false),
            (Duration::from_secs(1), true),
            (Duration::from_secs(30), true),
        ] {
            let cfg = DetectionConfig {
                review_gap: gap,
                ..DetectionConfig::default()
            };
            assert_eq!(cfg.validate().is_ok(), ok, "{gap:?}");
        }
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [detection]
                    review_gap = "0s"
                "#,
            )?;
            let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
            assert!(err.to_string().contains("review_gap"), "{err}");
            Ok(())
        });
    }

    #[test]
    fn execution_provider_parses_lowercase() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false
                    [detection]
                    execution_provider = "openvino"
                    openvino_device = "GPU"
                "#,
            )?;
            let cfg = ConfigImport::load(Path::new("config.toml"))
                .map_err(|e| figment::Error::from(e.to_string()))?;
            assert_eq!(
                cfg.detection.as_ref().unwrap().execution_provider,
                ExecutionProvider::Openvino
            );
            assert_eq!(cfg.detection.as_ref().unwrap().openvino_device, "GPU");
            Ok(())
        });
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
        assert_eq!(audio.max_batch, 9, "one camera's 4.8 s buffer per batch");
        assert!(audio.validate().is_ok());
    }

    #[test]
    fn audio_batch_bounds_are_validated() {
        for (max_batch, ok) in [(0, false), (1, true), (64, true), (65, false)] {
            let audio = AudioConfig {
                max_batch,
                ..AudioConfig::default()
            };
            assert_eq!(audio.validate().is_ok(), ok, "max_batch = {max_batch}");
        }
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
                    enable_ui = false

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
                    recording = { continuous_days = 30 }
                    detection_enabled = true
                    face_enabled = true
                "#,
            )?;
            // An old single-file configuration: the bootstrap loader refuses
            // its camera, naming the import, and the import reads the
            // camera while ignoring the bootstrap sections (adr/0046).
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(
                matches!(&err, ConfigError::MovedToDatabase { section } if section == "cameras"),
                "{err:?}"
            );
            assert!(err.to_string().contains("falcon config import"), "{err}");
            let import = ConfigImport::load(Path::new("config.toml")).unwrap();
            assert!(!import.has_settings());
            assert_eq!(import.cameras.len(), 1);
            let cam = &import.cameras["front_door"];
            assert_eq!(cam.name, "Front door");
            assert_eq!(cam.url.scheme(), "rtsp");
            assert_eq!(cam.recording.continuous_days, 30);

            // Without the camera, the same file is a valid bootstrap file.
            let bootstrap = std::fs::read_to_string("config.toml")
                .unwrap()
                .split("[cameras.front_door]")
                .next()
                .unwrap()
                .to_owned();
            jail.create_file("config.toml", &bootstrap)?;
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert_eq!(cfg.server.bind, "127.0.0.1:8081");
            assert!(!cfg.server.enable_ui);
            assert_eq!(cfg.storage.fallback_budget, Duration::from_secs(8));
            assert!(cfg.storage.encryption.enabled);
            Ok(())
        });
    }

    /// Every section that moved into the database is a pointed error in
    /// the bootstrap file and in the environment (adr/0046).
    #[test]
    fn moved_sections_are_refused_with_the_import_named() {
        for section in MOVED_TO_DATABASE {
            Jail::expect_with(|jail| {
                jail.create_file("config.toml", &format!("[{section}]\n"))?;
                let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
                assert!(
                    matches!(&err, ConfigError::MovedToDatabase { section: s } if s == section),
                    "{section}: {err:?}"
                );
                Ok(())
            });
        }
        Jail::expect_with(|jail| {
            jail.set_env("FALCON_DETECTION__ENABLED", "false");
            let err = FalconConfig::load(None).unwrap_err();
            assert!(
                matches!(&err, ConfigError::MovedToDatabase { section } if section == "detection"),
                "{err:?}"
            );
            assert!(err.to_string().contains("FALCON_DETECTION__"), "{err}");
            Ok(())
        });
    }

    /// An import replaces the settings sections it carries and keeps the
    /// rest; a broken section is refused before anything is written.
    #[test]
    fn an_import_lays_its_sections_over_the_stored_settings() {
        let import = ConfigImport::from_toml_str(
            r#"
                [detection]
                enabled = false
                [ingest]
                read_timeout = "45s"
            "#,
        )
        .unwrap();
        assert!(import.has_settings());
        let mut stored = RuntimeSettings::default();
        stored.audio.enabled = true;
        stored.face.match_threshold = 0.7;
        let merged = import.apply_to(stored.clone());
        assert!(!merged.detection.enabled);
        assert_eq!(
            merged.detection.analysis_fps, 5.0,
            "a section's own defaults"
        );
        assert_eq!(merged.ingest.read_timeout, Duration::from_secs(45));
        assert_eq!(merged.audio, stored.audio, "an absent section is kept");
        assert_eq!(merged.face, stored.face);

        assert!(ConfigImport::from_toml_str("[ingest]\nconnect_timeout = \"0s\"\n").is_err());
        assert!(ConfigImport::from_toml_str("[mqtt]\nhost = \"x\"\n").is_err());
        assert!(ConfigImport::from_toml_str("").unwrap().cameras.is_empty());
    }

    /// A camera that names only its identity imports with exactly the
    /// settings an API-added camera gets (adr/0046).
    #[test]
    fn a_bare_imported_camera_takes_the_camera_defaults() {
        let import = ConfigImport::from_toml_str(
            r#"
                [cameras.bare]
                id = "0192f7b8-7c80-7000-8000-0000000000c1"
                name = "Bare"
                url = "rtsp://bare.lan/main"
            "#,
        )
        .unwrap();
        assert_eq!(import.cameras["bare"].settings(), CameraSettings::default());
    }

    /// Chunks default to a minute spooled under `data/spool`; a length below
    /// one 2 s fragment or above five minutes is refused at load.
    #[test]
    fn chunk_duration_defaults_to_a_minute_and_is_bounded() {
        let defaults = StorageConfig::default();
        assert_eq!(defaults.chunk_duration, Duration::from_secs(60));
        assert_eq!(defaults.spool_dir, PathBuf::from("data/spool"));
        for (secs, ok) in [(1, false), (2, true), (300, true), (301, false)] {
            let cfg = StorageConfig {
                chunk_duration: Duration::from_secs(secs),
                ..StorageConfig::default()
            };
            assert_eq!(cfg.validate().is_ok(), ok, "{secs}s");
        }
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [storage]
                    chunk_duration = "1s"
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(err.to_string().contains("chunk_duration"), "{err}");
            Ok(())
        });
    }

    /// Eviction keeps an hour of recording free and no store quota is set
    /// unless asked for (adr/0066).
    #[test]
    fn eviction_settings_default_to_an_hour_and_no_quota() {
        let defaults = StorageConfig::default();
        assert!(defaults.disk_evict_enabled);
        assert_eq!(defaults.evict_horizon, Duration::from_secs(3600));
        assert_eq!(defaults.store_quota_bytes, 0);
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                "[storage]\nevict_horizon = \"0s\"\nstore_quota_bytes = 5",
            )?;
            let storage = FalconConfig::load(Some(Path::new("config.toml")))
                .unwrap()
                .storage;
            assert_eq!(storage.evict_horizon, Duration::ZERO);
            assert_eq!(storage.store_quota_bytes, 5);
            Ok(())
        });
    }

    /// Snapshots are hourly unless set; one a second, or keeping none, is
    /// refused at load.
    #[test]
    fn snapshot_settings_are_bounded() {
        let defaults = StorageConfig::default().snapshots;
        assert!(defaults.enabled);
        assert_eq!(
            (defaults.interval, defaults.keep),
            (Duration::from_secs(3600), 24)
        );
        for (setting, ok) in [
            ("interval = \"1m\"", true),
            ("interval = \"59s\"", false),
            ("keep = 1", true),
            ("keep = 0", false),
        ] {
            Jail::expect_with(|jail| {
                jail.create_file("config.toml", &format!("[storage.snapshots]\n{setting}"))?;
                let loaded = FalconConfig::load(Some(Path::new("config.toml")));
                assert_eq!(loaded.is_ok(), ok, "{setting}: {:?}", loaded.err());
                Ok(())
            });
        }
    }

    /// A spool directory that equals, contains or sits inside a filesystem
    /// storage root, or that contains the database or the key file, is
    /// refused at load; the defaults and a sibling directory are accepted.
    #[test]
    fn spool_dir_must_not_overlap_storage_the_database_or_the_key() {
        let with = |spool: &str, edit: &dyn Fn(&mut FalconConfig)| {
            let mut cfg = FalconConfig::default();
            cfg.storage.spool_dir = PathBuf::from(spool);
            edit(&mut cfg);
            cfg.check_spool_dir()
        };
        let none = |_: &mut FalconConfig| {};
        assert!(FalconConfig::default().check_spool_dir().is_ok());
        assert!(with("data/other", &none).is_ok());
        for spool in [
            "data/segments",
            "./data/segments/",
            "data/segments/spool",
            "data",
            "data/x/../segments",
        ] {
            let err = with(spool, &none).expect_err(spool);
            assert!(err.to_string().contains("spool_dir"), "{spool}: {err}");
        }
        let replica = |cfg: &mut FalconConfig| {
            cfg.storage.primary = StorageBackendConfig::Filesystem {
                root: PathBuf::from("/srv/primary"),
            };
            cfg.storage.replicas.push(StorageBackendConfig::Filesystem {
                root: PathBuf::from("/srv/replica"),
            });
            cfg.database.url = "sqlite:///srv/db/falcon.sqlite?mode=rwc".into();
        };
        assert!(with("/srv/spool", &replica).is_ok());
        assert!(with("/srv/replica/open", &replica).is_err());
        assert!(with("/srv/db", &replica).is_err(), "contains the database");
        let key_file = |cfg: &mut FalconConfig| {
            cfg.storage.encryption.key_vault = KeyVaultConfig::File {
                path: PathBuf::from("data/spool/master.key"),
            };
        };
        assert!(with("data/spool", &key_file).is_err(), "contains the key");
        let memory = |cfg: &mut FalconConfig| cfg.storage.primary = StorageBackendConfig::Memory;
        assert!(with("data", &memory).is_ok(), "a memory spool uses no dir");
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [storage]
                    spool_dir = "data"
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(err.to_string().contains("spool_dir"), "{err}");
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

    fn assert_s3_primary(cfg: &FalconConfig, want_bucket: &str) {
        match &cfg.storage.primary {
            StorageBackendConfig::S3 { bucket, region, .. } => {
                assert_eq!(bucket, want_bucket);
                assert_eq!(region, "us-east-1");
            }
            other => panic!("expected an S3 primary, got {other:?}"),
        }
    }

    /// Issue #101: a tagged-enum backend from the file replaces the default
    /// filesystem primary wholesale; the default `root` must not be merged
    /// into the S3 variant (which `deny_unknown_fields` refuses).
    #[test]
    fn toml_s3_primary_replaces_the_default_backend() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [storage.primary]
                    kind = "s3"
                    bucket = "falcon"
                    region = "us-east-1"
                    access_key_id = "falcon"
                    secret_key_env = "S3_SECRET_KEY"
                "#,
            )?;
            let cfg = FalconConfig::load(Some(Path::new("config.toml")))
                .expect("an S3 primary from TOML must load");
            assert_s3_primary(&cfg, "falcon");
            Ok(())
        });
    }

    /// Issue #101, env layer: `FALCON_STORAGE__PRIMARY__KIND=s3` with no file
    /// replaces the default filesystem primary wholesale.
    #[test]
    fn env_s3_primary_replaces_the_default_backend() {
        Jail::expect_with(|jail| {
            jail.set_env("FALCON_STORAGE__PRIMARY__KIND", "s3");
            jail.set_env("FALCON_STORAGE__PRIMARY__BUCKET", "falcon");
            jail.set_env("FALCON_STORAGE__PRIMARY__REGION", "us-east-1");
            let cfg = FalconConfig::load(None).expect("an S3 primary from env must load");
            assert_s3_primary(&cfg, "falcon");
            Ok(())
        });
    }

    /// A higher layer that names a different variant replaces the lower
    /// layer's backend wholesale: env switching the file's filesystem primary
    /// to S3 must not inherit the file's `root`.
    #[test]
    fn env_kind_switch_replaces_the_file_backend() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [storage.primary]
                    kind = "filesystem"
                    root = "/var/lib/falcon/segments"
                "#,
            )?;
            jail.set_env("FALCON_STORAGE__PRIMARY__KIND", "s3");
            jail.set_env("FALCON_STORAGE__PRIMARY__BUCKET", "falcon");
            jail.set_env("FALCON_STORAGE__PRIMARY__REGION", "us-east-1");
            let cfg = FalconConfig::load(Some(Path::new("config.toml")))
                .expect("an env variant switch must load");
            assert_s3_primary(&cfg, "falcon");
            Ok(())
        });
    }

    /// Without a variant switch, layers still merge key by key: env can
    /// override one field of the file's S3 primary and keep the rest.
    #[test]
    fn env_field_override_keeps_the_file_variant_fields() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [storage.primary]
                    kind = "s3"
                    bucket = "falcon"
                    region = "us-east-1"
                    prefix = "site-a/"
                "#,
            )?;
            jail.set_env("FALCON_STORAGE__PRIMARY__KIND", "s3");
            jail.set_env("FALCON_STORAGE__PRIMARY__BUCKET", "other");
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert_s3_primary(&cfg, "other");
            match &cfg.storage.primary {
                StorageBackendConfig::S3 { prefix, .. } => assert_eq!(prefix, "site-a/"),
                other => panic!("expected an S3 primary, got {other:?}"),
            }
            Ok(())
        });
    }

    /// A layer that names no variant still merges into the one below it:
    /// overriding only the default filesystem primary's `root` keeps it a
    /// filesystem primary.
    #[test]
    fn tagless_env_field_merges_into_the_default_backend() {
        Jail::expect_with(|jail| {
            jail.set_env("FALCON_STORAGE__PRIMARY__ROOT", "/srv/segments");
            let cfg = FalconConfig::load(None).unwrap();
            match &cfg.storage.primary {
                StorageBackendConfig::Filesystem { root } => {
                    assert_eq!(root, Path::new("/srv/segments"));
                }
                other => panic!("expected a filesystem primary, got {other:?}"),
            }
            Ok(())
        });
    }

    /// The key vault is the other tagged enum with a non-empty default
    /// (`source = "env"`, `var = "FALCON_MASTER_KEY"`): a file vault from
    /// TOML must not inherit the default `var`.
    #[test]
    fn toml_file_key_vault_replaces_the_default_vault() {
        Jail::expect_with(|jail| {
            jail.create_file("master.key", "0123456789abcdef0123456789abcdef")?;
            jail.create_file(
                "config.toml",
                r#"
                    [storage.encryption]
                    enabled = true
                    [storage.encryption.key_vault]
                    source = "file"
                    path = "master.key"
                "#,
            )?;
            let cfg = FalconConfig::load(Some(Path::new("config.toml")))
                .expect("a file key vault from TOML must load");
            match &cfg.storage.encryption.key_vault {
                KeyVaultConfig::File { path } => assert_eq!(path, Path::new("master.key")),
                other => panic!("expected a file key vault, got {other:?}"),
            }
            Ok(())
        });
    }

    /// The defaults stay a figment layer, pruned only where a higher layer
    /// switches a tagged enum's variant, so with no file and no env nothing
    /// is pruned: an empty load equals `FalconConfig::default()`.
    #[test]
    fn an_empty_load_equals_the_defaults() {
        Jail::expect_with(|_jail| {
            let cfg = FalconConfig::load(None).unwrap();
            assert_eq!(
                serde_json::to_value(&cfg).unwrap(),
                serde_json::to_value(FalconConfig::default()).unwrap()
            );
            Ok(())
        });
    }

    /// A load error inside a replaced tagged-enum section still names the
    /// TOML file: the S3 primary from the file is merged over a pruned
    /// defaults layer, and its unknown field is attributed to the file.
    #[test]
    fn unknown_field_in_a_toml_s3_primary_names_the_file() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [storage.primary]
                    kind = "s3"
                    bucket = "falcon"
                    region = "us-east-1"
                    buckett = "typo"
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("buckett"), "{msg}");
            assert!(msg.contains("config.toml"), "{msg}");
            Ok(())
        });
    }

    /// An error in a layer whose tagged-enum key was pruned still names that
    /// layer: `Pruned` passes the file's metadata through, so a bad key the
    /// file sets elsewhere is attributed to the TOML file.
    #[test]
    fn error_in_a_pruned_toml_layer_names_the_file() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [server]
                    bind = ["not", "a", "string"]
                    [storage.primary]
                    kind = "filesystem"
                    root = "/var/lib/falcon/segments"
                "#,
            )?;
            jail.set_env("FALCON_STORAGE__PRIMARY__KIND", "s3");
            jail.set_env("FALCON_STORAGE__PRIMARY__BUCKET", "falcon");
            jail.set_env("FALCON_STORAGE__PRIMARY__REGION", "us-east-1");
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("server.bind"), "{msg}");
            assert!(msg.contains("config.toml"), "{msg}");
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
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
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
                    recording = { mode = "motion" }
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
            let cam = cfg.cameras.get("cam").unwrap();
            assert!((cam.motion_sensitivity - 0.02).abs() < f32::EPSILON);
            assert_eq!(cam.motion_luma_threshold, 12);
            assert!((cam.motion_cooldown_seconds - 10.0).abs() < f64::EPSILON);
            assert_eq!(cam.motion_source, MotionSource::Luma);
            assert!((cam.onvif_motion_hold_seconds - 5.0).abs() < f64::EPSILON);
            assert!((cam.onvif_max_alarm_seconds - 300.0).abs() < f64::EPSILON);
            Ok(())
        });
    }

    /// adr/0035: the device-motion keys parse from TOML, and a device source
    /// without the event subscription it reads is a load error rather than a
    /// camera that is silently never analysed.
    #[test]
    fn motion_source_parses_and_requires_onvif_events() {
        Jail::expect_with(|jail| {
            let camera = |extra: &str| {
                format!(
                    r#"
                    [auth]
                    enabled = false

                    [cameras.cam]
                    id = "0192f7b8-7c80-7000-8000-000000000012"
                    name = "cam"
                    url = "synthetic://test/stream"
                    onvif_url = "http://cam.lan/onvif/device_service"
                    segment_duration_seconds = 2.0
                    detection_enabled = true
                    face_enabled = false
                    {extra}
                "#
                )
            };
            jail.create_file(
                "config.toml",
                &camera(
                    "onvif_events = true\nmotion_source = \"onvif\"\n\
                     onvif_motion_hold_seconds = 2.5\nonvif_max_alarm_seconds = 0",
                ),
            )?;
            let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
            let cam = cfg.cameras.get("cam").unwrap();
            assert_eq!(cam.motion_source, MotionSource::Onvif);
            assert!((cam.onvif_motion_hold_seconds - 2.5).abs() < f64::EPSILON);
            assert!(cam.onvif_max_alarm_seconds.abs() < f64::EPSILON);

            jail.create_file("config.toml", &camera("motion_source = \"both\""))?;
            assert!(matches!(
                ConfigImport::load(Path::new("config.toml")).unwrap_err(),
                ConfigError::Validation(_)
            ));

            jail.create_file(
                "config.toml",
                &camera("onvif_events = true\nonvif_max_alarm_seconds = -1.0"),
            )?;
            assert!(matches!(
                ConfigImport::load(Path::new("config.toml")).unwrap_err(),
                ConfigError::Validation(_)
            ));
            Ok(())
        });
    }

    #[test]
    fn only_device_sources_use_onvif() {
        assert!(!MotionSource::Luma.uses_onvif());
        assert!(MotionSource::Onvif.uses_onvif());
        assert!(MotionSource::Both.uses_onvif());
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
                    recording = { mode = "motion" }
                    motion_sensitivity = 0.0
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
            assert!(matches!(err, ConfigError::Validation(_)));
            Ok(())
        });
    }

    /// A camera used by the zone tests below; `motion` mode with two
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
                recording = {{ mode = "motion" }}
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
            let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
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
            let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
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
                let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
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
            let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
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
            assert!(ConfigImport::load(Path::new("config.toml")).is_err());
            Ok(())
        });
    }

    /// adr/0038: a zone's object filters and a camera's masks parse from the
    /// documented shape, and absent filters count everything.
    #[test]
    fn zone_filters_and_masks_parse() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                &zoned_camera_toml(
                    r#"
                    [[cameras.driveway.zones]]
                    name = "porch"
                    polygon = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]
                    objects = ["person"]
                    min_area = 0.01
                    loitering_seconds = 5.0

                    [[cameras.driveway.zones]]
                    name = "street"
                    polygon = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]

                    [[cameras.driveway.masks]]
                    name = "neighbour"
                    polygon = [[0.0, 0.0], [0.2, 0.0], [0.2, 0.2]]
                    "#,
                ),
            )?;
            let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
            let cam = &cfg.cameras["driveway"];
            let porch = &cam.zones[0];
            assert_eq!(porch.objects, vec!["person".to_string()]);
            assert!((porch.min_area - 0.01).abs() < f32::EPSILON);
            assert!((porch.loitering_seconds - 5.0).abs() < f64::EPSILON);
            assert!(porch.counts_label("person") && !porch.counts_label("car"));
            let street = &cam.zones[1];
            assert!(street.objects.is_empty() && street.counts_label("car"));
            assert!(street.min_area == 0.0 && street.loitering_seconds == 0.0);
            assert_eq!(cam.masks.len(), 1);
            assert_eq!(cam.masks[0].name, "neighbour");
            Ok(())
        });
    }

    /// adr/0038: out-of-range filters and broken masks are load errors
    /// naming the zone or mask.
    #[test]
    fn invalid_zone_filters_and_masks_are_load_errors() {
        let tri = "polygon = [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]]";
        let cases = [
            (
                format!("[[cameras.driveway.zones]]\nname = \"z\"\n{tri}\nmin_area = 1.0"),
                "zone \"z\": min_area must be in [0.0, 1.0)",
            ),
            (
                format!("[[cameras.driveway.zones]]\nname = \"z\"\n{tri}\nmin_area = -0.1"),
                "zone \"z\": min_area must be in [0.0, 1.0)",
            ),
            (
                format!(
                    "[[cameras.driveway.zones]]\nname = \"z\"\n{tri}\nloitering_seconds = -1.0"
                ),
                "zone \"z\": loitering_seconds must be in [0, 86400]",
            ),
            (
                format!("[[cameras.driveway.zones]]\nname = \"z\"\n{tri}\nobjects = [\"\"]"),
                "zone \"z\": object labels must be non-empty",
            ),
            (
                "[[cameras.driveway.masks]]\nname = \"m\"\npolygon = [[0.1, 0.1], [0.9, 0.9]]"
                    .to_string(),
                "mask \"m\": polygon must have at least 3 vertices",
            ),
            (
                format!(
                    "[[cameras.driveway.masks]]\nname = \"m\"\n{tri}\n\
                     [[cameras.driveway.masks]]\nname = \"m\"\n{tri}"
                ),
                "mask \"m\": duplicate mask name within the camera",
            ),
            (
                format!("[[cameras.driveway.masks]]\nname = \"\"\n{tri}"),
                "mask name must be non-empty",
            ),
            (
                "[[cameras.driveway.masks]]\nname = \"m\"\n\
                 polygon = [[0.5, 0.5], [0.5005, 0.5], [0.5, 0.5005]]"
                    .to_string(),
                "mask \"m\": polygon rasterizes to an empty mask",
            ),
        ];
        for (toml, expected) in cases {
            Jail::expect_with(|jail| {
                jail.create_file("config.toml", &zoned_camera_toml(&toml))?;
                let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
                assert!(err.to_string().contains(expected), "{expected}: {err}");
                Ok(())
            });
        }
    }

    /// A zone and a mask may share a name: they are different kinds.
    #[test]
    fn zone_and_mask_names_are_independent() {
        let tri = vec![[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]];
        let zone = ZoneConfig {
            name: "a".into(),
            polygon: tri.clone(),
            ..ZoneConfig::default()
        };
        let mask = MaskConfig {
            name: "a".into(),
            polygon: tri,
        };
        assert!(validate_camera_zones(&[zone]).is_ok());
        assert!(validate_camera_masks(&[mask]).is_ok());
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
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let err = ConfigImport::load(Path::new("config.toml")).unwrap_err();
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
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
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
                substream_url: None,
                username: None,
                password_env: None,
                password: None,
                onvif_url: None,
                onvif_events: false,
                motion_source: MotionSource::Luma,
                onvif_motion_hold_seconds: 5.0,
                onvif_max_alarm_seconds: 300.0,
                transport: RtspTransport::Tcp,
                segment_duration_seconds: 2.0,
                llhls: false,
                part_duration_seconds: 0.5,
                recording: RecordingSettings::default(),
                motion_sensitivity: 0.02,
                motion_luma_threshold: 12,
                motion_cooldown_seconds: 10.0,
                zones: Vec::new(),
                masks: Vec::new(),
                detection_enabled: false,
                face_enabled: false,
                talkback_enabled: false,
            };
            assert!(camera.validate().is_err(), "{url} must be rejected");
        }
    }

    /// S75 (configuration.md `cameras.<label>.onvif_url`): the optional
    /// ONVIF device-service endpoint parses from TOML and defaults to
    /// absent — ONVIF is opt-in per camera.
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
                    detection_enabled = false
                    face_enabled = false

                    [cameras.back]
                    id = "0192f7b8-7c80-7000-8000-000000000022"
                    name = "Back"
                    url = "rtsp://cam2.lan/main"
                    segment_duration_seconds = 2.0
                    detection_enabled = false
                    face_enabled = false
                "#,
            )?;
            let cfg = ConfigImport::load(Path::new("config.toml")).unwrap();
            assert_eq!(
                cfg.cameras["front"].onvif_url.as_ref().unwrap().as_str(),
                "http://cam.lan/onvif/device_service"
            );
            assert!(
                cfg.cameras["back"].onvif_url.is_none(),
                "absent onvif_url means no ONVIF endpoint"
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
            substream_url: None,
            username: None,
            password_env: None,
            password: None,
            onvif_url: Some(Url::parse("rtsp://cam.lan/onvif").unwrap()),
            onvif_events: false,
            motion_source: MotionSource::Luma,
            onvif_motion_hold_seconds: 5.0,
            onvif_max_alarm_seconds: 300.0,
            transport: RtspTransport::Tcp,
            segment_duration_seconds: 2.0,
            llhls: false,
            part_duration_seconds: 0.5,
            recording: RecordingSettings::default(),
            motion_sensitivity: 0.02,
            motion_luma_threshold: 12,
            motion_cooldown_seconds: 10.0,
            zones: Vec::new(),
            masks: Vec::new(),
            detection_enabled: false,
            face_enabled: false,
            talkback_enabled: false,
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

    /// `[decode]` is gone with hardware decode (adr/0013): a config that
    /// still carries it is a load error, never a silently ignored section.
    #[test]
    fn removed_decode_section_is_a_load_error() {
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
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(matches!(err, ConfigError::Parse(_)), "got {err:?}");
            Ok(())
        });
    }

    /// `[mqtt]` is gone with the Home Assistant publisher (adr/0003): a
    /// config that still carries it is a load error, never ignored.
    #[test]
    fn removed_mqtt_section_is_a_load_error() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [mqtt]
                    enabled = true
                    host = "broker.local"
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(matches!(err, ConfigError::Parse(_)), "got {err:?}");
            Ok(())
        });
    }

    /// `server.enable_playground` is gone with the GraphQL Playground: a
    /// config that still sets it is a load error, never ignored.
    #[test]
    fn removed_enable_playground_key_is_a_load_error() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                    [auth]
                    enabled = false

                    [server]
                    enable_playground = true
                "#,
            )?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(matches!(err, ConfigError::Parse(_)), "got {err:?}");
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

    /// Half an OIDC configuration is refused at load, naming both keys:
    /// an issuer without an audience would accept any client's token.
    #[test]
    fn oidc_audience_without_issuer_errors_at_load() {
        Jail::expect_with(|jail| {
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
                    "auth.issuer and auth.audience enable OIDC together: set both, or neither \
                     for local accounts only"
                ),
                "auth error must name both keys, got: {msg}"
            );
            Ok(())
        });
    }

    /// Local accounts need no identity provider (adr/0005): a default
    /// config with auth enabled loads, with OIDC off and the pinned session
    /// and login-limit defaults.
    #[test]
    fn auth_enabled_without_oidc_loads_with_local_defaults() {
        Jail::expect_with(|jail| {
            jail.create_file("config.toml", "[auth]\nenabled = true\n")?;
            let cfg = FalconConfig::load(Some(Path::new("config.toml"))).unwrap();
            assert!(cfg.auth.enabled && !cfg.auth.oidc_enabled());
            assert_eq!(cfg.auth.session_ttl, Duration::from_secs(30 * 86_400));
            assert_eq!(cfg.auth.login_max_failures, 5);
            assert_eq!(cfg.auth.login_window, Duration::from_secs(900));
            assert_eq!(cfg.auth.roles_claim, "roles");
            Ok(())
        });
    }

    #[test]
    fn zero_session_ttl_errors_at_load() {
        Jail::expect_with(|jail| {
            jail.create_file("config.toml", "[auth]\nsession_ttl = \"0s\"\n")?;
            let err = FalconConfig::load(Some(Path::new("config.toml"))).unwrap_err();
            assert!(err.to_string().contains("auth.session_ttl"), "{err}");
            Ok(())
        });
    }
}
