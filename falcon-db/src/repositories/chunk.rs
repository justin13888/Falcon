//! Chunks: the stored objects fragments are appended into (migration 0010,
//! adr/0008). A chunk's fragments are its `segments` rows, which this
//! table's delete cascades to.

use async_trait::async_trait;
use falcon_core::{CameraId, RecordingId};
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{Chunk, ChunkState};

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait ChunkRepo: Send + Sync + 'static {
    /// Record a chunk the recorder is about to append to. Its row exists
    /// before its spool entry, so a crash never leaves spooled bytes no row
    /// names that recovery cannot attribute.
    async fn open(&self, chunk: &Chunk) -> Result<(), DbError>;
    /// Mark an uploaded chunk sealed, with its end and size.
    async fn seal(&self, key: &str, ended_at: Timestamp, size_bytes: u64) -> Result<(), DbError>;
    async fn get(&self, key: &str) -> Result<Option<Chunk>, DbError>;
    /// Chunks still open: at boot, the ones a crash left behind.
    async fn list_open(&self, limit: u32) -> Result<Vec<Chunk>, DbError>;
    /// One camera's sealed chunks that ended before `cutoff`, oldest first:
    /// the retention sweep's feed.
    async fn list_expired_for_camera(
        &self,
        camera_id: CameraId,
        cutoff: Timestamp,
        limit: u32,
    ) -> Result<Vec<Chunk>, DbError>;
    /// Every camera's sealed chunks, oldest end first: the disk-pressure
    /// eviction's feed.
    async fn list_oldest_sealed(&self, limit: u32) -> Result<Vec<Chunk>, DbError>;
    /// Delete a chunk and, by cascade, its fragment rows.
    async fn delete(&self, key: &str) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxChunkRepo {
    pool: Pool,
}

impl SqlxChunkRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// Every `chunks` column, in the order `open` binds them; a macro so queries
/// stay `&'static str` (`concat!`).
macro_rules! columns {
    () => {
        "storage_key, recording_id, camera_id, started_at, ended_at, size_bytes, state"
    };
}

#[async_trait]
impl ChunkRepo for SqlxChunkRepo {
    #[instrument(skip(self), fields(key = %chunk.storage_key))]
    async fn open(&self, chunk: &Chunk) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "INSERT INTO chunks (",
            columns!(),
            ") VALUES ($1, $2, $3, $4, $5, $6, $7)"
        ))
        .bind(&chunk.storage_key)
        .bind(chunk.recording_id.to_string())
        .bind(chunk.camera_id.to_string())
        .bind(SqlTimestamp(chunk.started_at))
        .bind(SqlTimestamp(chunk.ended_at))
        .bind(i64::try_from(chunk.size_bytes).unwrap_or(i64::MAX))
        .bind(chunk.state.as_str())
        .execute(p)
        .await
        .map_err(|e| DbError::from_sqlx("chunk", chunk.storage_key.clone(), e))?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self), fields(key))]
    async fn seal(&self, key: &str, ended_at: Timestamp, size_bytes: u64) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE chunks SET state = 'sealed', ended_at = $1, size_bytes = $2 \
             WHERE storage_key = $3",
        )
        .bind(SqlTimestamp(ended_at))
        .bind(i64::try_from(size_bytes).unwrap_or(i64::MAX))
        .bind(key)
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "chunk",
                id: key.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(key))]
    async fn get(&self, key: &str) -> Result<Option<Chunk>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM chunks WHERE storage_key = $1"
        ))
        .bind(key)
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_chunk)
        .transpose())
    }

    #[instrument(skip(self), fields(limit))]
    async fn list_open(&self, limit: u32) -> Result<Vec<Chunk>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM chunks WHERE state = 'open' \
             ORDER BY started_at ASC LIMIT $1"
        ))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_chunk)
        .collect())
    }

    #[instrument(skip(self), fields(camera_id = %camera_id, limit))]
    async fn list_expired_for_camera(
        &self,
        camera_id: CameraId,
        cutoff: Timestamp,
        limit: u32,
    ) -> Result<Vec<Chunk>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM chunks \
             WHERE camera_id = $1 AND state = 'sealed' AND ended_at < $2 \
             ORDER BY ended_at ASC LIMIT $3"
        ))
        .bind(camera_id.to_string())
        .bind(SqlTimestamp(cutoff))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_chunk)
        .collect())
    }

    #[instrument(skip(self), fields(limit))]
    async fn list_oldest_sealed(&self, limit: u32) -> Result<Vec<Chunk>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM chunks WHERE state = 'sealed' \
             ORDER BY ended_at ASC LIMIT $1"
        ))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_chunk)
        .collect())
    }

    #[instrument(skip(self), fields(key))]
    async fn delete(&self, key: &str) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM chunks WHERE storage_key = $1"
        )
        .bind(key)
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }
}

fn parse_uuid(row: &impl DbRow, column: &str) -> Result<Uuid, DbError> {
    let text: String = row.column(column)?;
    Uuid::parse_str(&text).map_err(|e| DbError::InvalidRow {
        entity: "chunk",
        source: format!("invalid chunk.{column} {text:?}: {e}").into(),
    })
}

fn row_to_chunk(row: &impl DbRow) -> Result<Chunk, DbError> {
    let state: String = row.column("state")?;
    let size_bytes: i64 = row.column("size_bytes")?;
    Ok(Chunk {
        storage_key: row.column("storage_key")?,
        recording_id: RecordingId::from_uuid(parse_uuid(row, "recording_id")?),
        camera_id: CameraId::from_uuid(parse_uuid(row, "camera_id")?),
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        ended_at: row.column::<SqlTimestamp>("ended_at")?.0,
        size_bytes: u64::try_from(size_bytes).unwrap_or(0),
        state: ChunkState::parse(&state).ok_or_else(|| DbError::InvalidRow {
            entity: "chunk",
            source: format!("invalid chunk.state {state:?}").into(),
        })?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use jiff::SignedDuration;

    use super::*;
    use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
    use crate::repositories::recording::{RecordingRepo, SqlxRecordingRepo};
    use crate::repositories::segment::{SegmentRepo, SqlxSegmentRepo};
    use crate::testing::contract_tests;
    use crate::types::{Camera, Segment};
    use falcon_core::{CameraState, SegmentId};

    contract_tests!(
        open_seal_get_round_trip,
        expiry_and_eviction_feeds_take_sealed_chunks_by_end,
        delete_cascades_to_the_fragment_index,
    );

    async fn setup(pool: Pool) -> (Pool, CameraId, RecordingId) {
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
        SqlxCameraRepo::new(pool.clone())
            .create(&cam)
            .await
            .unwrap();
        let rec = SqlxRecordingRepo::new(pool.clone())
            .start(cam.id, Timestamp::now())
            .await
            .unwrap();
        (pool, cam.id, rec.id)
    }

    fn chunk(cam: CameraId, rec: RecordingId, n: u32, started_at: Timestamp) -> Chunk {
        Chunk {
            storage_key: format!("cameras/{cam}/chunk-{n:08}.chunk"),
            recording_id: rec,
            camera_id: cam,
            started_at,
            ended_at: started_at,
            size_bytes: 0,
            state: ChunkState::Open,
        }
    }

    async fn open_seal_get_round_trip(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let repo = SqlxChunkRepo::new(pool);
        let started = Timestamp::now();
        let c = chunk(cam, rec, 0, started);
        repo.open(&c).await.unwrap();
        assert_eq!(repo.get(&c.storage_key).await.unwrap().unwrap(), c);
        assert_eq!(repo.list_open(10).await.unwrap(), vec![c.clone()]);

        let ended = started + SignedDuration::from_secs(60);
        repo.seal(&c.storage_key, ended, 4096).await.unwrap();
        let sealed = repo.get(&c.storage_key).await.unwrap().unwrap();
        assert_eq!(sealed.state, ChunkState::Sealed);
        assert_eq!(sealed.ended_at, ended);
        assert_eq!(sealed.size_bytes, 4096);
        assert!(repo.list_open(10).await.unwrap().is_empty());

        let missing = repo.seal("nope", ended, 1).await.unwrap_err();
        assert!(matches!(missing, DbError::NotFound { .. }));
        let dup = repo.open(&c).await.unwrap_err();
        assert!(matches!(dup, DbError::Conflict { .. }));
    }

    /// Retention sees only sealed chunks that ended before the cutoff, of
    /// its own camera, oldest end first; eviction sees every camera's.
    async fn expiry_and_eviction_feeds_take_sealed_chunks_by_end(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let repo = SqlxChunkRepo::new(pool);
        let base = Timestamp::now() - SignedDuration::from_hours(48);
        for n in [2u32, 0, 1] {
            let start = base + SignedDuration::from_mins(i64::from(n));
            let c = chunk(cam, rec, n, start);
            repo.open(&c).await.unwrap();
            repo.seal(&c.storage_key, start + SignedDuration::from_secs(60), 1)
                .await
                .unwrap();
        }
        // Open, and older than every cutoff: never retention's to take.
        repo.open(&chunk(cam, rec, 9, base - SignedDuration::from_hours(1)))
            .await
            .unwrap();

        let cutoff = base + SignedDuration::from_secs(150);
        let expired = repo.list_expired_for_camera(cam, cutoff, 10).await.unwrap();
        let names: Vec<_> = expired.iter().map(|c| c.storage_key.as_str()).collect();
        assert_eq!(
            names,
            [
                format!("cameras/{cam}/chunk-00000000.chunk"),
                format!("cameras/{cam}/chunk-00000001.chunk"),
            ]
        );
        assert!(
            repo.list_expired_for_camera(CameraId::new(), cutoff, 10)
                .await
                .unwrap()
                .is_empty()
        );
        let oldest = repo.list_oldest_sealed(2).await.unwrap();
        assert_eq!(oldest, expired);
    }

    /// Migration 0010 turns every pre-chunk segment, which was its own
    /// object, into a sealed one-fragment chunk at offset 0, so it stays
    /// readable and retention can delete it. SQLite only: a PostgreSQL
    /// database is new with this backend, so none holds pre-chunk rows.
    #[tokio::test]
    async fn migration_0010_turns_each_legacy_segment_into_a_chunk() {
        let pool = Pool::connect(&falcon_core::DatabaseConfig {
            url: "sqlite::memory:".into(),
            max_connections: 1,
            ..falcon_core::DatabaseConfig::default()
        })
        .await
        .unwrap();
        for sql in [
            include_str!("../../migrations/sqlite/0001_init.sql"),
            include_str!("../../migrations/sqlite/0002_face_recognition.sql"),
            include_str!("../../migrations/sqlite/0003_audit.sql"),
            include_str!("../../migrations/sqlite/0004_recording_init_key.sql"),
            include_str!("../../migrations/sqlite/0005_audio_events.sql"),
            include_str!("../../migrations/sqlite/0006_camera_zones.sql"),
            include_str!("../../migrations/sqlite/0007_event_footage_linkage.sql"),
            include_str!("../../migrations/sqlite/0008_face_match_enrollment_is_a_hint.sql"),
            include_str!("../../migrations/sqlite/0009_event_journal.sql"),
        ] {
            sqlx::raw_sql(sql).execute(pool.sqlite()).await.unwrap();
        }
        let cam = CameraId::new();
        let rec = RecordingId::new();
        let now = SqlTimestamp(Timestamp::now());
        sqlx::query(
            "INSERT INTO cameras (id, name, url, created_at, updated_at) VALUES (?, 'c', 'rtsp://', ?, ?)",
        )
        .bind(cam.to_string())
        .bind(now)
        .bind(now)
        .execute(pool.sqlite())
        .await
        .unwrap();
        sqlx::query("INSERT INTO recordings (id, camera_id, started_at) VALUES (?, ?, ?)")
            .bind(rec.to_string())
            .bind(cam.to_string())
            .bind(now)
            .execute(pool.sqlite())
            .await
            .unwrap();
        for (sequence, size, key) in [(0i64, 100i64, "k/seg-0.m4s"), (1, 200, "k/seg-1.m4s")] {
            sqlx::query(
                "INSERT INTO segments (id, recording_id, camera_id, sequence, started_at, \
                 duration_seconds, size_bytes, storage_key, content_type) \
                 VALUES (?, ?, ?, ?, ?, 2.0, ?, ?, 'video/iso.segment')",
            )
            .bind(SegmentId::new().to_string())
            .bind(rec.to_string())
            .bind(cam.to_string())
            .bind(sequence)
            .bind(now)
            .bind(size)
            .bind(key)
            .execute(pool.sqlite())
            .await
            .unwrap();
        }

        sqlx::raw_sql(include_str!(
            "../../migrations/sqlite/0010_chunked_storage.sql"
        ))
        .execute(pool.sqlite())
        .await
        .unwrap();

        let chunks = SqlxChunkRepo::new(pool.clone());
        let segments = SqlxSegmentRepo::new(pool);
        for (key, size) in [("k/seg-0.m4s", 100u64), ("k/seg-1.m4s", 200)] {
            let chunk = chunks.get(key).await.unwrap().unwrap();
            assert_eq!(chunk.state, ChunkState::Sealed);
            assert_eq!(chunk.size_bytes, size);
            assert_eq!(chunk.recording_id, rec);
            let fragments = segments.list_for_chunk(key).await.unwrap();
            assert_eq!(fragments.len(), 1);
            assert_eq!(fragments[0].byte_offset, 0);
            assert_eq!(fragments[0].size_bytes, size);
        }
    }

    /// Deleting a chunk deletes its fragment rows with it.
    async fn delete_cascades_to_the_fragment_index(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let repo = SqlxChunkRepo::new(pool.clone());
        let segments = SqlxSegmentRepo::new(pool);
        let c = chunk(cam, rec, 0, Timestamp::now());
        repo.open(&c).await.unwrap();
        for (sequence, offset) in [(0u64, 0u64), (1, 100)] {
            segments
                .insert(&Segment {
                    id: SegmentId::new(),
                    recording_id: rec,
                    camera_id: cam,
                    sequence,
                    started_at: Timestamp::now(),
                    duration_seconds: 2.0,
                    size_bytes: 100,
                    storage_key: c.storage_key.clone(),
                    byte_offset: offset,
                    content_type: "video/iso.segment".into(),
                    is_keyframe_aligned: true,
                })
                .await
                .unwrap();
        }
        assert_eq!(
            segments.list_for_chunk(&c.storage_key).await.unwrap().len(),
            2
        );
        repo.delete(&c.storage_key).await.unwrap();
        assert!(repo.get(&c.storage_key).await.unwrap().is_none());
        assert!(
            segments
                .list_for_chunk(&c.storage_key)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
