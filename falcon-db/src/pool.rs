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
            .synchronous(SqliteSynchronous::Normal)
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
}
