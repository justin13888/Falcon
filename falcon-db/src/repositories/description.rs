//! What thumbnails show, in a sentence each (adr/0083). The database holds
//! the text as it is given: sealing it is the caller's.

use async_trait::async_trait;
use falcon_core::{CameraId, ReviewItemId, StillId, StillRow};
use sqlx::QueryBuilder;
use tracing::instrument;
use uuid::Uuid;

use super::embedding::{ThumbnailCursor, push_page};
use super::review::push_any_of;
use super::still::{row_to_still, select};
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;

const E: &str = "still_description";

/// A review item's description, as it was stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StillDescription {
    /// The thumbnail it was made from.
    pub still_id: StillId,
    pub camera_id: CameraId,
    pub review_item_id: ReviewItemId,
    pub description: Vec<u8>,
}

#[async_trait]
pub trait DescriptionRepo: Send + Sync + 'static {
    /// Review items' thumbnails that have not been described yet, newest
    /// first, from `after` on.
    async fn list_missing(
        &self,
        after: Option<ThumbnailCursor>,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError>;
    /// Store a still's description in place of any it has, or with `None`
    /// that there is nothing to say of it. `false` when the still is gone,
    /// and nothing is stored.
    async fn put(&self, still: StillId, description: Option<Vec<u8>>) -> Result<bool, DbError>;
    /// The descriptions `items` have, in no order: one at most for each, by
    /// its newest thumbnail that has one.
    async fn for_items(&self, items: &[ReviewItemId]) -> Result<Vec<StillDescription>, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxDescriptionRepo {
    pool: Pool,
}

impl SqlxDescriptionRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl DescriptionRepo for SqlxDescriptionRepo {
    #[instrument(skip(self))]
    async fn list_missing(
        &self,
        after: Option<ThumbnailCursor>,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError> {
        on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(select!(
                "WHERE s.kind = 'thumbnail' AND s.review_item_id IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM still_descriptions d
                                   WHERE d.still_id = s.id)"
            ));
            push_page(&mut q, after, limit);
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_still)
                .collect()
        })
    }

    #[instrument(skip(self, description), fields(still_id = %still))]
    async fn put(&self, still: StillId, description: Option<Vec<u8>>) -> Result<bool, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO still_descriptions (still_id, description)
             SELECT id, $2 FROM stills WHERE id = $1
             ON CONFLICT (still_id) DO UPDATE SET description = excluded.description",
        )
        .bind(still.to_string())
        .bind(description)
        .execute(p)
        .await?
        .rows_affected())
            > 0)
    }

    #[instrument(skip(self, items), fields(items = items.len()))]
    async fn for_items(&self, items: &[ReviewItemId]) -> Result<Vec<StillDescription>, DbError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut found: Vec<StillDescription> = on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(
                "SELECT s.id, s.camera_id, s.review_item_id, d.description
                 FROM stills s JOIN still_descriptions d ON d.still_id = s.id
                 WHERE s.kind = 'thumbnail' AND d.description IS NOT NULL",
            );
            push_any_of(
                &mut q,
                "s.review_item_id",
                items.iter().map(ToString::to_string),
            );
            q.push(" ORDER BY s.review_item_id, s.started_at DESC, s.id DESC");
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_description)
                .collect::<Result<_, DbError>>()
        })?;
        found.dedup_by_key(|d| d.review_item_id);
        Ok(found)
    }
}

fn row_to_description(row: &impl DbRow) -> Result<StillDescription, DbError> {
    let uuid = |column: &str| -> Result<Uuid, DbError> {
        Uuid::parse_str(&row.column::<String>(column)?).map_err(|e| DbError::InvalidRow {
            entity: E,
            source: format!("invalid {column}: {e}").into(),
        })
    };
    Ok(StillDescription {
        still_id: StillId::from_uuid(uuid("id")?),
        camera_id: CameraId::from_uuid(uuid("camera_id")?),
        review_item_id: ReviewItemId::from_uuid(uuid("review_item_id")?),
        description: row.column("description")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::StillKind;
    use jiff::{SignedDuration, Timestamp};

    use super::*;
    use crate::repositories::{SqlxStillRepo, StillRepo};
    use crate::testing::contract_tests;

    contract_tests!(
        a_thumbnail_is_missing_until_it_is_described,
        a_review_item_has_one_description,
        a_description_goes_with_its_still,
    );

    async fn still(
        pool: &Pool,
        item: Option<ReviewItemId>,
        kind: StillKind,
        minutes: i64,
    ) -> StillRow {
        let (id, camera_id) = (StillId::new(), CameraId::new());
        let at =
            Timestamp::from_second(1_800_000_000).unwrap() + SignedDuration::from_mins(minutes);
        let row = StillRow {
            id,
            camera_id,
            kind,
            review_item_id: item,
            label: None,
            started_at: at,
            ended_at: at,
            width: 320,
            height: 180,
            tiles: None,
            storage_key: StillRow::key(camera_id, id),
            size_bytes: 1,
        };
        SqlxStillRepo::new(pool.clone()).insert(&row).await.unwrap();
        row
    }

    async fn a_thumbnail_is_missing_until_it_is_described(pool: Pool) {
        let repo = SqlxDescriptionRepo::new(pool.clone());
        let item = || Some(ReviewItemId::new());
        let old = still(&pool, item(), StillKind::Thumbnail, 0).await;
        let new = still(&pool, item(), StillKind::Thumbnail, 5).await;
        still(&pool, item(), StillKind::Snapshot, 6).await;
        still(&pool, None, StillKind::Preview, 7).await;
        still(&pool, None, StillKind::Thumbnail, 8).await;

        let first = repo.list_missing(None, 1).await.unwrap();
        assert_eq!(first, std::slice::from_ref(&new));
        let after = first.first().map(Into::into);
        let rest = repo.list_missing(after, 10).await.unwrap();
        assert_eq!(rest, std::slice::from_ref(&old));

        assert!(repo.put(new.id, Some(b"a dog".into())).await.unwrap());
        // One there is nothing to say of is not asked for again.
        assert!(repo.put(old.id, None).await.unwrap());
        assert!(repo.list_missing(None, 10).await.unwrap().is_empty());
    }

    async fn a_review_item_has_one_description(pool: Pool) {
        let repo = SqlxDescriptionRepo::new(pool.clone());
        let [a, b, c] = std::array::from_fn(|_| ReviewItemId::new());
        let old = still(&pool, Some(a), StillKind::Thumbnail, 0).await;
        let new = still(&pool, Some(a), StillKind::Thumbnail, 1).await;
        let other = still(&pool, Some(b), StillKind::Thumbnail, 2).await;
        let nothing = still(&pool, Some(c), StillKind::Thumbnail, 3).await;
        for (row, text) in [(&old, "old"), (&new, "first"), (&new, "new"), (&other, "b")] {
            assert!(repo.put(row.id, Some(text.into())).await.unwrap());
        }
        repo.put(nothing.id, None).await.unwrap();

        let mut found = repo.for_items(&[a, b, c]).await.unwrap();
        found.sort_by_key(|d| d.description.clone());
        let expected =
            [(&other, b, "b"), (&new, a, "new")].map(|(row, item, text)| StillDescription {
                still_id: row.id,
                camera_id: row.camera_id,
                review_item_id: item,
                description: text.into(),
            });
        assert_eq!(found, expected);
        assert_eq!(repo.for_items(&[b]).await.unwrap().len(), 1);
        assert!(repo.for_items(&[c]).await.unwrap().is_empty());
        assert!(repo.for_items(&[]).await.unwrap().is_empty());
    }

    async fn a_description_goes_with_its_still(pool: Pool) {
        let repo = SqlxDescriptionRepo::new(pool.clone());
        let item = ReviewItemId::new();
        let row = still(&pool, Some(item), StillKind::Thumbnail, 0).await;
        repo.put(row.id, Some(b"a dog".into())).await.unwrap();
        SqlxStillRepo::new(pool.clone())
            .delete(row.id)
            .await
            .unwrap();
        let count: i64 = on_pool!(pool, |p| sqlx::query_scalar(
            "SELECT COUNT(*) FROM still_descriptions"
        )
        .fetch_one(p)
        .await
        .unwrap());
        assert_eq!(count, 0);
        assert!(!repo.put(row.id, Some(b"a dog".into())).await.unwrap());
    }
}
