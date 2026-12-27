//! Segments: the fragment index. One row per fMP4 fragment the recorder
//! wrote, naming the chunk that holds it and its byte range there.

use async_trait::async_trait;
use falcon_core::{CameraId, RecordingId, SegmentId};
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::repositories::camera_lease::on_clock;
use crate::repositories::recording::{EXTEND_FAILED, SET_END, last_segment_end, segment_end};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{RecordingStatus, Segment};

/// Filter for `list_for_recording` / `list_in_window`.
#[derive(Debug, Clone, Copy)]
pub struct SegmentWindow {
    pub from: Timestamp,
    pub to: Timestamp,
}

/// The fragment index: one row per fragment, naming its byte range in its
/// chunk (migration 0010). Rows go with their chunk when it is deleted
/// ([`ChunkRepo::delete`](crate::ChunkRepo::delete)).
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait SegmentRepo: Send + Sync + 'static {
    /// Index a fragment. Its chunk's row must exist. A recording that was
    /// ended as failed meanwhile then ends no earlier than it (adr/0092).
    async fn insert(&self, segment: &Segment) -> Result<(), DbError>;
    async fn delete(&self, id: SegmentId) -> Result<(), DbError>;
    async fn get(&self, id: SegmentId) -> Result<Option<Segment>, DbError>;
    /// A chunk's fragments in byte order: what crash recovery reconciles
    /// against the chunk's surviving bytes.
    async fn list_for_chunk(&self, storage_key: &str) -> Result<Vec<Segment>, DbError>;
    /// Drop the index rows of a chunk's fragments at or after `byte_offset`:
    /// the ones crash recovery found were never durably written. Returns how
    /// many went.
    ///
    /// A failed recording that ended with one of them then ends with the
    /// last of the segments it has left, but not before the chunk began: what
    /// retention deleted before it was still recorded. With no segment left
    /// it keeps its end (adr/0092).
    async fn delete_for_chunk_from(
        &self,
        storage_key: &str,
        byte_offset: u64,
    ) -> Result<u64, DbError>;
    /// Point read on the unique `(recording_id, sequence)` pair — the exact
    /// identity a `segments/<sequence>.m4s?rec=<recording_id>` URI names.
    /// Backs segment fetch for VOD playback, where the pair may be arbitrarily
    /// old.
    async fn get_by_recording_and_sequence(
        &self,
        recording_id: RecordingId,
        sequence: u64,
    ) -> Result<Option<Segment>, DbError>;
    async fn list_for_recording(
        &self,
        recording_id: RecordingId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Segment>, DbError>;
    /// Segments whose `started_at` falls in the half-open `[from, to)` window,
    /// `ORDER BY started_at ASC LIMIT ? OFFSET ?` — the playback
    /// timeline's page feed and the VOD playlist generator's query. Without the fragments
    /// spooled at a replica that is gone: nothing can read them until it is
    /// back to seal them (adr/0075).
    async fn list_for_camera_in_window(
        &self,
        camera_id: CameraId,
        window: SegmentWindow,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Segment>, DbError>;
}

/// Every `segments` column, in the order `insert` binds them. A macro so
/// queries stay `&'static str` (`concat!`), which sqlx requires of SQL it
/// has not been told is audited.
macro_rules! columns {
    () => {
        "id, recording_id, camera_id, sequence, started_at, duration_seconds, \
         size_bytes, storage_key, byte_offset, content_type, is_keyframe_aligned"
    };
}

/// Adds one row of [`columns`].
pub(super) const INSERT: &str = concat!(
    "INSERT INTO segments (",
    columns!(),
    ") VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)"
);

#[derive(Debug, Clone)]
pub struct SqlxSegmentRepo {
    pool: Pool,
}

impl SqlxSegmentRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl SegmentRepo for SqlxSegmentRepo {
    #[instrument(skip(self), fields(segment_id = %segment.id))]
    async fn insert(&self, segment: &Segment) -> Result<(), DbError> {
        let ended_at = segment_end(segment.started_at, segment.duration_seconds);
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            sqlx::query(INSERT)
                .bind(segment.id.to_string())
                .bind(segment.recording_id.to_string())
                .bind(segment.camera_id.to_string())
                .bind(i64::try_from(segment.sequence).unwrap_or(i64::MAX))
                .bind(SqlTimestamp(segment.started_at))
                .bind(segment.duration_seconds)
                .bind(i64::try_from(segment.size_bytes).unwrap_or(i64::MAX))
                .bind(&segment.storage_key)
                .bind(i64::try_from(segment.byte_offset).unwrap_or(i64::MAX))
                .bind(&segment.content_type)
                .bind(segment.is_keyframe_aligned)
                .execute(&mut *tx)
                .await
                .map_err(|e| DbError::from_sqlx("segment", segment.storage_key.clone(), e))?;
            sqlx::query(EXTEND_FAILED)
                .bind(segment.recording_id.to_string())
                .bind(SqlTimestamp(ended_at))
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip(self), fields(segment_id = %id))]
    async fn delete(&self, id: SegmentId) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM segments WHERE id = $1"
        )
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self), fields(segment_id = %id))]
    async fn get(&self, id: SegmentId) -> Result<Option<Segment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM segments WHERE id = $1"
        ))
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_segment)
        .transpose())
    }

    #[instrument(skip(self), fields(storage_key))]
    async fn list_for_chunk(&self, storage_key: &str) -> Result<Vec<Segment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM segments WHERE storage_key = $1 ORDER BY byte_offset ASC"
        ))
        .bind(storage_key)
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_segment)
        .collect())
    }

    #[instrument(skip(self), fields(storage_key, byte_offset))]
    async fn delete_for_chunk_from(
        &self,
        storage_key: &str,
        byte_offset: u64,
    ) -> Result<u64, DbError> {
        // The recording's row is locked first, and as `fail_abandoned` locks
        // it: whatever ends the recording or adds a segment to it is either
        // seen here or sees this. What locks a recording and its chunks or
        // segments takes them in this order too.
        Ok(on_clock!(self.pool, |p| {
            let mut tx = p.begin().await?;
            // Changes nothing, but on SQLite takes the write lock.
            let recording = sqlx::query(concat!(
                "WITH mine AS MATERIALIZED (SELECT id FROM recordings WHERE id = \
                     (SELECT recording_id FROM chunks WHERE storage_key = $1)",
                for_update!(),
                ") UPDATE recordings SET ended_at = ended_at \
                 WHERE id IN (SELECT id FROM mine) RETURNING id, status, ended_at, \
                     (SELECT started_at FROM chunks WHERE storage_key = $1) AS chunk_began"
            ))
            .bind(storage_key)
            .fetch_optional(&mut *tx)
            .await?;
            let dropped = sqlx::query(
                "DELETE FROM segments WHERE storage_key = $1 AND byte_offset >= $2 \
                 RETURNING started_at, duration_seconds",
            )
            .bind(storage_key)
            .bind(i64::try_from(byte_offset).unwrap_or(i64::MAX))
            .fetch_all(&mut *tx)
            .await?;
            let mut lost_until = None;
            for row in &dropped {
                let started_at = row.column::<SqlTimestamp>("started_at")?.0;
                let ended_at = segment_end(started_at, row.column("duration_seconds")?);
                lost_until = lost_until.max(Some(ended_at));
            }
            if let Some(recording) = recording
                && recording.column::<String>("status")? == RecordingStatus::Failed.as_str()
                && let Some(SqlTimestamp(end)) = recording.column("ended_at")?
                // Otherwise it was recorded, or its writer said it was, past
                // what is lost.
                && lost_until >= Some(end)
            {
                let id: String = recording.column("id")?;
                let began = recording.column::<SqlTimestamp>("chunk_began")?.0;
                if let Some(kept_until) = last_segment_end!(tx, &id) {
                    sqlx::query(SET_END)
                        .bind(&id)
                        .bind(SqlTimestamp(kept_until.max(began.min(end))))
                        .execute(&mut *tx)
                        .await?;
                }
            }
            tx.commit().await?;
            dropped.len() as u64
        }))
    }

    #[instrument(skip(self), fields(recording_id = %recording_id, sequence))]
    async fn get_by_recording_and_sequence(
        &self,
        recording_id: RecordingId,
        sequence: u64,
    ) -> Result<Option<Segment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM segments WHERE recording_id = $1 AND sequence = $2"
        ))
        .bind(recording_id.to_string())
        .bind(i64::try_from(sequence).unwrap_or(i64::MAX))
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_segment)
        .transpose())
    }

    #[instrument(skip(self), fields(recording_id = %recording_id, limit, offset))]
    async fn list_for_recording(
        &self,
        recording_id: RecordingId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Segment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM segments WHERE recording_id = $1 \
             ORDER BY sequence ASC LIMIT $2 OFFSET $3"
        ))
        .bind(recording_id.to_string())
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_segment)
        .collect())
    }

    #[instrument(skip(self), fields(camera_id = %camera_id))]
    async fn list_for_camera_in_window(
        &self,
        camera_id: CameraId,
        window: SegmentWindow,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Segment>, DbError> {
        on_clock!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM segments \
             WHERE camera_id = $1 AND started_at >= $2 AND started_at < $3 \
             AND NOT EXISTS (SELECT 1 FROM chunks c \
                 WHERE c.storage_key = segments.storage_key \
                 AND c.state = 'open' AND c.writer IS NOT NULL \
                 AND NOT EXISTS (SELECT 1 FROM replicas r \
                     WHERE r.id = c.writer AND r.expires_at > ",
            now!(),
            ")) ORDER BY started_at ASC LIMIT $4 OFFSET $5"
        ))
        .bind(camera_id.to_string())
        .bind(SqlTimestamp(window.from))
        .bind(SqlTimestamp(window.to))
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_segment)
        .collect())
    }
}

fn row_to_segment(row: &impl DbRow) -> Result<Segment, DbError> {
    let id_str: String = row.column("id")?;
    let rid_str: String = row.column("recording_id")?;
    let cid_str: String = row.column("camera_id")?;
    let id = Uuid::parse_str(&id_str).map_err(|e| DbError::InvalidRow {
        entity: "segment",
        source: format!("invalid segment.id {id_str:?}: {e}").into(),
    })?;
    let rid = Uuid::parse_str(&rid_str).map_err(|e| DbError::InvalidRow {
        entity: "segment",
        source: format!("invalid segment.recording_id {rid_str:?}: {e}").into(),
    })?;
    let cid = Uuid::parse_str(&cid_str).map_err(|e| DbError::InvalidRow {
        entity: "segment",
        source: format!("invalid segment.camera_id {cid_str:?}: {e}").into(),
    })?;
    let sequence: i64 = row.column("sequence")?;
    let size_bytes: i64 = row.column("size_bytes")?;
    let byte_offset: i64 = row.column("byte_offset")?;
    Ok(Segment {
        id: SegmentId::from_uuid(id),
        recording_id: RecordingId::from_uuid(rid),
        camera_id: CameraId::from_uuid(cid),
        sequence: u64::try_from(sequence).unwrap_or(0),
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        duration_seconds: row.column("duration_seconds")?,
        size_bytes: u64::try_from(size_bytes).unwrap_or(0),
        storage_key: row.column("storage_key")?,
        byte_offset: u64::try_from(byte_offset).unwrap_or(0),
        content_type: row.column("content_type")?,
        is_keyframe_aligned: row.column("is_keyframe_aligned")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use jiff::{SignedDuration, Timestamp};

    use super::*;
    use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
    use crate::repositories::chunk::{ChunkRepo, SqlxChunkRepo};
    use crate::repositories::recording::{RecordingRepo, SqlxRecordingRepo};
    use crate::testing::contract_tests;
    use crate::types::{Camera, Chunk, ChunkState};
    use falcon_core::CameraState;

    contract_tests!(
        insert_get_round_trip,
        list_for_recording_orders_by_sequence,
        list_for_recording_paginates,
        list_for_chunk_orders_by_offset_and_scopes_to_the_chunk,
        delete_for_chunk_from_cuts_the_tail_only,
        a_fragment_without_its_chunk_is_refused,
        list_for_camera_in_window_is_half_open,
        list_for_camera_in_window_orders_ascending_and_paginates,
        get_by_recording_and_sequence_resolves_exact_pair,
        duplicate_chunk_range_maps_to_conflict,
        duplicate_recording_sequence_maps_to_conflict,
        delete_removes_one_row,
    );

    /// The segment repository, whose `insert` first opens the chunk the
    /// segment names when no row has it yet: every fragment row needs its
    /// chunk's.
    struct TestRepo {
        segments: SqlxSegmentRepo,
        chunks: SqlxChunkRepo,
    }

    impl TestRepo {
        fn new(pool: Pool) -> Self {
            Self {
                segments: SqlxSegmentRepo::new(pool.clone()),
                chunks: SqlxChunkRepo::new(pool),
            }
        }

        async fn insert(&self, segment: &Segment) -> Result<(), DbError> {
            if self.chunks.get(&segment.storage_key).await?.is_none() {
                self.chunks
                    .open(&Chunk {
                        storage_key: segment.storage_key.clone(),
                        recording_id: segment.recording_id,
                        camera_id: segment.camera_id,
                        started_at: segment.started_at,
                        ended_at: segment.started_at,
                        size_bytes: 0,
                        state: ChunkState::Open,
                        motion: false,
                        tier: crate::ChunkTier::Pending,
                    })
                    .await?;
            }
            self.segments.insert(segment).await
        }
    }

    impl std::ops::Deref for TestRepo {
        type Target = SqlxSegmentRepo;
        fn deref(&self) -> &SqlxSegmentRepo {
            &self.segments
        }
    }

    async fn setup(pool: Pool) -> (Pool, CameraId, RecordingId) {
        let cam_repo = SqlxCameraRepo::new(pool.clone());
        let rec_repo = SqlxRecordingRepo::new(pool.clone());
        let cam = Camera {
            id: CameraId::new(),
            name: "c".into(),
            url: "rtsp://".into(),
            transport: "tcp".into(),
            state: CameraState::Disabled,
            state_detail: None,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        };
        cam_repo.create(&cam).await.unwrap();
        let rec = rec_repo.start(cam.id, Timestamp::now()).await.unwrap();
        (pool, cam.id, rec.id)
    }

    fn make_segment(
        rec_id: RecordingId,
        cam_id: CameraId,
        sequence: u64,
        started_at: Timestamp,
    ) -> Segment {
        // One chunk per recording, its fragments back to back.
        Segment {
            id: SegmentId::new(),
            recording_id: rec_id,
            camera_id: cam_id,
            sequence,
            started_at,
            duration_seconds: 2.0,
            size_bytes: 1_024,
            storage_key: format!("{cam_id}/{rec_id}.chunk"),
            byte_offset: sequence * 1_024,
            content_type: "video/iso.segment".into(),
            is_keyframe_aligned: true,
        }
    }

    async fn insert_get_round_trip(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = TestRepo::new(pool);
        let seg = make_segment(rid, cid, 0, Timestamp::now());
        repo.insert(&seg).await.unwrap();
        let got = repo.get(seg.id).await.unwrap().unwrap();
        assert_eq!(got, seg);
    }

    async fn list_for_recording_orders_by_sequence(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = TestRepo::new(pool);
        let now = Timestamp::now();
        for i in (0..3u64).rev() {
            repo.insert(&make_segment(
                rid,
                cid,
                i,
                now + SignedDuration::from_secs(i as i64),
            ))
            .await
            .unwrap();
        }
        let list = repo.list_for_recording(rid, 50, 0).await.unwrap();
        assert_eq!(
            list.iter().map(|s| s.sequence).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    async fn list_for_recording_paginates(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = TestRepo::new(pool);
        let now = Timestamp::now();
        for i in 0..5u64 {
            repo.insert(&make_segment(
                rid,
                cid,
                i,
                now + SignedDuration::from_secs(i as i64),
            ))
            .await
            .unwrap();
        }
        // limit clamps the page size
        let page = repo.list_for_recording(rid, 2, 0).await.unwrap();
        assert_eq!(
            page.iter().map(|s| s.sequence).collect::<Vec<_>>(),
            vec![0, 1]
        );
        // offset advances into the sequence
        let page = repo.list_for_recording(rid, 2, 2).await.unwrap();
        assert_eq!(
            page.iter().map(|s| s.sequence).collect::<Vec<_>>(),
            vec![2, 3]
        );
        // offset past the end yields nothing
        let page = repo.list_for_recording(rid, 2, 10).await.unwrap();
        assert!(page.is_empty());
    }

    /// A chunk's fragments come back in byte order, whatever order they
    /// were indexed in, and only that chunk's.
    async fn list_for_chunk_orders_by_offset_and_scopes_to_the_chunk(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = TestRepo::new(pool.clone());
        let other_rid = SqlxRecordingRepo::new(pool)
            .start(cid, Timestamp::now())
            .await
            .unwrap()
            .id;
        for i in [2u64, 0, 1] {
            repo.insert(&make_segment(rid, cid, i, Timestamp::now()))
                .await
                .unwrap();
        }
        repo.insert(&make_segment(other_rid, cid, 0, Timestamp::now()))
            .await
            .unwrap();
        let key = format!("{cid}/{rid}.chunk");
        let listed = repo.list_for_chunk(&key).await.unwrap();
        assert_eq!(
            listed.iter().map(|s| s.byte_offset).collect::<Vec<_>>(),
            vec![0, 1_024, 2_048]
        );
        assert!(listed.iter().all(|s| s.storage_key == key));
        assert!(repo.list_for_chunk("nope").await.unwrap().is_empty());
    }

    /// Recovery cuts the index at a byte offset: the rows at or after it go,
    /// the rows before it and other chunks' rows stay.
    async fn delete_for_chunk_from_cuts_the_tail_only(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = TestRepo::new(pool.clone());
        let other_rid = SqlxRecordingRepo::new(pool)
            .start(cid, Timestamp::now())
            .await
            .unwrap()
            .id;
        for i in 0..4u64 {
            repo.insert(&make_segment(rid, cid, i, Timestamp::now()))
                .await
                .unwrap();
            repo.insert(&make_segment(other_rid, cid, i, Timestamp::now()))
                .await
                .unwrap();
        }
        let key = format!("{cid}/{rid}.chunk");
        assert_eq!(repo.delete_for_chunk_from(&key, 2_048).await.unwrap(), 2);
        let kept = repo.list_for_chunk(&key).await.unwrap();
        assert_eq!(
            kept.iter().map(|s| s.sequence).collect::<Vec<_>>(),
            vec![0, 1]
        );
        let other = repo
            .list_for_chunk(&format!("{cid}/{other_rid}.chunk"))
            .await
            .unwrap();
        assert_eq!(other.len(), 4);
    }

    /// A fragment row needs its chunk's row (the foreign key), so the index
    /// can never name a chunk retention does not know about.
    async fn a_fragment_without_its_chunk_is_refused(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let segments = SqlxSegmentRepo::new(pool);
        let err = segments
            .insert(&make_segment(rid, cid, 0, Timestamp::now()))
            .await
            .unwrap_err();
        assert!(matches!(err, DbError::Sqlx(_)), "{err:?}");
    }

    /// The window is half-open: `started_at >= from AND started_at < to`.
    async fn list_for_camera_in_window_is_half_open(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = TestRepo::new(pool);
        let t0 = Timestamp::now();
        for i in 0..3u64 {
            repo.insert(&make_segment(
                rid,
                cid,
                i,
                t0 + SignedDuration::from_secs(i as i64),
            ))
            .await
            .unwrap();
        }
        let window = SegmentWindow {
            from: t0,
            to: t0 + SignedDuration::from_secs(2),
        };
        let listed = repo
            .list_for_camera_in_window(cid, window, 10, 0)
            .await
            .unwrap();
        assert_eq!(
            listed.iter().map(|s| s.sequence).collect::<Vec<_>>(),
            vec![0, 1],
            "from is inclusive, to is exclusive"
        );
    }

    /// The window query pages with `LIMIT ? OFFSET ?` in ascending
    /// `started_at` order — the playback timeline's feed.
    async fn list_for_camera_in_window_orders_ascending_and_paginates(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = TestRepo::new(pool);
        let t0 = Timestamp::now();
        // Insert out of order; the query must return started_at ASC.
        for i in [3u64, 0, 4, 1, 2] {
            repo.insert(&make_segment(
                rid,
                cid,
                i,
                t0 + SignedDuration::from_secs(i as i64),
            ))
            .await
            .unwrap();
        }
        let window = SegmentWindow {
            from: t0,
            to: t0 + SignedDuration::from_secs(60),
        };
        let page = repo
            .list_for_camera_in_window(cid, window, 2, 0)
            .await
            .unwrap();
        assert_eq!(
            page.iter().map(|s| s.sequence).collect::<Vec<_>>(),
            vec![0, 1]
        );
        let page = repo
            .list_for_camera_in_window(cid, window, 2, 2)
            .await
            .unwrap();
        assert_eq!(
            page.iter().map(|s| s.sequence).collect::<Vec<_>>(),
            vec![2, 3]
        );
        // Offset past the end yields an empty page, not an error.
        let page = repo
            .list_for_camera_in_window(cid, window, 2, 10)
            .await
            .unwrap();
        assert!(page.is_empty());
    }

    /// `get_by_recording_and_sequence` resolves the exact unique pair — same
    /// sequence under a different recording is a distinct segment — and misses
    /// as `None`, not an error.
    async fn get_by_recording_and_sequence_resolves_exact_pair(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = TestRepo::new(pool.clone());
        let other_rid = SqlxRecordingRepo::new(pool)
            .start(cid, Timestamp::now())
            .await
            .unwrap()
            .id;
        let a = make_segment(rid, cid, 0, Timestamp::now());
        repo.insert(&a).await.unwrap();
        let mut b = make_segment(other_rid, cid, 0, Timestamp::now());
        b.storage_key = format!("{cid}/other/00000000.m4s");
        repo.insert(&b).await.unwrap();

        let got = repo
            .get_by_recording_and_sequence(rid, 0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, a);
        let got = repo
            .get_by_recording_and_sequence(other_rid, 0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, b);
        assert!(
            repo.get_by_recording_and_sequence(rid, 99)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            repo.get_by_recording_and_sequence(RecordingId::new(), 0)
                .await
                .unwrap()
                .is_none()
        );
    }

    async fn duplicate_chunk_range_maps_to_conflict(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = TestRepo::new(pool);
        let seg = make_segment(rid, cid, 0, Timestamp::now());
        repo.insert(&seg).await.unwrap();
        // Fresh id and sequence, same chunk and offset: two fragments cannot
        // start at one byte, and the UNIQUE constraint must surface as the
        // typed Conflict.
        let mut dup = make_segment(rid, cid, 1, Timestamp::now());
        dup.byte_offset = seg.byte_offset;
        let err = repo.insert(&dup).await.unwrap_err();
        assert!(
            matches!(&err, DbError::Conflict { entity: "segment", key } if *key == seg.storage_key),
            "got {err:?}"
        );
    }

    async fn duplicate_recording_sequence_maps_to_conflict(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = TestRepo::new(pool);
        repo.insert(&make_segment(rid, cid, 0, Timestamp::now()))
            .await
            .unwrap();
        // Fresh id and storage_key, same (recording_id, sequence).
        let mut dup = make_segment(rid, cid, 0, Timestamp::now());
        dup.storage_key = format!("{cid}/other-key.m4s");
        let err = repo.insert(&dup).await.unwrap_err();
        assert!(
            matches!(
                err,
                DbError::Conflict {
                    entity: "segment",
                    ..
                }
            ),
            "got {err:?}"
        );
    }

    async fn delete_removes_one_row(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = TestRepo::new(pool);
        let seg = make_segment(rid, cid, 0, Timestamp::now());
        let next = make_segment(rid, cid, 1, Timestamp::now());
        repo.insert(&seg).await.unwrap();
        repo.insert(&next).await.unwrap();
        repo.delete(seg.id).await.unwrap();
        assert!(repo.get(seg.id).await.unwrap().is_none());
        assert_eq!(repo.get(next.id).await.unwrap(), Some(next));
    }
}
