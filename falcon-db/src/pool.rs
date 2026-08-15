//! Connection pool wrapper.
//!
//! Falcon uses SQLite via `sqlx`. The wrapper exists so the rest of the
//! workspace doesn't import `sqlx` types directly and so we can apply our
//! preferred pragmas (WAL, foreign keys, busy_timeout) in one place.

use std::str::FromStr;
use std::time::Duration;

use falcon_core::DatabaseConfig;
use sqlx::ConnectOptions as _;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use tracing::{info, instrument};

use crate::error::DbError;

/// Pool of SQLite connections shared across repositories.
#[derive(Debug, Clone)]
pub struct Pool {
    pool: sqlx::SqlitePool,
}

impl Pool {
    /// Open a pool from a database URL like `sqlite::memory:` or
    /// `sqlite://data/falcon.sqlite?mode=rwc`.
    #[instrument(skip(config), fields(url = %sanitize_url(&config.url)))]
    pub async fn connect(config: &DatabaseConfig) -> Result<Self, DbError> {
        let mut opts = SqliteConnectOptions::from_str(&config.url)
            .map_err(DbError::Connect)?
            .journal_mode(SqliteJournalMode::Wal)
            // `FULL`, not `NORMAL` ([db/repositories] D1): in WAL mode
            // `NORMAL` skips the WAL fsync at commit, so a power loss (not a
            // process crash) can drop transactions the caller was told had
            // committed. Segment bytes are fsynced on close, so a dropped
            // `segments` row would leave footage on disk that is permanently
            // invisible to the API (bytes-without-row) — and eventually
            // orphan-swept. One fsync per commit at ~0.5 rows/s per camera
            // is trivial on the SSD the metadata plane runs on
            // ([operations/backup-restore] A3).
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        // Sqlx defaults to logging every query at `Info` -- way too noisy for
        // a hot path. Move to `Debug`.
        opts = opts.log_statements(tracing::log::LevelFilter::Debug);

        let pool = SqlitePoolOptions::new()
            .max_connections(config.max_connections)
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(opts)
            .await
            .map_err(DbError::Connect)?;

        // Boot-time integrity check, unconditional ([db/repositories] D):
        // the metadata database stays small (segment bytes live in object
        // storage; writes arrive at ~0.5 Hz per camera), so `quick_check`
        // costs milliseconds — and booting on a corrupt database would turn
        // every later query into an undiagnosable failure. `quick_check(1)`
        // reports the first problem only; a clean database yields one `ok`
        // row.
        let (integrity,): (String,) = sqlx::query_as("PRAGMA quick_check(1)")
            .fetch_one(&pool)
            .await
            .map_err(DbError::Connect)?;
        if integrity != "ok" {
            return Err(DbError::IntegrityCheck { detail: integrity });
        }

        info!(
            "connected to sqlite pool ({} max conns)",
            config.max_connections
        );
        Ok(Self { pool })
    }

    /// Apply embedded migrations under `./migrations`.
    #[instrument(skip(self))]
    pub async fn migrate(&self) -> Result<(), DbError> {
        sqlx::migrate!("./migrations")
            .run(&self.pool)
            .await
            .map_err(DbError::Migrate)?;
        info!("migrations applied");
        Ok(())
    }

    /// Access the underlying sqlx pool. Repository implementations live in
    /// this crate; nothing outside should need this.
    pub(crate) fn inner(&self) -> &sqlx::SqlitePool {
        &self.pool
    }

    /// Publish the pool gauges `falcon_db_pool_connections{state ∈ {idle,
    /// active}}` from the pool's current counters
    /// ([core/observability] catalog). Called periodically by the composition
    /// root's `db-pool-metrics` task; cheap (two atomic reads).
    pub fn sample_metrics(&self) {
        let size = u64::from(self.pool.size());
        let idle = u64::try_from(self.pool.num_idle()).unwrap_or(0);
        let active = size.saturating_sub(idle);
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_db_pool_connections", "state" => "idle").set(idle as f64);
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_db_pool_connections", "state" => "active").set(active as f64);
    }

    /// Convenience for tests: build a pool against `sqlite::memory:` with
    /// migrations applied.
    pub async fn connect_in_memory_for_tests() -> Result<Self, DbError> {
        let cfg = DatabaseConfig {
            url: "sqlite::memory:".into(),
            max_connections: 1,
            auto_migrate: true,
        };
        let pool = Self::connect(&cfg).await?;
        pool.migrate().await?;
        Ok(pool)
    }
}

fn sanitize_url(url: &str) -> String {
    // Strip query params (could contain credentials in non-sqlite backends);
    // for the sqlite URLs we use, this is just defensive.
    url.split('?').next().unwrap_or(url).to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn in_memory_pool_runs_migrations() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        // Querying after migrate proves the schema is in place.
        let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM cameras")
            .fetch_one(pool.inner())
            .await
            .unwrap();
        assert_eq!(row.0, 0);
    }

    /// The pool must run `synchronous=FULL` ([db/repositories] D1): in WAL
    /// mode `NORMAL` does not fsync the WAL at commit, so a power loss could
    /// drop a committed `segments` row whose bytes were already fsynced —
    /// bytes-without-row, footage invisible to the API. Asserted against a
    /// file-backed pool (the production shape, where WAL is real) by querying
    /// the effective pragma: `PRAGMA synchronous` reports FULL as `2`.
    #[tokio::test]
    async fn pool_connections_run_synchronous_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("falcon.db");
        let cfg = DatabaseConfig {
            url: format!("sqlite://{}?mode=rwc", path.display()),
            max_connections: 2,
            auto_migrate: true,
        };
        let pool = Pool::connect(&cfg).await.unwrap();

        let (journal_mode,): (String,) = sqlx::query_as("PRAGMA journal_mode")
            .fetch_one(pool.inner())
            .await
            .unwrap();
        assert_eq!(journal_mode, "wal");

        let (synchronous,): (i64,) = sqlx::query_as("PRAGMA synchronous")
            .fetch_one(pool.inner())
            .await
            .unwrap();
        assert_eq!(synchronous, 2, "PRAGMA synchronous must be FULL (2)");
    }

    /// Boot-time `quick_check` must refuse a corrupt database file with the
    /// dedicated `IntegrityCheck` error pointing at the backup runbook.
    #[tokio::test]
    async fn corrupted_database_fails_boot_integrity_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("falcon.db");
        let cfg = DatabaseConfig {
            url: format!("sqlite://{}?mode=rwc", path.display()),
            max_connections: 1,
            auto_migrate: true,
        };

        // Create a healthy, migrated database, then close every connection so
        // the WAL is checkpointed into the main file.
        {
            let pool = Pool::connect(&cfg).await.unwrap();
            pool.migrate().await.unwrap();
            pool.inner().close().await;
        }

        // Flip bytes in the middle of the second page — past the header, so
        // the file still opens but its checksums/structure no longer verify.
        let mut bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() > 4200, "migrated db spans multiple pages");
        for b in bytes.get_mut(4100..4200).unwrap() {
            *b ^= 0xFF;
        }
        std::fs::write(&path, &bytes).unwrap();

        let err = Pool::connect(&cfg).await.unwrap_err();
        assert!(
            matches!(err, DbError::IntegrityCheck { .. }),
            "expected IntegrityCheck, got: {err}"
        );
        assert!(err.to_string().contains("backup-restore"), "{err}");
    }
}
