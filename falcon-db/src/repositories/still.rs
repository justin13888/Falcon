//! Still frames (adr/0065): one row per stored JPEG. A row names its
//! object, so it is written before the object and deleted after it.

use async_trait::async_trait;
use falcon_core::{CameraId, ReviewItemId, StillId, StillKind, StillRow};
use jiff::Timestamp;
use sqlx::encode::Encode;
use sqlx::types::Type;
use sqlx::{Database, QueryBuilder};
use tracing::instrument;
use uuid::Uuid;

use super::hold::held;
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

const E: &str = "still";

/// Which stills to list. Every field is optional; none lists all.
#[derive(Debug, Clone, Default)]
pub struct StillFilter {
    pub camera_id: Option<CameraId>,
    pub kind: Option<StillKind>,
    pub review_item_id: Option<ReviewItemId>,
    /// Only stills that end at or after this instant.
    pub since: Option<Timestamp>,
    /// Only stills that start before this instant.
    pub until: Option<Timestamp>,
    /// Only these cameras' stills: the cameras a caller is granted
    /// (adr/0005). `None` is every camera; an empty set matches nothing.
    pub cameras: Option<Vec<CameraId>>,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait StillRepo: Send + Sync + 'static {
    async fn insert(&self, still: &StillRow) -> Result<(), DbError>;
    async fn get(&self, id: StillId) -> Result<Option<StillRow>, DbError>;
    /// Newest first.
    async fn list(
        &self,
        filter: &StillFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<StillRow>, DbError>;
    /// The camera's snapshots and thumbnails that ended before
    /// `ended_before` and no retention hold pins (adr/0066), oldest first:
    /// retention's feed for their day window. A hold pins the stills of its
    /// review item and those its span touches.
    async fn list_event_stills(
        &self,
        camera_id: CameraId,
        ended_before: Timestamp,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError>;
    /// Whether a retention hold pins the still now.
    async fn is_held(&self, id: StillId) -> Result<bool, DbError>;
    /// Previews that ended before `ended_before` whose camera has no
    /// footage left from their time, oldest first.
    async fn list_previews_without_footage(
        &self,
        ended_before: Timestamp,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError>;
    /// Stills that ended before `ended_before` of cameras since deleted.
    async fn list_without_camera(
        &self,
        ended_before: Timestamp,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError>;
    /// Delete a still's row. Deleting a missing one is no error.
    async fn delete(&self, id: StillId) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxStillRepo {
    pool: Pool,
}

impl SqlxStillRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// A `SELECT` of every column of `stills s`, ending in `$tail`: a literal,
/// as sqlx accepts only static query text.
macro_rules! select {
    ($tail:literal) => {
        concat!(
            "SELECT s.id, s.camera_id, s.kind, s.review_item_id, s.label, s.started_at,
                    s.ended_at, s.width, s.height, s.tiles_json, s.storage_key, s.size_bytes
             FROM stills s ",
            $tail
        )
    };
}
pub(super) use select;

/// Whether an active hold pins the still `s`, as SQL. A held item's own
/// stills are pinned by name too: a frame's time and the item's may differ
/// by a moment.
macro_rules! held_still {
    ($now:literal) => {
        concat!(
            "(EXISTS (SELECT 1 FROM retention_holds i
                      WHERE i.review_item_id = s.review_item_id) OR ",
            held!("s", $now),
            ")"
        )
    };
}

#[async_trait]
impl StillRepo for SqlxStillRepo {
    #[instrument(skip(self, still), fields(still_id = %still.id, kind = still.kind.as_str()))]
    async fn insert(&self, still: &StillRow) -> Result<(), DbError> {
        let tiles = still
            .tiles
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| invalid("tiles", e))?;
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO stills
             (id, camera_id, kind, review_item_id, label, started_at, ended_at,
              width, height, tiles_json, storage_key, size_bytes)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(still.id.to_string())
        .bind(still.camera_id.to_string())
        .bind(still.kind.as_str())
        .bind(still.review_item_id.map(|id| id.to_string()))
        .bind(still.label.as_deref())
        .bind(SqlTimestamp(still.started_at))
        .bind(SqlTimestamp(still.ended_at))
        .bind(i64::from(still.width))
        .bind(i64::from(still.height))
        .bind(tiles)
        .bind(&still.storage_key)
        .bind(i64::try_from(still.size_bytes).unwrap_or(i64::MAX))
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self), fields(still_id = %id))]
    async fn get(&self, id: StillId) -> Result<Option<StillRow>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(select!("WHERE s.id = $1"))
            .bind(id.to_string())
            .fetch_optional(p)
            .await?
            .as_ref()
            .map(row_to_still)
            .transpose())
    }

    #[instrument(skip(self, filter))]
    async fn list(
        &self,
        filter: &StillFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<StillRow>, DbError> {
        on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(select!("WHERE 1=1"));
            push_filter(&mut q, filter);
            q.push(" ORDER BY s.started_at DESC, s.id DESC LIMIT ")
                .push_bind(i64::from(limit));
            q.push(" OFFSET ").push_bind(i64::from(offset));
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_still)
                .collect()
        })
    }

    #[instrument(skip(self), fields(camera_id = %camera_id))]
    async fn list_event_stills(
        &self,
        camera_id: CameraId,
        ended_before: Timestamp,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            select!(
                "WHERE s.camera_id = $1 AND s.kind IN ('snapshot', 'thumbnail')
                   AND s.ended_at < $2 AND NOT "
            ),
            held_still!("$3"),
            " ORDER BY s.ended_at LIMIT $4"
        ))
        .bind(camera_id.to_string())
        .bind(SqlTimestamp(ended_before))
        .bind(SqlTimestamp(Timestamp::now()))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_still)
        .collect())
    }

    #[instrument(skip(self), fields(still_id = %id))]
    async fn is_held(&self, id: StillId) -> Result<bool, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT s.id FROM stills s WHERE s.id = $1 AND ",
            held_still!("$2")
        ))
        .bind(id.to_string())
        .bind(SqlTimestamp(Timestamp::now()))
        .fetch_optional(p)
        .await?
        .is_some()))
    }

    #[instrument(skip(self))]
    async fn list_previews_without_footage(
        &self,
        ended_before: Timestamp,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError> {
        // A camera's chunks follow one another, so the first to end after a
        // preview starts is the one that overlaps it if any does: one index
        // step per preview, however much footage came later. An open chunk
        // has no end yet and reaches now.
        on_pool!(self.pool, |p| sqlx::query(select!(
            "WHERE s.kind = 'preview' AND s.ended_at < $1
               AND NOT EXISTS (
                 SELECT 1 FROM chunks c
                 WHERE c.camera_id = s.camera_id AND c.state = 'open'
                   AND c.started_at <= s.ended_at)
               AND COALESCE((
                 SELECT c.started_at FROM chunks c
                 WHERE c.camera_id = s.camera_id AND c.state = 'sealed'
                   AND c.ended_at >= s.started_at
                 ORDER BY c.ended_at LIMIT 1) > s.ended_at, TRUE)
             ORDER BY s.ended_at LIMIT $2"
        ))
        .bind(SqlTimestamp(ended_before))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_still)
        .collect())
    }

    #[instrument(skip(self))]
    async fn list_without_camera(
        &self,
        ended_before: Timestamp,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(select!(
            "WHERE s.ended_at < $1
               AND NOT EXISTS (SELECT 1 FROM cameras c WHERE c.id = s.camera_id)
             ORDER BY s.ended_at LIMIT $2"
        ))
        .bind(SqlTimestamp(ended_before))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_still)
        .collect())
    }

    #[instrument(skip(self), fields(still_id = %id))]
    async fn delete(&self, id: StillId) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM stills WHERE id = $1"
        )
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }
}

fn push_filter<DB>(q: &mut QueryBuilder<DB>, filter: &StillFilter)
where
    DB: Database,
    String: for<'t> Encode<'t, DB> + Type<DB>,
    SqlTimestamp: for<'t> Encode<'t, DB> + Type<DB>,
{
    if let Some(camera) = filter.camera_id {
        q.push(" AND camera_id = ").push_bind(camera.to_string());
    }
    if let Some(cameras) = &filter.cameras {
        super::push_camera_set(q, cameras);
    }
    if let Some(kind) = filter.kind {
        q.push(" AND kind = ").push_bind(kind.as_str().to_owned());
    }
    if let Some(item) = filter.review_item_id {
        q.push(" AND review_item_id = ").push_bind(item.to_string());
    }
    if let Some(since) = filter.since {
        q.push(" AND ended_at >= ").push_bind(SqlTimestamp(since));
    }
    if let Some(until) = filter.until {
        q.push(" AND started_at < ").push_bind(SqlTimestamp(until));
    }
}

fn invalid(what: &str, e: impl std::fmt::Display) -> DbError {
    DbError::InvalidRow {
        entity: E,
        source: format!("invalid {what}: {e}").into(),
    }
}

pub(super) fn row_to_still(row: &impl DbRow) -> Result<StillRow, DbError> {
    let uuid = |column: &str, text: &str| Uuid::parse_str(text).map_err(|e| invalid(column, e));
    let pixels = |column: &str| -> Result<u32, DbError> {
        u32::try_from(row.column::<i64>(column)?).map_err(|e| invalid(column, e))
    };
    let kind: String = row.column("kind")?;
    Ok(StillRow {
        id: StillId::from_uuid(uuid("id", &row.column::<String>("id")?)?),
        camera_id: CameraId::from_uuid(uuid("camera_id", &row.column::<String>("camera_id")?)?),
        kind: StillKind::parse(&kind).ok_or_else(|| invalid("kind", &kind))?,
        review_item_id: row
            .column::<Option<String>>("review_item_id")?
            .map(|s| uuid("review_item_id", &s).map(ReviewItemId::from_uuid))
            .transpose()?,
        label: row.column("label")?,
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        ended_at: row.column::<SqlTimestamp>("ended_at")?.0,
        width: pixels("width")?,
        height: pixels("height")?,
        tiles: row
            .column::<Option<String>>("tiles_json")?
            .map(|s| serde_json::from_str(&s).map_err(|e| invalid("tiles_json", e)))
            .transpose()?,
        storage_key: row.column("storage_key")?,
        size_bytes: u64::try_from(row.column::<i64>("size_bytes")?)
            .map_err(|e| invalid("size_bytes", e))?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::{HoldId, PreviewTiles, RecordingId, ReviewItemRow, ReviewSeverity};
    use jiff::SignedDuration;

    use super::*;
    use crate::repositories::{
        CameraRepo, ChunkRepo, Hold, HoldRepo, RecordingRepo, ReviewRepo, SqlxCameraRepo,
        SqlxChunkRepo, SqlxHoldRepo, SqlxRecordingRepo, SqlxReviewRepo,
    };
    use crate::testing::contract_tests;
    use crate::types::{Chunk, ChunkState, ChunkTier};

    contract_tests!(
        a_still_round_trips_and_deletes,
        list_filters_and_orders_newest_first,
        event_stills_expire_by_camera_and_age,
        held_event_stills_do_not_expire,
        a_preview_lives_as_long_as_any_footage_it_overlaps,
        stills_of_a_deleted_camera_are_listed,
    );

    /// Minutes after a fixed instant.
    fn at(minutes: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000).unwrap() + SignedDuration::from_mins(minutes)
    }

    fn still(camera_id: CameraId, kind: StillKind, from: Timestamp, to: Timestamp) -> StillRow {
        let id = StillId::new();
        StillRow {
            id,
            camera_id,
            kind,
            review_item_id: None,
            label: None,
            started_at: from,
            ended_at: to,
            width: 640,
            height: 360,
            tiles: None,
            storage_key: StillRow::key(camera_id, id),
            size_bytes: 1234,
        }
    }

    fn ids(rows: Vec<StillRow>) -> Vec<StillId> {
        rows.into_iter().map(|r| r.id).collect()
    }

    async fn camera(pool: &Pool) -> CameraId {
        let id = CameraId::new();
        let now = at(0);
        SqlxCameraRepo::new(pool.clone())
            .create(&crate::types::Camera {
                id,
                name: id.to_string(),
                url: "rtsp://cam/stream".into(),
                transport: "tcp".into(),
                state: falcon_core::CameraState::Healthy,
                state_detail: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        id
    }

    async fn a_still_round_trips_and_deletes(pool: Pool) {
        let repo = SqlxStillRepo::new(pool);
        let camera = CameraId::new();
        let thumbnail = StillRow {
            review_item_id: Some(ReviewItemId::new()),
            label: Some("person".into()),
            ..still(camera, StillKind::Thumbnail, at(0), at(0))
        };
        let preview = StillRow {
            tiles: Some(PreviewTiles {
                columns: 6,
                width: 160,
                height: 90,
                offsets_ms: vec![0, 10_000, 20_050],
            }),
            ..still(camera, StillKind::Preview, at(0), at(5))
        };
        for row in [&thumbnail, &preview] {
            repo.insert(row).await.unwrap();
            assert_eq!(repo.get(row.id).await.unwrap().as_ref(), Some(row));
        }
        repo.delete(preview.id).await.unwrap();
        repo.delete(preview.id).await.unwrap();
        assert_eq!(repo.get(preview.id).await.unwrap(), None);
        assert!(repo.get(thumbnail.id).await.unwrap().is_some());
    }

    async fn list_filters_and_orders_newest_first(pool: Pool) {
        let repo = SqlxStillRepo::new(pool);
        let (a, b) = (CameraId::new(), CameraId::new());
        let item = ReviewItemId::new();
        let preview = still(a, StillKind::Preview, at(0), at(5));
        let snapshot = StillRow {
            review_item_id: Some(item),
            ..still(a, StillKind::Snapshot, at(3), at(3))
        };
        let other = still(b, StillKind::Snapshot, at(10), at(10));
        for row in [&preview, &snapshot, &other] {
            repo.insert(row).await.unwrap();
        }
        let list = |filter: StillFilter| {
            let repo = repo.clone();
            async move { ids(repo.list(&filter, 10, 0).await.unwrap()) }
        };
        assert_eq!(
            list(StillFilter::default()).await,
            [other.id, snapshot.id, preview.id]
        );
        let on_a = StillFilter {
            camera_id: Some(a),
            ..StillFilter::default()
        };
        assert_eq!(list(on_a.clone()).await, [snapshot.id, preview.id]);
        assert_eq!(
            list(StillFilter {
                kind: Some(StillKind::Snapshot),
                ..on_a.clone()
            })
            .await,
            [snapshot.id]
        );
        assert_eq!(
            list(StillFilter {
                review_item_id: Some(item),
                ..StillFilter::default()
            })
            .await,
            [snapshot.id]
        );
        // A preview is listed for any range it overlaps.
        assert_eq!(
            list(StillFilter {
                since: Some(at(4)),
                until: Some(at(10)),
                ..StillFilter::default()
            })
            .await,
            [preview.id]
        );
        assert_eq!(
            list(StillFilter {
                cameras: Some(vec![b]),
                ..StillFilter::default()
            })
            .await,
            [other.id]
        );
        assert!(
            list(StillFilter {
                cameras: Some(Vec::new()),
                ..StillFilter::default()
            })
            .await
            .is_empty()
        );
        assert_eq!(
            ids(repo.list(&StillFilter::default(), 1, 1).await.unwrap()),
            [snapshot.id]
        );
    }

    async fn event_stills_expire_by_camera_and_age(pool: Pool) {
        let repo = SqlxStillRepo::new(pool);
        let (a, b) = (CameraId::new(), CameraId::new());
        let old = still(a, StillKind::Snapshot, at(0), at(0));
        let older = still(a, StillKind::Thumbnail, at(-1), at(-1));
        let boundary = still(a, StillKind::Snapshot, at(5), at(5));
        let preview = still(a, StillKind::Preview, at(-9), at(-4));
        let elsewhere = still(b, StillKind::Snapshot, at(0), at(0));
        for row in [&old, &older, &boundary, &preview, &elsewhere] {
            repo.insert(row).await.unwrap();
        }
        let due = |limit| {
            let repo = repo.clone();
            async move { ids(repo.list_event_stills(a, at(5), limit).await.unwrap()) }
        };
        assert_eq!(due(10).await, [older.id, old.id]);
        assert_eq!(due(1).await, [older.id]);
    }

    /// A held event keeps its pictures (adr/0066), and so does a held range.
    async fn held_event_stills_do_not_expire(pool: Pool) {
        let repo = SqlxStillRepo::new(pool.clone());
        let holds = SqlxHoldRepo::new(pool.clone());
        let cam = camera(&pool).await;
        let item = ReviewItemRow {
            id: ReviewItemId::new(),
            camera_id: cam,
            severity: ReviewSeverity::Alert,
            started_at: at(0),
            ended_at: Some(at(1)),
            labels: vec!["person".into()],
            label_scores: std::collections::BTreeMap::new(),
            zones: Vec::new(),
            recording_id: None,
            segment_id: None,
            acknowledged_at: None,
            bookmarked_at: None,
            false_positive_at: None,
        };
        SqlxReviewRepo::new(pool).upsert(&item).await.unwrap();
        // The item's snapshot, a moment before the item, and a thumbnail of
        // another item, inside a held range.
        let early = at(0) - SignedDuration::from_millis(40);
        let named = StillRow {
            review_item_id: Some(item.id),
            ..still(cam, StillKind::Snapshot, early, early)
        };
        let ranged = still(cam, StillKind::Thumbnail, at(10), at(10));
        let free = still(cam, StillKind::Snapshot, at(20), at(20));
        for row in [&named, &ranged, &free] {
            repo.insert(row).await.unwrap();
        }
        let hold = |review_item_id, from, to| Hold {
            id: HoldId::new(),
            camera_id: cam,
            review_item_id,
            from,
            to: Some(to),
            created_by: "user:u".into(),
            created_at: at(0),
        };
        let on_item = hold(Some(item.id), at(0), at(1));
        let on_range = hold(None, at(9), at(11));
        for hold in [&on_item, &on_range] {
            holds.create(hold).await.unwrap();
        }
        let due = async || ids(repo.list_event_stills(cam, at(30), 9).await.unwrap());
        assert_eq!(due().await, [free.id]);
        assert!(repo.is_held(named.id).await.unwrap());
        assert!(repo.is_held(ranged.id).await.unwrap());
        assert!(!repo.is_held(free.id).await.unwrap());

        for hold in [on_item, on_range] {
            holds.delete(hold.id).await.unwrap();
        }
        assert_eq!(due().await, [named.id, ranged.id, free.id]);
    }

    /// Seed a chunk over `[from, to]`; `to` of `None` leaves it open.
    async fn chunk(
        chunks: &SqlxChunkRepo,
        (camera_id, recording_id): (CameraId, RecordingId),
        from: Timestamp,
        to: Option<Timestamp>,
    ) -> String {
        let storage_key = format!("cameras/{camera_id}/{from}.chunk");
        chunks
            .open(&Chunk {
                storage_key: storage_key.clone(),
                recording_id,
                camera_id,
                started_at: from,
                ended_at: from,
                size_bytes: 0,
                state: ChunkState::Open,
                motion: false,
                tier: ChunkTier::Pending,
            })
            .await
            .unwrap();
        if let Some(to) = to {
            chunks.seal(&storage_key, to, 1, false).await.unwrap();
        }
        storage_key
    }

    async fn a_preview_lives_as_long_as_any_footage_it_overlaps(pool: Pool) {
        let repo = SqlxStillRepo::new(pool.clone());
        let chunks = SqlxChunkRepo::new(pool.clone());
        let recordings = SqlxRecordingRepo::new(pool.clone());
        let (a, b) = (camera(&pool).await, camera(&pool).await);
        let of_a = (a, recordings.start(a, at(0)).await.unwrap().id);
        let of_b = (b, recordings.start(b, at(0)).await.unwrap().id);

        let bare = still(a, StillKind::Preview, at(0), at(5));
        let covered = still(a, StillKind::Preview, at(10), at(15));
        let recent = still(a, StillKind::Preview, at(50), at(55));
        // Not a preview, so its footage does not matter.
        let snapshot = still(a, StillKind::Snapshot, at(0), at(0));
        for row in [&bare, &covered, &recent, &snapshot] {
            repo.insert(row).await.unwrap();
        }
        // Another camera's footage keeps nothing of this one's.
        chunk(&chunks, of_b, at(0), Some(at(60))).await;
        chunk(&chunks, of_a, at(6), Some(at(9))).await;
        let inside = chunk(&chunks, of_a, at(12), Some(at(13))).await;
        let due = || async {
            ids(repo
                .list_previews_without_footage(at(40), 10)
                .await
                .unwrap())
        };
        assert_eq!(due().await, [bare.id]);

        chunks.delete(&inside, None).await.unwrap();
        assert_eq!(due().await, [bare.id, covered.id]);

        // An open chunk reaches now, so it covers what started before it
        // did only if it began by then.
        chunk(&chunks, of_a, at(14), None).await;
        assert_eq!(due().await, [bare.id]);
    }

    async fn stills_of_a_deleted_camera_are_listed(pool: Pool) {
        let repo = SqlxStillRepo::new(pool.clone());
        let kept = still(camera(&pool).await, StillKind::Snapshot, at(0), at(0));
        let gone = still(CameraId::new(), StillKind::Preview, at(0), at(5));
        let settling = still(CameraId::new(), StillKind::Snapshot, at(30), at(30));
        for row in [&kept, &gone, &settling] {
            repo.insert(row).await.unwrap();
        }
        assert_eq!(
            ids(repo.list_without_camera(at(30), 10).await.unwrap()),
            [gone.id]
        );
    }
}
