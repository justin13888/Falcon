//! This installation's sealed Web Push key (adr/0094, migration 0037).

use async_trait::async_trait;
use jiff::Timestamp;
use tracing::instrument;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::time::SqlTimestamp;

/// One key, which is written once and never replaced.
#[async_trait]
pub trait PushIdentityRepo: Send + Sync + 'static {
    /// The sealed key, if one was made.
    async fn get(&self) -> Result<Option<Vec<u8>>, DbError>;
    /// Store `sealed` unless there is a key already. Of several servers
    /// that make one at once, the first wins and all must read it again.
    async fn put_if_absent(&self, sealed: &[u8]) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxPushIdentityRepo {
    pool: Pool,
}

impl SqlxPushIdentityRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl PushIdentityRepo for SqlxPushIdentityRepo {
    #[instrument(skip(self))]
    async fn get(&self) -> Result<Option<Vec<u8>>, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT key_sealed FROM push_identity WHERE id = 1"
        )
        .fetch_optional(p)
        .await?))
    }

    #[instrument(skip_all)]
    async fn put_if_absent(&self, sealed: &[u8]) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO push_identity (id, key_sealed, created_at) VALUES (1, $1, $2)
             ON CONFLICT (id) DO NOTHING"
        )
        .bind(sealed)
        .bind(SqlTimestamp(Timestamp::now()))
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::testing::contract_tests;

    contract_tests!(the_first_key_stored_is_the_one_kept);

    async fn the_first_key_stored_is_the_one_kept(pool: Pool) {
        let repo = SqlxPushIdentityRepo::new(pool);
        assert_eq!(repo.get().await.unwrap(), None);
        repo.put_if_absent(b"first").await.unwrap();
        repo.put_if_absent(b"second").await.unwrap();
        assert_eq!(repo.get().await.unwrap().unwrap(), b"first");
    }
}
