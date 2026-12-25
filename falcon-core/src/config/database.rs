//! `[database]`: which engine, and where it is.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use validator::Validate;

impl DatabaseConfig {
    /// The SQLite file `url` names, or `None` for an in-memory database or
    /// PostgreSQL.
    #[must_use]
    pub fn sqlite_path(&self) -> Option<PathBuf> {
        sqlite_path(&self.url)
    }
}

pub(super) fn sqlite_path(url: &str) -> Option<PathBuf> {
    let rest = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("sqlite:"))?;
    let path = rest.split('?').next().unwrap_or_default();
    (!path.is_empty() && path != ":memory:").then(|| PathBuf::from(path))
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
