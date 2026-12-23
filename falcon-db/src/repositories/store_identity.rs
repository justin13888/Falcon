//! Store identity (adr/0060): this database's own id, and the last
//! completed open of every store it records footage in. falcon-storage
//! checks each store's marker object against these rows.

use async_trait::async_trait;
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

const E: &str = "stores";

/// One completed open of a store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreOpenRow {
    /// 1 for a store's first open, one more for each after it.
    pub sequence: u64,
    /// Unique to the open, so two databases that restored one backup and
    /// each opened the store again are told apart.
    pub id: Uuid,
}

/// One store, as recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreRow {
    pub id: Uuid,
    pub location: String,
    /// `None` until its first open completes.
    pub last_open: Option<StoreOpenRow>,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait StoreIdentityRepo: Send + Sync + 'static {
    /// This database's id, made on the first call and never changed.
    async fn database_id(&self) -> Result<Uuid, DbError>;
    /// The store recorded at `location`, if any.
    async fn at(&self, location: &str) -> Result<Option<StoreRow>, DbError>;
    /// The store with this id, if any.
    async fn get(&self, id: Uuid) -> Result<Option<StoreRow>, DbError>;
    /// Record `id` as the store at `location`, never yet opened, replacing
    /// whatever was recorded there.
    async fn assign(&self, location: &str, id: Uuid) -> Result<(), DbError>;
    /// Record that store `id` is now found at `location`.
    async fn relocate(&self, id: Uuid, location: &str) -> Result<(), DbError>;
    /// Record `open` as the last completed open of `id`, if `previous`
    /// still is. Returns whether it was: `false` means another process
    /// opened the store in between, or the store is gone.
    async fn complete_open(
        &self,
        id: Uuid,
        previous: Option<StoreOpenRow>,
        open: StoreOpenRow,
    ) -> Result<bool, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxStoreIdentityRepo {
    pool: Pool,
}

impl SqlxStoreIdentityRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl StoreIdentityRepo for SqlxStoreIdentityRepo {
    #[instrument(skip(self))]
    async fn database_id(&self) -> Result<Uuid, DbError> {
        // Read first: every check of every store asks, and only the first
        // ever writes.
        const SELECT: &str = "SELECT uuid FROM database_identity WHERE id = 1";
        let stored: Option<String> = on_pool!(self.pool, |p| sqlx::query_scalar(SELECT)
            .fetch_optional(p)
            .await?);
        let id = match stored {
            Some(id) => id,
            None => on_pool!(self.pool, |p| {
                sqlx::query(
                    "INSERT INTO database_identity (id, uuid) VALUES (1, $1)
                     ON CONFLICT (id) DO NOTHING",
                )
                .bind(Uuid::now_v7().to_string())
                .execute(p)
                .await?;
                sqlx::query_scalar(SELECT).fetch_one(p).await?
            }),
        };
        parse_uuid("database_identity", &id)
    }

    #[instrument(skip(self))]
    async fn at(&self, location: &str) -> Result<Option<StoreRow>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, location, open_sequence, open_id FROM stores WHERE location = $1"
        )
        .bind(location)
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_store)
        .transpose())
    }

    #[instrument(skip(self))]
    async fn get(&self, id: Uuid) -> Result<Option<StoreRow>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, location, open_sequence, open_id FROM stores WHERE id = $1"
        )
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_store)
        .transpose())
    }

    #[instrument(skip(self))]
    async fn assign(&self, location: &str, id: Uuid) -> Result<(), DbError> {
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            sqlx::query("DELETE FROM stores WHERE location = $1")
                .bind(location)
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO stores (id, location, created_at) VALUES ($1, $2, $3)")
                .bind(id.to_string())
                .bind(location)
                .bind(SqlTimestamp(Timestamp::now()))
                .execute(&mut *tx)
                .await
                .map_err(|e| DbError::from_sqlx(E, id.to_string(), e))?;
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip(self))]
    async fn relocate(&self, id: Uuid, location: &str) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "UPDATE stores SET location = $1 WHERE id = $2"
        )
        .bind(location)
        .bind(id.to_string())
        .execute(p)
        .await
        .map(drop))
        .map_err(|e| DbError::from_sqlx(E, id.to_string(), e))
    }

    #[instrument(skip(self))]
    async fn complete_open(
        &self,
        id: Uuid,
        previous: Option<StoreOpenRow>,
        open: StoreOpenRow,
    ) -> Result<bool, DbError> {
        let sequence = i64::try_from(open.sequence).map_err(|e| DbError::InvalidRow {
            entity: E,
            source: Box::new(e),
        })?;
        // An unopened store compares as the empty string, which no uuid is.
        let previous = previous.map(|p| p.id.to_string()).unwrap_or_default();
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE stores SET open_sequence = $1, open_id = $2, opened_at = $3
             WHERE id = $4 AND COALESCE(open_id, '') = $5"
        )
        .bind(sequence)
        .bind(open.id.to_string())
        .bind(SqlTimestamp(Timestamp::now()))
        .bind(id.to_string())
        .bind(previous)
        .execute(p)
        .await?
        .rows_affected());
        Ok(affected == 1)
    }
}

fn parse_uuid(entity: &'static str, text: &str) -> Result<Uuid, DbError> {
    text.parse().map_err(|e| DbError::InvalidRow {
        entity,
        source: Box::new(e),
    })
}

fn row_to_store(row: &impl DbRow) -> Result<StoreRow, DbError> {
    let sequence: Option<i64> = row.column("open_sequence")?;
    let open_id: Option<String> = row.column("open_id")?;
    let last_open = match (sequence, open_id) {
        (Some(sequence), Some(id)) => Some(StoreOpenRow {
            sequence: u64::try_from(sequence).map_err(|e| DbError::InvalidRow {
                entity: E,
                source: Box::new(e),
            })?,
            id: parse_uuid(E, &id)?,
        }),
        _ => None,
    };
    Ok(StoreRow {
        id: parse_uuid(E, &row.column::<String>("id")?)?,
        location: row.column("location")?,
        last_open,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::testing::contract_tests;

    contract_tests!(
        the_database_id_is_made_once,
        a_store_is_found_by_location_and_by_id,
        assigning_a_location_replaces_the_store_recorded_there,
        an_open_completes_only_over_the_open_it_follows,
    );

    fn open(sequence: u64) -> StoreOpenRow {
        StoreOpenRow {
            sequence,
            id: Uuid::now_v7(),
        }
    }

    async fn the_database_id_is_made_once(pool: Pool) {
        let repo = SqlxStoreIdentityRepo::new(pool.clone());
        let id = repo.database_id().await.unwrap();
        assert_eq!(repo.database_id().await.unwrap(), id);
        let other = SqlxStoreIdentityRepo::new(pool);
        assert_eq!(other.database_id().await.unwrap(), id);
    }

    async fn a_store_is_found_by_location_and_by_id(pool: Pool) {
        let repo = SqlxStoreIdentityRepo::new(pool);
        let id = Uuid::now_v7();
        assert_eq!(repo.at("fs:/a").await.unwrap(), None);
        repo.assign("fs:/a", id).await.unwrap();
        let mut row = StoreRow {
            id,
            location: "fs:/a".into(),
            last_open: None,
        };
        assert_eq!(repo.at("fs:/a").await.unwrap(), Some(row.clone()));

        repo.relocate(id, "fs:/b").await.unwrap();
        row.location = "fs:/b".into();
        assert_eq!(repo.at("fs:/a").await.unwrap(), None);
        assert_eq!(repo.at("fs:/b").await.unwrap(), Some(row.clone()));
        assert_eq!(repo.get(id).await.unwrap(), Some(row));
        assert_eq!(repo.get(Uuid::now_v7()).await.unwrap(), None);
    }

    async fn assigning_a_location_replaces_the_store_recorded_there(pool: Pool) {
        let repo = SqlxStoreIdentityRepo::new(pool);
        let (old, new, elsewhere) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        repo.assign("fs:/a", old).await.unwrap();
        repo.assign("fs:/b", elsewhere).await.unwrap();
        assert!(repo.complete_open(old, None, open(1)).await.unwrap());

        repo.assign("fs:/a", new).await.unwrap();
        let row = repo.at("fs:/a").await.unwrap().unwrap();
        assert_eq!((row.id, row.last_open), (new, None));
        assert_eq!(repo.get(old).await.unwrap(), None);
        assert!(repo.get(elsewhere).await.unwrap().is_some());
    }

    async fn an_open_completes_only_over_the_open_it_follows(pool: Pool) {
        let repo = SqlxStoreIdentityRepo::new(pool);
        let id = Uuid::now_v7();
        repo.assign("fs:/a", id).await.unwrap();
        let (first, second, late) = (open(1), open(2), open(2));

        assert!(!repo.complete_open(id, Some(first), second).await.unwrap());
        assert!(repo.complete_open(id, None, first).await.unwrap());
        assert!(!repo.complete_open(id, None, late).await.unwrap());
        assert!(repo.complete_open(id, Some(first), second).await.unwrap());
        assert!(
            !repo.complete_open(id, Some(first), late).await.unwrap(),
            "the loser of a race does not overwrite the winner"
        );
        assert_eq!(repo.get(id).await.unwrap().unwrap().last_open, Some(second));
        assert!(
            !repo
                .complete_open(Uuid::now_v7(), None, first)
                .await
                .unwrap()
        );
    }
}
