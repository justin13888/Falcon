//! Wrapped data keys (adr/0051): one row per scope and UTC day, holding a
//! DEK sealed under the master key. Nothing here sees a key in the clear;
//! falcon-storage's envelope wraps and unwraps.

use async_trait::async_trait;
use jiff::Timestamp;
use tracing::instrument;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

const E: &str = "data_keys";

/// One wrapped data key, as stored.
#[derive(Clone, PartialEq, Eq)]
pub struct DataKey {
    /// The id sealed payloads name: 32 lowercase hex characters.
    pub id: String,
    /// A camera id, or `system`.
    pub scope: String,
    /// The UTC date it was made for, `YYYY-MM-DD`.
    pub day: String,
    /// The fingerprint of the master key that wraps it.
    pub kek_id: String,
    /// The DEK sealed under that master key.
    pub wrapped: Vec<u8>,
    pub created_at: Timestamp,
}

impl std::fmt::Debug for DataKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `wrapped` is ciphertext, but nothing gains from logging it.
        f.debug_struct("DataKey")
            .field("id", &self.id)
            .field("scope", &self.scope)
            .field("day", &self.day)
            .field("kek_id", &self.kek_id)
            .finish_non_exhaustive()
    }
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait DataKeyRepo: Send + Sync + 'static {
    /// The key with this id, if any.
    async fn get(&self, id: &str) -> Result<Option<DataKey>, DbError>;
    /// The key of this scope and day, if any.
    async fn find(&self, scope: &str, day: &str) -> Result<Option<DataKey>, DbError>;
    /// Store `key` unless its scope and day already have one, and return
    /// whichever row holds them: two writers racing to make a day's key
    /// both end up using the one that won.
    async fn insert_or_get(&self, key: &DataKey) -> Result<DataKey, DbError>;
    /// Every key, in id order.
    async fn list(&self) -> Result<Vec<DataKey>, DbError>;
    /// Replace a key's wrapping when it is still wrapped under `from_kek`.
    /// Returns whether it was: `false` means another rotation got there
    /// first, or the key is gone.
    async fn rewrap(
        &self,
        id: &str,
        from_kek: &str,
        to_kek: &str,
        wrapped: &[u8],
    ) -> Result<bool, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxDataKeyRepo {
    pool: Pool,
}

impl SqlxDataKeyRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// A `SELECT` of every column, ending in `$tail`: a literal, as sqlx
/// accepts only static query text.
macro_rules! select {
    ($tail:literal) => {
        concat!(
            "SELECT id, scope, day, kek_id, wrapped, created_at FROM data_keys",
            $tail
        )
    };
}

#[async_trait]
impl DataKeyRepo for SqlxDataKeyRepo {
    #[instrument(skip(self))]
    async fn get(&self, id: &str) -> Result<Option<DataKey>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(select!(" WHERE id = $1"))
            .bind(id)
            .fetch_optional(p)
            .await?
            .as_ref()
            .map(row_to_key)
            .transpose())
    }

    #[instrument(skip(self))]
    async fn find(&self, scope: &str, day: &str) -> Result<Option<DataKey>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(select!(
            " WHERE scope = $1 AND day = $2"
        ))
        .bind(scope)
        .bind(day)
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_key)
        .transpose())
    }

    #[instrument(skip(self, key), fields(id = %key.id, scope = %key.scope, day = %key.day))]
    async fn insert_or_get(&self, key: &DataKey) -> Result<DataKey, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO data_keys (id, scope, day, kek_id, wrapped, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (scope, day) DO NOTHING"
        )
        .bind(&key.id)
        .bind(&key.scope)
        .bind(&key.day)
        .bind(&key.kek_id)
        .bind(key.wrapped.as_slice())
        .bind(SqlTimestamp(key.created_at))
        .execute(p)
        .await
        .map(drop))
        .map_err(|e| DbError::from_sqlx(E, key.id.clone(), e))?;
        self.find(&key.scope, &key.day)
            .await?
            .ok_or_else(|| DbError::InvalidRow {
                entity: E,
                source: format!("no key for {} on {} after insert", key.scope, key.day).into(),
            })
    }

    #[instrument(skip(self))]
    async fn list(&self) -> Result<Vec<DataKey>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(select!(" ORDER BY id"))
            .fetch_all(p)
            .await?
            .iter()
            .map(row_to_key)
            .collect())
    }

    #[instrument(skip(self, wrapped))]
    async fn rewrap(
        &self,
        id: &str,
        from_kek: &str,
        to_kek: &str,
        wrapped: &[u8],
    ) -> Result<bool, DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE data_keys SET kek_id = $1, wrapped = $2 WHERE id = $3 AND kek_id = $4"
        )
        .bind(to_kek)
        .bind(wrapped)
        .bind(id)
        .bind(from_kek)
        .execute(p)
        .await?
        .rows_affected());
        Ok(affected == 1)
    }
}

fn row_to_key(row: &impl DbRow) -> Result<DataKey, DbError> {
    Ok(DataKey {
        id: row.column("id")?,
        scope: row.column("scope")?,
        day: row.column("day")?,
        kek_id: row.column("kek_id")?,
        wrapped: row.column("wrapped")?,
        created_at: row.column::<SqlTimestamp>("created_at")?.0,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::testing::contract_tests;

    contract_tests!(
        a_key_round_trips_by_id_and_by_scope_and_day,
        a_second_key_for_the_same_day_yields_the_first,
        rewrap_only_replaces_a_key_still_under_the_named_kek,
        list_returns_every_key_in_id_order,
    );

    fn key(id: &str, scope: &str, day: &str) -> DataKey {
        DataKey {
            id: id.into(),
            scope: scope.into(),
            day: day.into(),
            kek_id: "kek-a".into(),
            wrapped: vec![0, 1, 2, 255],
            created_at: Timestamp::from_second(1_800_000_000).unwrap(),
        }
    }

    async fn a_key_round_trips_by_id_and_by_scope_and_day(pool: Pool) {
        let repo = SqlxDataKeyRepo::new(pool);
        let k = key("aa", "cam-1", "2026-12-07");
        assert_eq!(repo.insert_or_get(&k).await.unwrap(), k);
        assert_eq!(repo.get("aa").await.unwrap(), Some(k.clone()));
        assert_eq!(repo.find("cam-1", "2026-12-07").await.unwrap(), Some(k));
        assert_eq!(repo.get("bb").await.unwrap(), None);
        assert_eq!(repo.find("cam-1", "2026-12-08").await.unwrap(), None);
        assert_eq!(repo.find("cam-2", "2026-12-07").await.unwrap(), None);
    }

    async fn a_second_key_for_the_same_day_yields_the_first(pool: Pool) {
        let repo = SqlxDataKeyRepo::new(pool);
        let first = key("aa", "cam-1", "2026-12-07");
        repo.insert_or_get(&first).await.unwrap();
        let mut second = key("bb", "cam-1", "2026-12-07");
        second.wrapped = vec![9];
        assert_eq!(repo.insert_or_get(&second).await.unwrap(), first);
        assert_eq!(
            repo.get("bb").await.unwrap(),
            None,
            "the loser is not stored"
        );
    }

    async fn rewrap_only_replaces_a_key_still_under_the_named_kek(pool: Pool) {
        let repo = SqlxDataKeyRepo::new(pool);
        repo.insert_or_get(&key("aa", "cam-1", "2026-12-07"))
            .await
            .unwrap();
        assert!(!repo.rewrap("aa", "kek-x", "kek-b", &[7]).await.unwrap());
        assert!(repo.rewrap("aa", "kek-a", "kek-b", &[7, 7]).await.unwrap());
        let stored = repo.get("aa").await.unwrap().unwrap();
        assert_eq!(stored.kek_id, "kek-b");
        assert_eq!(stored.wrapped, vec![7, 7]);
        assert_eq!(stored.day, "2026-12-07", "only the wrapping changes");
        assert!(!repo.rewrap("aa", "kek-a", "kek-c", &[8]).await.unwrap());
        assert!(!repo.rewrap("zz", "kek-b", "kek-c", &[8]).await.unwrap());
    }

    async fn list_returns_every_key_in_id_order(pool: Pool) {
        let repo = SqlxDataKeyRepo::new(pool);
        for (id, day) in [
            ("cc", "2026-12-03"),
            ("aa", "2026-12-01"),
            ("bb", "2026-12-02"),
        ] {
            repo.insert_or_get(&key(id, "system", day)).await.unwrap();
        }
        let ids: Vec<String> = repo
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|k| k.id)
            .collect();
        assert_eq!(ids, ["aa", "bb", "cc"]);
    }
}
