//! Store identity (adr/0061): this database's own id, and the last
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
    /// Record `id` as the store at `location`, never yet opened, unless one
    /// is recorded there, and return whichever is.
    async fn insert_or_get(&self, location: &str, id: Uuid) -> Result<StoreRow, DbError>;
    /// Record `id` as the store at `location`, never yet opened and claimed
    /// by `claim`, replacing whatever was recorded there.
    async fn replace(&self, location: &str, id: Uuid, claim: Uuid) -> Result<(), DbError>;
    /// Record that store `id` is now found at `location`.
    async fn relocate(&self, id: Uuid, location: &str) -> Result<(), DbError>;
    /// Claim the right to open `id`, unless a claim made after
    /// `stale_before` holds it. Returns whether `claim` now holds it.
    async fn claim(&self, id: Uuid, claim: Uuid, stale_before: Timestamp) -> Result<bool, DbError>;
    /// Record `open` as the last completed open of `id` while `claim` holds
    /// it. Returns whether it did.
    async fn complete_open(
        &self,
        id: Uuid,
        claim: Uuid,
        open: StoreOpenRow,
    ) -> Result<bool, DbError>;
    /// Give up `claim`, if it still holds `id`.
    async fn release(&self, id: Uuid, claim: Uuid) -> Result<(), DbError>;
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
    async fn insert_or_get(&self, location: &str, id: Uuid) -> Result<StoreRow, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO stores (id, location, created_at) VALUES ($1, $2, $3)
             ON CONFLICT (location) DO NOTHING"
        )
        .bind(id.to_string())
        .bind(location)
        .bind(SqlTimestamp(Timestamp::now()))
        .execute(p)
        .await
        .map(drop))
        .map_err(|e| DbError::from_sqlx(E, id.to_string(), e))?;
        self.at(location).await?.ok_or_else(|| DbError::InvalidRow {
            entity: E,
            source: format!("no store at {location} after insert").into(),
        })
    }

    #[instrument(skip(self))]
    async fn replace(&self, location: &str, id: Uuid, claim: Uuid) -> Result<(), DbError> {
        let now = SqlTimestamp(Timestamp::now());
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            sqlx::query("DELETE FROM stores WHERE location = $1")
                .bind(location)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO stores (id, location, claim_id, claimed_at, created_at)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(id.to_string())
            .bind(location)
            .bind(claim.to_string())
            .bind(now)
            .bind(now)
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
    async fn claim(&self, id: Uuid, claim: Uuid, stale_before: Timestamp) -> Result<bool, DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE stores SET claim_id = $1, claimed_at = $2
             WHERE id = $3 AND (claim_id IS NULL OR claimed_at < $4)"
        )
        .bind(claim.to_string())
        .bind(SqlTimestamp(Timestamp::now()))
        .bind(id.to_string())
        .bind(SqlTimestamp(stale_before))
        .execute(p)
        .await?
        .rows_affected());
        Ok(affected == 1)
    }

    #[instrument(skip(self))]
    async fn complete_open(
        &self,
        id: Uuid,
        claim: Uuid,
        open: StoreOpenRow,
    ) -> Result<bool, DbError> {
        let sequence = i64::try_from(open.sequence).map_err(|e| DbError::InvalidRow {
            entity: E,
            source: Box::new(e),
        })?;
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE stores SET open_sequence = $1, open_id = $2, opened_at = $3
             WHERE id = $4 AND claim_id = $5"
        )
        .bind(sequence)
        .bind(open.id.to_string())
        .bind(SqlTimestamp(Timestamp::now()))
        .bind(id.to_string())
        .bind(claim.to_string())
        .execute(p)
        .await?
        .rows_affected());
        Ok(affected == 1)
    }

    #[instrument(skip(self))]
    async fn release(&self, id: Uuid, claim: Uuid) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "UPDATE stores SET claim_id = NULL, claimed_at = NULL
             WHERE id = $1 AND claim_id = $2"
        )
        .bind(id.to_string())
        .bind(claim.to_string())
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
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
        the_first_store_recorded_at_a_location_stays,
        replacing_a_store_forgets_its_opens_and_claims_the_new_one,
        one_claim_holds_a_store_until_released_or_stale,
        an_open_completes_only_under_the_claim_that_holds_the_store,
    );

    fn open(sequence: u64) -> StoreOpenRow {
        StoreOpenRow {
            sequence,
            id: Uuid::now_v7(),
        }
    }

    /// Before any claim these tests make.
    fn never_stale() -> Timestamp {
        Timestamp::from_second(1_700_000_000).unwrap()
    }

    /// After every claim these tests make.
    fn all_stale() -> Timestamp {
        Timestamp::from_second(7_000_000_000).unwrap()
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
        let mut row = StoreRow {
            id,
            location: "fs:/a".into(),
            last_open: None,
        };
        assert_eq!(repo.insert_or_get("fs:/a", id).await.unwrap(), row);
        assert_eq!(repo.at("fs:/a").await.unwrap(), Some(row.clone()));

        repo.relocate(id, "fs:/b").await.unwrap();
        row.location = "fs:/b".into();
        assert_eq!(repo.at("fs:/a").await.unwrap(), None);
        assert_eq!(repo.at("fs:/b").await.unwrap(), Some(row.clone()));
        assert_eq!(repo.get(id).await.unwrap(), Some(row));
        assert_eq!(repo.get(Uuid::now_v7()).await.unwrap(), None);
    }

    async fn the_first_store_recorded_at_a_location_stays(pool: Pool) {
        let repo = SqlxStoreIdentityRepo::new(pool);
        let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
        repo.insert_or_get("fs:/a", first).await.unwrap();
        let kept = repo.insert_or_get("fs:/a", second).await.unwrap();
        assert_eq!(kept.id, first);
        assert_eq!(repo.get(second).await.unwrap(), None);
    }

    async fn replacing_a_store_forgets_its_opens_and_claims_the_new_one(pool: Pool) {
        let repo = SqlxStoreIdentityRepo::new(pool);
        let (old, new, elsewhere) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let (opener, replacer) = (Uuid::now_v7(), Uuid::now_v7());
        repo.insert_or_get("fs:/a", old).await.unwrap();
        repo.insert_or_get("fs:/b", elsewhere).await.unwrap();
        assert!(repo.claim(old, opener, never_stale()).await.unwrap());
        assert!(repo.complete_open(old, opener, open(1)).await.unwrap());

        repo.replace("fs:/a", new, replacer).await.unwrap();
        let row = repo.at("fs:/a").await.unwrap().unwrap();
        assert_eq!((row.id, row.last_open), (new, None));
        assert_eq!(repo.get(old).await.unwrap(), None);
        assert!(repo.get(elsewhere).await.unwrap().is_some());
        assert!(!repo.claim(new, opener, never_stale()).await.unwrap());
        assert!(repo.complete_open(new, replacer, open(1)).await.unwrap());
        assert!(!repo.complete_open(old, opener, open(2)).await.unwrap());
    }

    async fn one_claim_holds_a_store_until_released_or_stale(pool: Pool) {
        let repo = SqlxStoreIdentityRepo::new(pool);
        let (id, a, b) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        assert!(!repo.claim(id, a, never_stale()).await.unwrap());
        repo.insert_or_get("fs:/a", id).await.unwrap();
        assert!(repo.claim(id, a, never_stale()).await.unwrap());
        assert!(!repo.claim(id, b, never_stale()).await.unwrap());
        repo.release(id, b).await.unwrap();
        assert!(!repo.claim(id, b, never_stale()).await.unwrap());
        repo.release(id, a).await.unwrap();
        assert!(repo.claim(id, b, never_stale()).await.unwrap());
        assert!(repo.claim(id, a, all_stale()).await.unwrap());
    }

    async fn an_open_completes_only_under_the_claim_that_holds_the_store(pool: Pool) {
        let repo = SqlxStoreIdentityRepo::new(pool);
        let (id, a, b) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        repo.insert_or_get("fs:/a", id).await.unwrap();
        let (first, late) = (open(1), open(2));
        assert!(!repo.complete_open(id, a, first).await.unwrap());
        assert!(repo.claim(id, a, never_stale()).await.unwrap());
        assert!(repo.complete_open(id, a, first).await.unwrap());
        assert!(repo.claim(id, b, all_stale()).await.unwrap());
        assert!(
            !repo.complete_open(id, a, late).await.unwrap(),
            "a claim another process took over completes nothing"
        );
        assert_eq!(repo.get(id).await.unwrap().unwrap().last_open, Some(first));
    }
}
