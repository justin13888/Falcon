//! CLIP embeddings of thumbnails (adr/0081), which events are searched by in
//! words. The database holds them as they are given: sealing one is the
//! caller's.

use async_trait::async_trait;
use falcon_core::{CameraId, StillId, StillRow};
use jiff::Timestamp;
use sqlx::encode::Encode;
use sqlx::types::Type;
use sqlx::{Database, QueryBuilder};
use tracing::instrument;
use uuid::Uuid;

use super::still::{row_to_still, select};
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

const E: &str = "still_embedding";

/// Where a walk over thumbnails, newest first, has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbnailCursor {
    pub started_at: Timestamp,
    pub id: StillId,
}

impl From<&StillRow> for ThumbnailCursor {
    fn from(still: &StillRow) -> Self {
        Self {
            started_at: still.started_at,
            id: still.id,
        }
    }
}

/// Which thumbnails' embeddings to list. Every field is optional.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmbeddingFilter {
    /// Only these cameras'; an empty set matches nothing.
    pub cameras: Option<Vec<CameraId>>,
    /// Only thumbnails taken at or after this instant.
    pub since: Option<Timestamp>,
    /// Only thumbnails taken before this instant.
    pub until: Option<Timestamp>,
}

/// A thumbnail's embedding, as it was stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StillEmbedding {
    pub still_id: StillId,
    pub camera_id: CameraId,
    /// When the thumbnail was taken.
    pub started_at: Timestamp,
    pub embedding: Vec<u8>,
}

impl From<&StillEmbedding> for ThumbnailCursor {
    fn from(row: &StillEmbedding) -> Self {
        Self {
            started_at: row.started_at,
            id: row.still_id,
        }
    }
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait EmbeddingRepo: Send + Sync + 'static {
    /// Thumbnails that `model` has not embedded yet, newest first, from
    /// `after` on.
    async fn list_missing(
        &self,
        model: &str,
        after: Option<ThumbnailCursor>,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError>;
    /// Store a still's embedding by `model`, in place of any it has, or
    /// with `None` that `model` cannot embed it. `false` when the still is
    /// gone, and nothing is stored.
    async fn put(
        &self,
        still: StillId,
        model: &str,
        embedding: Option<Vec<u8>>,
    ) -> Result<bool, DbError>;
    /// The embeddings by `model` that `filter` passes, newest thumbnail
    /// first, from `after` on.
    async fn list(
        &self,
        model: &str,
        filter: &EmbeddingFilter,
        after: Option<ThumbnailCursor>,
        limit: u32,
    ) -> Result<Vec<StillEmbedding>, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxEmbeddingRepo {
    pool: Pool,
}

impl SqlxEmbeddingRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// End a query over `stills s` with one page of the walk.
pub(super) fn push_page<DB>(q: &mut QueryBuilder<DB>, after: Option<ThumbnailCursor>, limit: u32)
where
    DB: Database,
    String: for<'t> Encode<'t, DB> + Type<DB>,
    SqlTimestamp: for<'t> Encode<'t, DB> + Type<DB>,
    i64: for<'t> Encode<'t, DB> + Type<DB>,
{
    if let Some(after) = after {
        q.push(" AND (s.started_at, s.id) < (")
            .push_bind(SqlTimestamp(after.started_at))
            .push(", ")
            .push_bind(after.id.to_string())
            .push(")");
    }
    q.push(" ORDER BY s.started_at DESC, s.id DESC LIMIT ")
        .push_bind(i64::from(limit));
}

/// The query of [`EmbeddingRepo::list`].
fn push_list<DB>(
    q: &mut QueryBuilder<DB>,
    model: &str,
    filter: &EmbeddingFilter,
    after: Option<ThumbnailCursor>,
    limit: u32,
) where
    DB: Database,
    String: for<'t> Encode<'t, DB> + Type<DB>,
    SqlTimestamp: for<'t> Encode<'t, DB> + Type<DB>,
    i64: for<'t> Encode<'t, DB> + Type<DB>,
{
    q.push(
        "SELECT s.id, s.camera_id, s.started_at, e.embedding
         FROM stills s JOIN still_embeddings e ON e.still_id = s.id
         WHERE s.kind = 'thumbnail' AND e.embedding IS NOT NULL AND e.model = ",
    )
    .push_bind(model.to_owned());
    match filter.cameras.as_deref() {
        None => {}
        Some([]) => {
            q.push(" AND 1 = 0");
        }
        Some(cameras) => {
            // COALESCE keeps the planner off the index on camera_id, from
            // which it would sort every thumbnail anew for each page.
            q.push(" AND COALESCE(s.camera_id, '') IN (");
            let mut list = q.separated(", ");
            for camera in cameras {
                list.push_bind(camera.to_string());
            }
            q.push(")");
        }
    }
    if let Some(since) = filter.since {
        q.push(" AND s.started_at >= ")
            .push_bind(SqlTimestamp(since));
    }
    if let Some(until) = filter.until {
        q.push(" AND s.started_at < ")
            .push_bind(SqlTimestamp(until));
    }
    push_page(q, after, limit);
}

#[async_trait]
impl EmbeddingRepo for SqlxEmbeddingRepo {
    #[instrument(skip(self))]
    async fn list_missing(
        &self,
        model: &str,
        after: Option<ThumbnailCursor>,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError> {
        on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(select!(
                "WHERE s.kind = 'thumbnail'
                   AND NOT EXISTS (SELECT 1 FROM still_embeddings e
                                   WHERE e.still_id = s.id AND e.model = "
            ));
            q.push_bind(model.to_owned()).push(")");
            push_page(&mut q, after, limit);
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_still)
                .collect()
        })
    }

    #[instrument(skip(self, embedding), fields(still_id = %still))]
    async fn put(
        &self,
        still: StillId,
        model: &str,
        embedding: Option<Vec<u8>>,
    ) -> Result<bool, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO still_embeddings (still_id, model, embedding)
             SELECT id, $2, $3 FROM stills WHERE id = $1
             ON CONFLICT (still_id) DO UPDATE
             SET model = excluded.model, embedding = excluded.embedding",
        )
        .bind(still.to_string())
        .bind(model)
        .bind(embedding)
        .execute(p)
        .await?
        .rows_affected())
            > 0)
    }

    #[instrument(skip(self, filter))]
    async fn list(
        &self,
        model: &str,
        filter: &EmbeddingFilter,
        after: Option<ThumbnailCursor>,
        limit: u32,
    ) -> Result<Vec<StillEmbedding>, DbError> {
        on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new("");
            push_list(&mut q, model, filter, after, limit);
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_embedding)
                .collect()
        })
    }
}

fn row_to_embedding(row: &impl DbRow) -> Result<StillEmbedding, DbError> {
    let uuid = |column: &str| -> Result<Uuid, DbError> {
        Uuid::parse_str(&row.column::<String>(column)?).map_err(|e| DbError::InvalidRow {
            entity: E,
            source: format!("invalid {column}: {e}").into(),
        })
    };
    Ok(StillEmbedding {
        still_id: StillId::from_uuid(uuid("id")?),
        camera_id: CameraId::from_uuid(uuid("camera_id")?),
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        embedding: row.column("embedding")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::StillKind;
    use jiff::SignedDuration;

    use super::*;
    use crate::repositories::{SqlxStillRepo, StillRepo};
    use crate::testing::contract_tests;

    contract_tests!(
        a_thumbnail_is_missing_until_it_is_embedded,
        embeddings_are_listed_newest_first_and_filtered,
        an_embedding_goes_with_its_still,
    );

    const MODEL: &str = "a1";

    fn at(minutes: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000).unwrap() + SignedDuration::from_mins(minutes)
    }

    async fn still(pool: &Pool, camera_id: CameraId, kind: StillKind, minutes: i64) -> StillRow {
        let id = StillId::new();
        let row = StillRow {
            id,
            camera_id,
            kind,
            review_item_id: None,
            label: None,
            started_at: at(minutes),
            ended_at: at(minutes),
            width: 320,
            height: 180,
            tiles: None,
            storage_key: StillRow::key(camera_id, id),
            size_bytes: 1,
        };
        SqlxStillRepo::new(pool.clone()).insert(&row).await.unwrap();
        row
    }

    async fn missing(repo: &SqlxEmbeddingRepo, model: &str) -> Vec<StillId> {
        let rows = repo.list_missing(model, None, 10).await.unwrap();
        rows.into_iter().map(|r| r.id).collect()
    }

    async fn a_thumbnail_is_missing_until_it_is_embedded(pool: Pool) {
        let repo = SqlxEmbeddingRepo::new(pool.clone());
        let camera = CameraId::new();
        let old = still(&pool, camera, StillKind::Thumbnail, 0).await;
        // Two at one instant, told apart by id.
        let new = still(&pool, camera, StillKind::Thumbnail, 5).await;
        let twin = still(&pool, camera, StillKind::Thumbnail, 5).await;
        still(&pool, camera, StillKind::Snapshot, 6).await;
        still(&pool, camera, StillKind::Preview, 7).await;

        let mut after = None;
        for expected in [&twin, &new, &old] {
            let page = repo.list_missing(MODEL, after, 1).await.unwrap();
            assert_eq!(page.first(), Some(expected));
            after = page.first().map(Into::into);
        }
        assert!(repo.list_missing(MODEL, after, 1).await.unwrap().is_empty());

        assert!(repo.put(new.id, MODEL, Some(vec![1, 2])).await.unwrap());
        // One that cannot be embedded is not asked for again.
        assert!(repo.put(twin.id, MODEL, None).await.unwrap());
        assert_eq!(missing(&repo, MODEL).await, [old.id]);
        assert_eq!(
            missing(&repo, "b2").await,
            [twin.id, new.id, old.id],
            "another model has embedded none"
        );
    }

    async fn embeddings_are_listed_newest_first_and_filtered(pool: Pool) {
        let repo = SqlxEmbeddingRepo::new(pool.clone());
        let (a, b) = (CameraId::new(), CameraId::new());
        let mut ids = Vec::new();
        for (camera, minutes) in [(a, 0), (b, 5), (a, 10)] {
            let row = still(&pool, camera, StillKind::Thumbnail, minutes).await;
            let bytes = u8::try_from(minutes).unwrap();
            assert!(repo.put(row.id, MODEL, Some(vec![bytes])).await.unwrap());
            ids.insert(0, row.id);
        }
        let [newest, middle, oldest] = ids.as_slice() else {
            unreachable!()
        };
        let unreadable = still(&pool, a, StillKind::Thumbnail, 11).await;
        repo.put(unreadable.id, MODEL, None).await.unwrap();
        let other = still(&pool, a, StillKind::Thumbnail, 12).await;
        repo.put(other.id, "b2", Some(vec![9])).await.unwrap();

        let list = async |filter: EmbeddingFilter| -> Vec<StillId> {
            let rows = repo.list(MODEL, &filter, None, 10).await.unwrap();
            rows.into_iter().map(|r| r.still_id).collect()
        };
        assert_eq!(list(EmbeddingFilter::default()).await, ids);
        let cameras = |cameras: &[CameraId]| EmbeddingFilter {
            cameras: Some(cameras.to_vec()),
            ..EmbeddingFilter::default()
        };
        assert_eq!(list(cameras(&[a])).await, [*newest, *oldest]);
        assert_eq!(list(cameras(&[a, b])).await, ids);
        assert!(list(cameras(&[])).await.is_empty());
        let within = EmbeddingFilter {
            since: Some(at(5)),
            until: Some(at(10)),
            ..EmbeddingFilter::default()
        };
        assert_eq!(list(within).await, [*middle]);

        let everything = EmbeddingFilter::default();
        let first = repo.list(MODEL, &everything, None, 1).await.unwrap();
        let first = first.first().unwrap();
        assert_eq!(
            *first,
            StillEmbedding {
                still_id: *newest,
                camera_id: a,
                started_at: at(10),
                embedding: vec![10],
            }
        );
        let rest = repo
            .list(MODEL, &everything, Some(first.into()), 10)
            .await
            .unwrap();
        let rest: Vec<StillId> = rest.iter().map(|r| r.still_id).collect();
        assert_eq!(rest, [*middle, *oldest]);
        // Embedded anew by another model, it is that one's alone.
        repo.put(*middle, "b2", Some(vec![7])).await.unwrap();
        assert_eq!(list(everything).await, [*newest, *oldest]);
    }

    async fn an_embedding_goes_with_its_still(pool: Pool) {
        let repo = SqlxEmbeddingRepo::new(pool.clone());
        let stills = SqlxStillRepo::new(pool.clone());
        let row = still(&pool, CameraId::new(), StillKind::Thumbnail, 0).await;
        repo.put(row.id, MODEL, Some(vec![1])).await.unwrap();
        stills.delete(row.id).await.unwrap();
        let count: i64 = on_pool!(pool, |p| sqlx::query_scalar(
            "SELECT COUNT(*) FROM still_embeddings"
        )
        .fetch_one(p)
        .await
        .unwrap());
        assert_eq!(count, 0);
        assert!(!repo.put(row.id, MODEL, Some(vec![1])).await.unwrap());
    }

    /// Each page is read off the index, whatever the filter, so a search
    /// costs one walk and not a sort of everything per page.
    #[tokio::test]
    async fn a_page_is_never_sorted() {
        let db = crate::testing::TestDb::sqlite().await;
        let after = ThumbnailCursor {
            started_at: at(0),
            id: StillId::new(),
        };
        for cameras in [None, Some(vec![CameraId::new(), CameraId::new()])] {
            let filter = EmbeddingFilter {
                cameras,
                since: Some(at(-60)),
                until: Some(at(60)),
            };
            let mut q = QueryBuilder::<sqlx::Sqlite>::new("EXPLAIN QUERY PLAN ");
            push_list(&mut q, MODEL, &filter, Some(after), 10);
            let rows = q.build().fetch_all(db.pool.sqlite()).await.unwrap();
            let plan: Vec<String> = rows
                .iter()
                .map(|row| sqlx::Row::get(row, "detail"))
                .collect();
            let plan = plan.join("; ");
            assert!(plan.contains("idx_stills_thumbnail_time"), "{plan}");
            assert!(!plan.contains("TEMP B-TREE"), "{plan}");
        }
    }
}
