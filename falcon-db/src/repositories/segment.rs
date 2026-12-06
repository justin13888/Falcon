//! Segments: the fragment index. One row per fMP4 fragment the recorder
//! wrote, naming the chunk that holds it and its byte range there.

use async_trait::async_trait;
use falcon_core::{CameraId, RecordingId, SegmentId};
use jiff::Timestamp;
use sqlx::Row;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::Pool;
use crate::time::SqlTimestamp;
use crate::types::Segment;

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
    /// Index a fragment. Its chunk's row must exist.
    async fn insert(&self, segment: &Segment) -> Result<(), DbError>;
    async fn delete(&self, id: SegmentId) -> Result<(), DbError>;
    async fn get(&self, id: SegmentId) -> Result<Option<Segment>, DbError>;
    /// A chunk's fragments in byte order: what crash recovery reconciles
    /// against the chunk's surviving bytes.
    async fn list_for_chunk(&self, storage_key: &str) -> Result<Vec<Segment>, DbError>;
    /// Drop the index rows of a chunk's fragments at or after `byte_offset`:
    /// the ones crash recovery found were never durably written.
    async fn delete_for_chunk_from(
        &self,
        storage_key: &str,
        byte_offset: u64,
    ) -> Result<u64, DbError>;
    /// Point read on the unique `(recording_id, sequence)` pair — the exact
    /// identity a `segments/<sequence>.m4s?rec=<recording_id>` URI names
    /// ([stream/hls](../../../docs/stream/hls.md) D8). Backs segment fetch
    /// for VOD playback, where the pair may be arbitrarily old.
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
    /// Segments whose `started_at` falls in the half-open `[from, to)`
    /// window, `ORDER BY started_at ASC LIMIT ? OFFSET ?` — the
    /// `playbackTimeline` page feed and the VOD playlist generator's query
    /// ([api/graphql](../../../docs/api/graphql.md),
    /// [stream/hls](../../../docs/stream/hls.md)).
    async fn list_for_camera_in_window(
        &self,
        camera_id: CameraId,
        window: SegmentWindow,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Segment>, DbError>;
    /// Most recent N segments for a camera, newest first. Used to build the
    /// live HLS window.
    async fn list_recent_for_camera(
        &self,
        camera_id: CameraId,
        limit: u32,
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
        sqlx::query(concat!(
            "INSERT INTO segments (",
            columns!(),
            ") VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        ))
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
        .bind(i64::from(segment.is_keyframe_aligned))
        .execute(self.pool.inner())
        .await
        .map_err(|e| DbError::from_sqlx("segment", segment.storage_key.clone(), e))?;
        Ok(())
    }

    #[instrument(skip(self), fields(segment_id = %id))]
    async fn delete(&self, id: SegmentId) -> Result<(), DbError> {
        sqlx::query("DELETE FROM segments WHERE id = ?")
            .bind(id.to_string())
            .execute(self.pool.inner())
            .await?;
        Ok(())
    }

    #[instrument(skip(self), fields(segment_id = %id))]
    async fn get(&self, id: SegmentId) -> Result<Option<Segment>, DbError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM segments WHERE id = ?"
        ))
        .bind(id.to_string())
        .fetch_optional(self.pool.inner())
        .await?;
        row.map(row_to_segment).transpose()
    }

    #[instrument(skip(self), fields(storage_key))]
    async fn list_for_chunk(&self, storage_key: &str) -> Result<Vec<Segment>, DbError> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM segments WHERE storage_key = ? ORDER BY byte_offset ASC"
        ))
        .bind(storage_key)
        .fetch_all(self.pool.inner())
        .await?;
        rows.into_iter().map(row_to_segment).collect()
    }

    #[instrument(skip(self), fields(storage_key, byte_offset))]
    async fn delete_for_chunk_from(
        &self,
        storage_key: &str,
        byte_offset: u64,
    ) -> Result<u64, DbError> {
        let res = sqlx::query("DELETE FROM segments WHERE storage_key = ? AND byte_offset >= ?")
            .bind(storage_key)
            .bind(i64::try_from(byte_offset).unwrap_or(i64::MAX))
            .execute(self.pool.inner())
            .await?;
        Ok(res.rows_affected())
    }

    #[instrument(skip(self), fields(recording_id = %recording_id, sequence))]
    async fn get_by_recording_and_sequence(
        &self,
        recording_id: RecordingId,
        sequence: u64,
    ) -> Result<Option<Segment>, DbError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM segments WHERE recording_id = ? AND sequence = ?"
        ))
        .bind(recording_id.to_string())
        .bind(i64::try_from(sequence).unwrap_or(i64::MAX))
        .fetch_optional(self.pool.inner())
        .await?;
        row.map(row_to_segment).transpose()
    }

    #[instrument(skip(self), fields(recording_id = %recording_id, limit, offset))]
    async fn list_for_recording(
        &self,
        recording_id: RecordingId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Segment>, DbError> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM segments WHERE recording_id = ? \
             ORDER BY sequence ASC LIMIT ? OFFSET ?"
        ))
        .bind(recording_id.to_string())
        .bind(limit)
        .bind(offset)
        .fetch_all(self.pool.inner())
        .await?;
        rows.into_iter().map(row_to_segment).collect()
    }

    #[instrument(skip(self), fields(camera_id = %camera_id))]
    async fn list_for_camera_in_window(
        &self,
        camera_id: CameraId,
        window: SegmentWindow,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Segment>, DbError> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM segments \
             WHERE camera_id = ? AND started_at >= ? AND started_at < ? \
             ORDER BY started_at ASC LIMIT ? OFFSET ?"
        ))
        .bind(camera_id.to_string())
        .bind(SqlTimestamp(window.from))
        .bind(SqlTimestamp(window.to))
        .bind(limit)
        .bind(offset)
        .fetch_all(self.pool.inner())
        .await?;
        rows.into_iter().map(row_to_segment).collect()
    }

    #[instrument(skip(self), fields(camera_id = %camera_id, limit))]
    async fn list_recent_for_camera(
        &self,
        camera_id: CameraId,
        limit: u32,
    ) -> Result<Vec<Segment>, DbError> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM segments WHERE camera_id = ? \
             ORDER BY started_at DESC LIMIT ?"
        ))
        .bind(camera_id.to_string())
        .bind(limit)
        .fetch_all(self.pool.inner())
        .await?;
        rows.into_iter().map(row_to_segment).collect()
    }
}

fn row_to_segment(row: sqlx::sqlite::SqliteRow) -> Result<Segment, DbError> {
    let id_str: String = row.try_get("id")?;
    let rid_str: String = row.try_get("recording_id")?;
    let cid_str: String = row.try_get("camera_id")?;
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
    let sequence: i64 = row.try_get("sequence")?;
    let size_bytes: i64 = row.try_get("size_bytes")?;
    let byte_offset: i64 = row.try_get("byte_offset")?;
    let aligned: i64 = row.try_get("is_keyframe_aligned")?;
    Ok(Segment {
        id: SegmentId::from_uuid(id),
        recording_id: RecordingId::from_uuid(rid),
        camera_id: CameraId::from_uuid(cid),
        sequence: u64::try_from(sequence).unwrap_or(0),
        started_at: row.try_get::<SqlTimestamp, _>("started_at")?.0,
        duration_seconds: row.try_get("duration_seconds")?,
        size_bytes: u64::try_from(size_bytes).unwrap_or(0),
        storage_key: row.try_get("storage_key")?,
        byte_offset: u64::try_from(byte_offset).unwrap_or(0),
        content_type: row.try_get("content_type")?,
        is_keyframe_aligned: aligned != 0,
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
    use crate::types::{Camera, Chunk, ChunkState};
    use falcon_core::CameraState;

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

    async fn setup() -> (Pool, CameraId, RecordingId) {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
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

    #[tokio::test]
    async fn insert_get_round_trip() {
        let (pool, cid, rid) = setup().await;
        let repo = TestRepo::new(pool);
        let seg = make_segment(rid, cid, 0, Timestamp::now());
        repo.insert(&seg).await.unwrap();
        let got = repo.get(seg.id).await.unwrap().unwrap();
        assert_eq!(got, seg);
    }

    #[tokio::test]
    async fn list_for_recording_orders_by_sequence() {
        let (pool, cid, rid) = setup().await;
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

    #[tokio::test]
    async fn list_for_recording_paginates() {
        let (pool, cid, rid) = setup().await;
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
    #[tokio::test]
    async fn list_for_chunk_orders_by_offset_and_scopes_to_the_chunk() {
        let (pool, cid, rid) = setup().await;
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
    #[tokio::test]
    async fn delete_for_chunk_from_cuts_the_tail_only() {
        let (pool, cid, rid) = setup().await;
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
    #[tokio::test]
    async fn a_fragment_without_its_chunk_is_refused() {
        let (pool, cid, rid) = setup().await;
        let segments = SqlxSegmentRepo::new(pool);
        let err = segments
            .insert(&make_segment(rid, cid, 0, Timestamp::now()))
            .await
            .unwrap_err();
        assert!(matches!(err, DbError::Sqlx(_)), "{err:?}");
    }

    #[tokio::test]
    async fn list_recent_for_camera_returns_newest_first() {
        let (pool, cid, rid) = setup().await;
        let repo = TestRepo::new(pool);
        let now = Timestamp::now();
        for i in 0..3u64 {
            repo.insert(&make_segment(
                rid,
                cid,
                i,
                now + SignedDuration::from_secs(i as i64),
            ))
            .await
            .unwrap();
        }
        let recent = repo.list_recent_for_camera(cid, 2).await.unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].sequence, 2);
        assert_eq!(recent[1].sequence, 1);
    }

    /// The window is half-open: `started_at >= from AND started_at < to`.
    #[tokio::test]
    async fn list_for_camera_in_window_is_half_open() {
        let (pool, cid, rid) = setup().await;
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
    /// `started_at` order — the `playbackTimeline` resolver's feed
    /// (api/graphql.md pagination policy).
    #[tokio::test]
    async fn list_for_camera_in_window_orders_ascending_and_paginates() {
        let (pool, cid, rid) = setup().await;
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

    /// `get_by_recording_and_sequence` resolves the exact unique pair —
    /// same sequence under a different recording is a distinct segment
    /// (stream/hls.md D8) — and misses as `None`, not an error.
    #[tokio::test]
    async fn get_by_recording_and_sequence_resolves_exact_pair() {
        let (pool, cid, rid) = setup().await;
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

    #[tokio::test]
    async fn duplicate_chunk_range_maps_to_conflict() {
        let (pool, cid, rid) = setup().await;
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

    #[tokio::test]
    async fn duplicate_recording_sequence_maps_to_conflict() {
        let (pool, cid, rid) = setup().await;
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

    #[tokio::test]
    async fn delete_removes_one_row() {
        let (pool, cid, rid) = setup().await;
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
