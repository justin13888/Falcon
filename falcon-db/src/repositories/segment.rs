//! Segments: rows for each fMP4 chunk written by the recorder.

use async_trait::async_trait;
use falcon_core::{CameraId, RecordingId, SegmentId};
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::Segment;

/// Filter for `list_for_recording` / `list_in_window`.
#[derive(Debug, Clone, Copy)]
pub struct SegmentWindow {
    pub from: Timestamp,
    pub to: Timestamp,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait SegmentRepo: Send + Sync + 'static {
    async fn insert(&self, segment: &Segment) -> Result<(), DbError>;
    async fn delete(&self, id: SegmentId) -> Result<(), DbError>;
    async fn delete_by_storage_key(&self, key: &str) -> Result<(), DbError>;
    async fn get(&self, id: SegmentId) -> Result<Option<Segment>, DbError>;
    /// Look a segment up by its storage key (unique per object). Used by the
    /// orphan sweep to decide whether a stored object is still referenced
    /// ([stream/retention](../../../docs/stream/retention.md)).
    async fn get_by_storage_key(&self, key: &str) -> Result<Option<Segment>, DbError>;
    /// Point read on the unique `(recording_id, sequence)` pair — the exact
    /// identity a `segments/<sequence>.m4s?rec=<recording_id>` URI names
    /// ([stream/hls](../../../docs/stream/hls.md) D8). Backs segment fetch
    /// for VOD playback, where the pair may be arbitrarily old.
    async fn get_by_recording_and_sequence(
        &self,
        recording_id: RecordingId,
        sequence: u64,
    ) -> Result<Option<Segment>, DbError>;
    /// Oldest segments belonging to *ended* recordings (active recordings
    /// excluded by the join), oldest first. The emergency disk-pressure
    /// eviction's feed ([stream/retention](../../../docs/stream/retention.md)).
    async fn list_oldest_ended(&self, limit: u32) -> Result<Vec<Segment>, DbError>;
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
    /// Segments older than `cutoff`. Used by the retention sweeper to delete
    /// from storage + database in one pass.
    async fn list_expired(&self, cutoff: Timestamp, limit: u32) -> Result<Vec<Segment>, DbError>;
    /// Segments for a single camera older than `cutoff`, oldest first, capped
    /// at `limit`. Used by the per-camera retention sweeper so each camera's
    /// `retention_days` window is honored independently.
    async fn list_expired_for_camera(
        &self,
        camera_id: CameraId,
        cutoff: Timestamp,
        limit: u32,
    ) -> Result<Vec<Segment>, DbError>;
    /// Most recent N segments for a camera, newest first. Used to build the
    /// live HLS window.
    async fn list_recent_for_camera(
        &self,
        camera_id: CameraId,
        limit: u32,
    ) -> Result<Vec<Segment>, DbError>;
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
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO segments
             (id, recording_id, camera_id, sequence, started_at, duration_seconds,
              size_bytes, storage_key, content_type, is_keyframe_aligned)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(segment.id.to_string())
        .bind(segment.recording_id.to_string())
        .bind(segment.camera_id.to_string())
        .bind(i64::try_from(segment.sequence).unwrap_or(i64::MAX))
        .bind(SqlTimestamp(segment.started_at))
        .bind(segment.duration_seconds)
        .bind(i64::try_from(segment.size_bytes).unwrap_or(i64::MAX))
        .bind(&segment.storage_key)
        .bind(&segment.content_type)
        .bind(segment.is_keyframe_aligned)
        .execute(p)
        .await
        .map(|_| ()))
        .map_err(|e| DbError::from_sqlx("segment", segment.storage_key.clone(), e))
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

    #[instrument(skip(self), fields(key))]
    async fn delete_by_storage_key(&self, key: &str) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM segments WHERE storage_key = $1"
        )
        .bind(key)
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self), fields(segment_id = %id))]
    async fn get(&self, id: SegmentId) -> Result<Option<Segment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, recording_id, camera_id, sequence, started_at, duration_seconds,
                    size_bytes, storage_key, content_type, is_keyframe_aligned
             FROM segments WHERE id = $1",
        )
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_segment)
        .transpose())
    }

    #[instrument(skip(self), fields(key))]
    async fn get_by_storage_key(&self, key: &str) -> Result<Option<Segment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, recording_id, camera_id, sequence, started_at, duration_seconds,
                    size_bytes, storage_key, content_type, is_keyframe_aligned
             FROM segments WHERE storage_key = $1",
        )
        .bind(key)
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_segment)
        .transpose())
    }

    #[instrument(skip(self), fields(recording_id = %recording_id, sequence))]
    async fn get_by_recording_and_sequence(
        &self,
        recording_id: RecordingId,
        sequence: u64,
    ) -> Result<Option<Segment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, recording_id, camera_id, sequence, started_at, duration_seconds,
                    size_bytes, storage_key, content_type, is_keyframe_aligned
             FROM segments WHERE recording_id = $1 AND sequence = $2",
        )
        .bind(recording_id.to_string())
        .bind(i64::try_from(sequence).unwrap_or(i64::MAX))
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_segment)
        .transpose())
    }

    #[instrument(skip(self), fields(limit))]
    async fn list_oldest_ended(&self, limit: u32) -> Result<Vec<Segment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT s.id, s.recording_id, s.camera_id, s.sequence, s.started_at,
                    s.duration_seconds, s.size_bytes, s.storage_key, s.content_type,
                    s.is_keyframe_aligned
             FROM segments s
             JOIN recordings r ON r.id = s.recording_id
             WHERE r.status != 'active'
             ORDER BY s.started_at ASC LIMIT $1",
        )
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_segment)
        .collect())
    }

    #[instrument(skip(self), fields(recording_id = %recording_id, limit, offset))]
    async fn list_for_recording(
        &self,
        recording_id: RecordingId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Segment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, recording_id, camera_id, sequence, started_at, duration_seconds,
                    size_bytes, storage_key, content_type, is_keyframe_aligned
             FROM segments WHERE recording_id = $1 ORDER BY sequence ASC LIMIT $2 OFFSET $3",
        )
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
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, recording_id, camera_id, sequence, started_at, duration_seconds,
                    size_bytes, storage_key, content_type, is_keyframe_aligned
             FROM segments WHERE camera_id = $1 AND started_at >= $2 AND started_at < $3
             ORDER BY started_at ASC LIMIT $4 OFFSET $5",
        )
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

    #[instrument(skip(self))]
    async fn list_expired(&self, cutoff: Timestamp, limit: u32) -> Result<Vec<Segment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, recording_id, camera_id, sequence, started_at, duration_seconds,
                    size_bytes, storage_key, content_type, is_keyframe_aligned
             FROM segments WHERE started_at < $1 ORDER BY started_at ASC LIMIT $2",
        )
        .bind(SqlTimestamp(cutoff))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_segment)
        .collect())
    }

    #[instrument(skip(self), fields(camera_id = %camera_id, limit))]
    async fn list_expired_for_camera(
        &self,
        camera_id: CameraId,
        cutoff: Timestamp,
        limit: u32,
    ) -> Result<Vec<Segment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, recording_id, camera_id, sequence, started_at, duration_seconds,
                    size_bytes, storage_key, content_type, is_keyframe_aligned
             FROM segments WHERE camera_id = $1 AND started_at < $2
             ORDER BY started_at ASC LIMIT $3",
        )
        .bind(camera_id.to_string())
        .bind(SqlTimestamp(cutoff))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_segment)
        .collect())
    }

    #[instrument(skip(self), fields(camera_id = %camera_id, limit))]
    async fn list_recent_for_camera(
        &self,
        camera_id: CameraId,
        limit: u32,
    ) -> Result<Vec<Segment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, recording_id, camera_id, sequence, started_at, duration_seconds,
                    size_bytes, storage_key, content_type, is_keyframe_aligned
             FROM segments WHERE camera_id = $1 ORDER BY started_at DESC LIMIT $2",
        )
        .bind(camera_id.to_string())
        .bind(i64::from(limit))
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
    Ok(Segment {
        id: SegmentId::from_uuid(id),
        recording_id: RecordingId::from_uuid(rid),
        camera_id: CameraId::from_uuid(cid),
        sequence: u64::try_from(sequence).unwrap_or(0),
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        duration_seconds: row.column("duration_seconds")?,
        size_bytes: u64::try_from(size_bytes).unwrap_or(0),
        storage_key: row.column("storage_key")?,
        content_type: row.column("content_type")?,
        // SQLite stores a boolean as INTEGER 0/1 and decodes any non-zero
        // as true; PostgreSQL stores BOOLEAN.
        is_keyframe_aligned: row.column("is_keyframe_aligned")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use jiff::{SignedDuration, Timestamp};

    use super::*;
    use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
    use crate::repositories::recording::{RecordingRepo, SqlxRecordingRepo};
    use crate::testing::contract_tests;
    use crate::types::Camera;
    use falcon_core::CameraState;

    contract_tests!(
        insert_get_round_trip,
        list_for_recording_orders_by_sequence,
        list_for_recording_paginates,
        list_expired_returns_old_segments_only,
        list_expired_for_camera_scopes_to_camera,
        list_recent_for_camera_returns_newest_first,
        get_by_storage_key_round_trips_and_misses_as_none,
        list_oldest_ended_excludes_active_recordings,
        list_for_camera_in_window_is_half_open,
        list_for_camera_in_window_orders_ascending_and_paginates,
        get_by_recording_and_sequence_resolves_exact_pair,
        duplicate_storage_key_maps_to_conflict,
        duplicate_recording_sequence_maps_to_conflict,
        delete_by_storage_key_removes_row,
    );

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
        Segment {
            id: SegmentId::new(),
            recording_id: rec_id,
            camera_id: cam_id,
            sequence,
            started_at,
            duration_seconds: 2.0,
            size_bytes: 1_024,
            storage_key: format!("{cam_id}/{sequence:08}.m4s"),
            content_type: "video/iso.segment".into(),
            is_keyframe_aligned: true,
        }
    }

    async fn insert_get_round_trip(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool);
        let seg = make_segment(rid, cid, 0, Timestamp::now());
        repo.insert(&seg).await.unwrap();
        let got = repo.get(seg.id).await.unwrap().unwrap();
        assert_eq!(got, seg);
    }

    async fn list_for_recording_orders_by_sequence(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool);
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
        let repo = SqlxSegmentRepo::new(pool);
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

    async fn list_expired_returns_old_segments_only(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool);
        let old = Timestamp::now() - SignedDuration::from_hours(24 * 40);
        let new = Timestamp::now();
        repo.insert(&make_segment(rid, cid, 0, old)).await.unwrap();
        repo.insert(&make_segment(rid, cid, 1, new)).await.unwrap();
        let expired = repo
            .list_expired(Timestamp::now() - SignedDuration::from_hours(24 * 30), 10)
            .await
            .unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].sequence, 0);
    }

    async fn list_expired_for_camera_scopes_to_camera(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool.clone());
        // A second camera + recording sharing the pool.
        let cam_repo = SqlxCameraRepo::new(pool.clone());
        let other_cam = Camera {
            id: CameraId::new(),
            name: "other".into(),
            url: "rtsp://".into(),
            transport: "tcp".into(),
            state: CameraState::Disabled,
            state_detail: None,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        };
        cam_repo.create(&other_cam).await.unwrap();
        let other_rid = SqlxRecordingRepo::new(pool.clone())
            .start(other_cam.id, Timestamp::now())
            .await
            .unwrap()
            .id;

        let old = Timestamp::now() - SignedDuration::from_hours(24 * 40);
        repo.insert(&make_segment(rid, cid, 0, old)).await.unwrap();
        repo.insert(&make_segment(other_rid, other_cam.id, 0, old))
            .await
            .unwrap();

        let cutoff = Timestamp::now() - SignedDuration::from_hours(24 * 30);
        let expired = repo.list_expired_for_camera(cid, cutoff, 10).await.unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].camera_id, cid);
    }

    async fn list_recent_for_camera_returns_newest_first(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool);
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

    async fn get_by_storage_key_round_trips_and_misses_as_none(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool);
        let seg = make_segment(rid, cid, 0, Timestamp::now());
        repo.insert(&seg).await.unwrap();
        let got = repo.get_by_storage_key(&seg.storage_key).await.unwrap();
        assert_eq!(got, Some(seg));
        assert!(
            repo.get_by_storage_key("cameras/none/nope.m4s")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// `list_oldest_ended` feeds the emergency eviction: segments of ACTIVE
    /// recordings are structurally excluded via the recordings join, even
    /// when they are the oldest rows; survivors come back oldest first.
    async fn list_oldest_ended_excludes_active_recordings(pool: Pool) {
        let (pool, cid, active_rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool.clone());
        let rec_repo = SqlxRecordingRepo::new(pool);
        let ended = rec_repo.start(cid, Timestamp::now()).await.unwrap();
        rec_repo
            .end(
                ended.id,
                Timestamp::now(),
                crate::types::RecordingStatus::Completed,
            )
            .await
            .unwrap();

        let now = Timestamp::now();
        // The ACTIVE recording owns the oldest segment of all.
        repo.insert(&make_segment(
            active_rid,
            cid,
            0,
            now - SignedDuration::from_hours(24 * 10),
        ))
        .await
        .unwrap();
        repo.insert(&make_segment(
            ended.id,
            cid,
            1,
            now - SignedDuration::from_hours(24 * 2),
        ))
        .await
        .unwrap();
        repo.insert(&make_segment(
            ended.id,
            cid,
            2,
            now - SignedDuration::from_hours(24 * 5),
        ))
        .await
        .unwrap();

        let oldest = repo.list_oldest_ended(10).await.unwrap();
        assert_eq!(
            oldest.iter().map(|s| s.sequence).collect::<Vec<_>>(),
            vec![2, 1],
            "only ended-recording segments, oldest first"
        );
        assert!(oldest.iter().all(|s| s.recording_id == ended.id));
    }

    /// The window is half-open: `started_at >= from AND started_at < to`.
    async fn list_for_camera_in_window_is_half_open(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool);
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
    async fn list_for_camera_in_window_orders_ascending_and_paginates(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool);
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
    async fn get_by_recording_and_sequence_resolves_exact_pair(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool.clone());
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

    async fn duplicate_storage_key_maps_to_conflict(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool);
        let seg = make_segment(rid, cid, 0, Timestamp::now());
        repo.insert(&seg).await.unwrap();
        // Fresh id and sequence, same storage_key: the storage_key UNIQUE
        // constraint must surface as the typed Conflict.
        let mut dup = make_segment(rid, cid, 1, Timestamp::now());
        dup.storage_key = seg.storage_key.clone();
        let err = repo.insert(&dup).await.unwrap_err();
        assert!(
            matches!(&err, DbError::Conflict { entity: "segment", key } if *key == seg.storage_key),
            "got {err:?}"
        );
    }

    async fn duplicate_recording_sequence_maps_to_conflict(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool);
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

    async fn delete_by_storage_key_removes_row(pool: Pool) {
        let (pool, cid, rid) = setup(pool).await;
        let repo = SqlxSegmentRepo::new(pool);
        let seg = make_segment(rid, cid, 0, Timestamp::now());
        repo.insert(&seg).await.unwrap();
        repo.delete_by_storage_key(&seg.storage_key).await.unwrap();
        assert!(repo.get(seg.id).await.unwrap().is_none());
    }
}
