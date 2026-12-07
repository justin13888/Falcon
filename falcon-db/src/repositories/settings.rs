//! The global runtime settings (adr/0046): one row, absent until first
//! saved, replaced whole under an optimistic revision check.

use async_trait::async_trait;
use falcon_core::RuntimeSettings;
use jiff::Timestamp;
use tracing::instrument;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

const E: &str = "runtime_settings";

/// The settings as stored, with the revision a writer must name to replace
/// them. Revision 0 is the defaults, never saved.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSettings {
    pub settings: RuntimeSettings,
    pub revision: i64,
    /// When they were last saved; `None` at revision 0.
    pub updated_at: Option<Timestamp>,
}

impl Default for StoredSettings {
    fn default() -> Self {
        Self {
            settings: RuntimeSettings::default(),
            revision: 0,
            updated_at: None,
        }
    }
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait SettingsRepo: Send + Sync + 'static {
    /// The stored settings, or the defaults at revision 0 when never saved.
    async fn get(&self) -> Result<StoredSettings, DbError>;
    /// The stored revision alone: what a poll compares.
    async fn revision(&self) -> Result<i64, DbError>;
    /// Replace the settings when the stored revision is still `expected`,
    /// and return the new revision, `expected + 1`. A stale `expected` is
    /// [`DbError::Conflict`]: someone else saved first.
    async fn put(
        &self,
        settings: &RuntimeSettings,
        expected: i64,
        now: Timestamp,
    ) -> Result<i64, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxSettingsRepo {
    pool: Pool,
}

impl SqlxSettingsRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

fn conflict(expected: i64) -> DbError {
    DbError::Conflict {
        entity: E,
        key: format!("revision {expected} is stale"),
    }
}

#[async_trait]
impl SettingsRepo for SqlxSettingsRepo {
    #[instrument(skip(self))]
    async fn get(&self) -> Result<StoredSettings, DbError> {
        let stored = on_pool!(self.pool, |p| sqlx::query(
            "SELECT document, revision, updated_at FROM runtime_settings WHERE id = 1"
        )
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_settings)
        .transpose())?;
        Ok(stored.unwrap_or_default())
    }

    #[instrument(skip(self))]
    async fn revision(&self) -> Result<i64, DbError> {
        let revision: Option<i64> = on_pool!(self.pool, |p| sqlx::query(
            "SELECT revision FROM runtime_settings WHERE id = 1"
        )
        .fetch_optional(p)
        .await?
        .map(|row| row.column("revision"))
        .transpose()?);
        Ok(revision.unwrap_or(0))
    }

    #[instrument(skip(self, settings))]
    async fn put(
        &self,
        settings: &RuntimeSettings,
        expected: i64,
        now: Timestamp,
    ) -> Result<i64, DbError> {
        let document = serde_json::to_string(settings).map_err(|e| DbError::InvalidRow {
            entity: E,
            source: format!("unserializable settings: {e}").into(),
        })?;
        let next = expected + 1;
        if expected == 0 {
            // First save: the row must not exist yet. A concurrent first
            // save loses on the primary key.
            return on_pool!(self.pool, |p| sqlx::query(
                "INSERT INTO runtime_settings (id, document, revision, updated_at)
                 VALUES (1, $1, $2, $3)"
            )
            .bind(&document)
            .bind(next)
            .bind(SqlTimestamp(now))
            .execute(p)
            .await
            .map(|_| next))
            .map_err(|e| match DbError::from_sqlx(E, "1", e) {
                DbError::Conflict { .. } => conflict(expected),
                other => other,
            });
        }
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE runtime_settings SET document = $1, revision = $2, updated_at = $3
             WHERE id = 1 AND revision = $4"
        )
        .bind(&document)
        .bind(next)
        .bind(SqlTimestamp(now))
        .bind(expected)
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(conflict(expected));
        }
        Ok(next)
    }
}

fn row_to_settings(row: &impl DbRow) -> Result<StoredSettings, DbError> {
    let document: String = row.column("document")?;
    let settings = serde_json::from_str(&document).map_err(|e| DbError::InvalidRow {
        entity: E,
        source: format!("invalid runtime_settings.document: {e}").into(),
    })?;
    Ok(StoredSettings {
        settings,
        revision: row.column("revision")?,
        updated_at: Some(row.column::<SqlTimestamp>("updated_at")?.0),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::testing::contract_tests;

    contract_tests!(
        defaults_at_revision_zero_until_saved,
        saves_bump_the_revision_and_round_trip,
        a_stale_revision_is_a_conflict,
    );

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(second).unwrap()
    }

    async fn defaults_at_revision_zero_until_saved(pool: Pool) {
        let repo = SqlxSettingsRepo::new(pool);
        assert_eq!(repo.get().await.unwrap(), StoredSettings::default());
        assert_eq!(repo.revision().await.unwrap(), 0);
    }

    async fn saves_bump_the_revision_and_round_trip(pool: Pool) {
        let repo = SqlxSettingsRepo::new(pool);
        let mut settings = RuntimeSettings::default();
        settings.detection.enabled = false;
        settings.ingest.read_timeout = Duration::from_millis(2500);
        assert_eq!(repo.put(&settings, 0, at(1_800_000_000)).await.unwrap(), 1);
        let stored = repo.get().await.unwrap();
        assert_eq!(stored.settings, settings);
        assert_eq!(stored.revision, 1);
        assert_eq!(stored.updated_at, Some(at(1_800_000_000)));
        settings.audio.enabled = true;
        assert_eq!(repo.put(&settings, 1, at(1_800_000_100)).await.unwrap(), 2);
        assert_eq!(repo.revision().await.unwrap(), 2);
        assert_eq!(repo.get().await.unwrap().settings, settings);
    }

    async fn a_stale_revision_is_a_conflict(pool: Pool) {
        let repo = SqlxSettingsRepo::new(pool);
        let settings = RuntimeSettings::default();
        repo.put(&settings, 0, at(1)).await.unwrap();
        // A second first save, and a save naming a revision long gone.
        assert!(matches!(
            repo.put(&settings, 0, at(2)).await.unwrap_err(),
            DbError::Conflict { .. }
        ));
        assert!(matches!(
            repo.put(&settings, 5, at(2)).await.unwrap_err(),
            DbError::Conflict { .. }
        ));
        assert_eq!(repo.revision().await.unwrap(), 1, "nothing was written");
    }
}
