//! `[storage]`: the backend, encryption at rest, and database snapshots.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;
use validator::{Validate, ValidationError, ValidationErrors};

use super::humantime_serde_compat;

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
