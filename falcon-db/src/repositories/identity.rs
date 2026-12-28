//! This installation's sealed keys: towards browsers' push services
//! (adr/0094, migration 0037), and to sign exports with (adr/0098, migration
//! 0039).

use async_trait::async_trait;
use jiff::Timestamp;
use tracing::instrument;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::time::SqlTimestamp;

/// One key, which is written once and never replaced.
#[async_trait]
pub trait IdentityRepo: Send + Sync + 'static {
    /// The sealed key, if one was made.
    async fn get(&self) -> Result<Option<Vec<u8>>, DbError>;
    /// Store `sealed` unless there is a key already. Of several servers
    /// that make one at once, the first wins and all must read it again.
    async fn put_if_absent(&self, sealed: &[u8]) -> Result<(), DbError>;
}

/// Which key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Identity {
    Push,
    Exports,
}

#[derive(Debug, Clone)]
pub struct SqlxIdentityRepo {
    pool: Pool,
    of: Identity,
}

impl SqlxIdentityRepo {
    #[must_use]
    pub fn new(pool: Pool, of: Identity) -> Self {
        Self { pool, of }
    }
}

#[async_trait]
impl IdentityRepo for SqlxIdentityRepo {
    #[instrument(skip(self))]
    async fn get(&self) -> Result<Option<Vec<u8>>, DbError> {
        let query = match self.of {
            Identity::Push => "SELECT key_sealed FROM push_identity WHERE id = 1",
            Identity::Exports => "SELECT key_sealed FROM export_identity WHERE id = 1",
        };
        Ok(on_pool!(self.pool, |p| sqlx::query_scalar(query)
            .fetch_optional(p)
            .await?))
    }

    #[instrument(skip_all)]
    async fn put_if_absent(&self, sealed: &[u8]) -> Result<(), DbError> {
        let query = match self.of {
            Identity::Push => {
                "INSERT INTO push_identity (id, key_sealed, created_at) VALUES (1, $1, $2)
                 ON CONFLICT (id) DO NOTHING"
            }
            Identity::Exports => {
                "INSERT INTO export_identity (id, key_sealed, created_at) VALUES (1, $1, $2)
                 ON CONFLICT (id) DO NOTHING"
            }
        };
        on_pool!(self.pool, |p| sqlx::query(query)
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
        // Neither key is the other.
        for (of, first) in [(Identity::Push, b"push"), (Identity::Exports, b"sign")] {
            let repo = SqlxIdentityRepo::new(pool.clone(), of);
            assert_eq!(repo.get().await.unwrap(), None);
            repo.put_if_absent(first).await.unwrap();
            repo.put_if_absent(b"second").await.unwrap();
            assert_eq!(repo.get().await.unwrap().unwrap(), first);
        }
    }
}
