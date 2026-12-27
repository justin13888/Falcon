//! Recordings: per-camera session boundaries, and who is writing each
//! (migration 0036, adr/0092).

use async_trait::async_trait;
use falcon_core::{CameraId, RecordingId, ReplicaId};
use jiff::{SignedDuration, Timestamp};
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::repositories::camera_lease::on_clock;
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{Recording, RecordingStatus};

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait RecordingRepo: Send + Sync + 'static {
    /// Start a recording under an id of its own.
    async fn start(
        &self,
        camera_id: CameraId,
        started_at: Timestamp,
    ) -> Result<Recording, DbError> {
        self.start_as(RecordingId::new(), camera_id, started_at)
            .await
    }
    /// Start a recording under `id`, which its recorder claimed before
    /// anyone could see the row (adr/0092).
    async fn start_as(
        &self,
        id: RecordingId,
        camera_id: CameraId,
        started_at: Timestamp,
    ) -> Result<Recording, DbError>;
    /// End a recording: its writer's own word, which replaces what another
    /// server made of it meanwhile (adr/0092).
    async fn end(
        &self,
        id: RecordingId,
        ended_at: Timestamp,
        status: RecordingStatus,
    ) -> Result<(), DbError>;
    /// Record the storage key of this recording's init segment (migration
    /// 0004). Called by the recorder after the init upload succeeds.
    async fn set_init_key(&self, id: RecordingId, init_storage_key: &str) -> Result<(), DbError>;
    async fn get(&self, id: RecordingId) -> Result<Option<Recording>, DbError>;
    async fn list_for_camera(
        &self,
        camera_id: CameraId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Recording>, DbError>;
    /// The active recordings no other running server may be writing, oldest
    /// first: this one's own, whose recorders the caller must rule out, and
    /// those of servers that are gone (adr/0092).
    async fn list_abandoned(&self) -> Result<Vec<RecordingId>, DbError>;
    /// End `id` as failed where its last segment does, or at its start when
    /// it has none. Returns `false`, changing nothing, when
    /// [`list_abandoned`](Self::list_abandoned) would not list it any more.
    async fn fail_abandoned(&self, id: RecordingId) -> Result<bool, DbError>;
    /// Set the end of `id`, if it failed, to that of the last segment it has
    /// left, once recovery settled a chunk of it. One with no segment left
    /// keeps its end: footage that is gone was still recorded.
    async fn settle_end(&self, id: RecordingId) -> Result<(), DbError>;
}

/// The condition an active recording meets when no other running server may
/// be writing it. `$1` is this server, NULL for one that is alone; `$now` is
/// the database's clock.
///
/// A row without a writer is of a version before migration 0036, of which
/// other servers may still run. Such a server records a camera only while
/// it holds the lease.
macro_rules! abandoned {
    ($now:expr) => {
        concat!(
            "status = 'active' AND (CAST($1 AS TEXT) IS NULL OR writer = $1 OR CASE \
                WHEN writer IS NULL THEN NOT EXISTS (SELECT 1 FROM camera_leases l \
                    WHERE l.camera_id = recordings.camera_id AND l.holder <> $1 \
                    AND l.expires_at > ",
            $now,
            ") ELSE NOT EXISTS (SELECT 1 FROM replicas r \
                    WHERE r.id = recordings.writer AND r.expires_at > ",
            $now,
            ") END)"
        )
    };
}

/// Within `$tx`, which holds the row's lock, move `$id`'s end to that of its
/// last segment, if it has one. Its own statement, so it sees every segment
/// that was committed before the lock was granted.
macro_rules! end_at_last_segment {
    ($tx:expr, $id:expr) => {
        let last = sqlx::query(
            "SELECT started_at, duration_seconds FROM segments \
             WHERE recording_id = $1 ORDER BY sequence DESC LIMIT 1",
        )
        .bind($id)
        .fetch_optional(&mut *$tx)
        .await?;
        if let Some(last) = last {
            let started_at = last.column::<SqlTimestamp>("started_at")?.0;
            let ended_at = segment_end(started_at, last.column("duration_seconds")?);
            sqlx::query(
                "UPDATE recordings SET ended_at = \
                 CASE WHEN started_at < $1 THEN $1 ELSE started_at END WHERE id = $2",
            )
            .bind(SqlTimestamp(ended_at))
            .bind($id)
            .execute(&mut *$tx)
            .await?;
        }
    };
}

/// Move the end of a recording that failed to `$2` where it is earlier: a
/// segment of it was indexed after another server took its writer for gone
/// (adr/0092). In the transaction that adds the segment, whose foreign key
/// waits for one that is ending the recording.
pub(super) const EXTEND_FAILED: &str =
    "UPDATE recordings SET ended_at = $2 WHERE id = $1 AND status = 'failed' AND ended_at < $2";

/// When a segment of `duration_seconds` that starts at `started_at` ends.
pub(super) fn segment_end(started_at: Timestamp, duration_seconds: f64) -> Timestamp {
    SignedDuration::try_from_secs_f64(duration_seconds)
        .ok()
        .and_then(|length| started_at.checked_add(length).ok())
        .unwrap_or(started_at)
}

#[derive(Debug, Clone)]
pub struct SqlxRecordingRepo {
    pool: Pool,
    writer: Option<ReplicaId>,
}

impl SqlxRecordingRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool, writer: None }
    }

    /// Sign the recordings started from here on as `writer`'s, and tell them
    /// from other replicas'. `None` is a process alone on its database.
    #[must_use]
    pub fn with_writer(self, writer: Option<ReplicaId>) -> Self {
        Self { writer, ..self }
    }

    fn me(&self) -> Option<String> {
        self.writer.map(|id| id.to_string())
    }
}

#[async_trait]
impl RecordingRepo for SqlxRecordingRepo {
    #[instrument(skip(self), fields(camera_id = %camera_id))]
    async fn start_as(
        &self,
        id: RecordingId,
        camera_id: CameraId,
        started_at: Timestamp,
    ) -> Result<Recording, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO recordings (id, camera_id, started_at, status, writer) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(id.to_string())
        .bind(camera_id.to_string())
        .bind(SqlTimestamp(started_at))
        .bind(RecordingStatus::Active.as_str())
        .bind(self.me())
        .execute(p)
        .await?
        .rows_affected());
        Ok(Recording {
            id,
            camera_id,
            started_at,
            ended_at: None,
            status: RecordingStatus::Active,
            init_storage_key: None,
        })
    }

    #[instrument(skip(self), fields(recording_id = %id))]
    async fn end(
        &self,
        id: RecordingId,
        ended_at: Timestamp,
        status: RecordingStatus,
    ) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE recordings SET ended_at = $1, status = $2 WHERE id = $3"
        )
        .bind(SqlTimestamp(ended_at))
        .bind(status.as_str())
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "recording",
                id: id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(recording_id = %id))]
    async fn set_init_key(&self, id: RecordingId, init_storage_key: &str) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE recordings SET init_storage_key = $1 WHERE id = $2"
        )
        .bind(init_storage_key)
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "recording",
                id: id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(recording_id = %id))]
    async fn get(&self, id: RecordingId) -> Result<Option<Recording>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, camera_id, started_at, ended_at, status, init_storage_key \
             FROM recordings WHERE id = $1",
        )
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_recording)
        .transpose())
    }

    #[instrument(skip(self), fields(camera_id = %camera_id, limit, offset))]
    async fn list_for_camera(
        &self,
        camera_id: CameraId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Recording>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, camera_id, started_at, ended_at, status, init_storage_key FROM recordings
             WHERE camera_id = $1 ORDER BY started_at DESC LIMIT $2 OFFSET $3",
        )
        .bind(camera_id.to_string())
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_recording)
        .collect())
    }

    #[instrument(skip(self))]
    async fn list_abandoned(&self) -> Result<Vec<RecordingId>, DbError> {
        let ids: Vec<String> = on_clock!(self.pool, |p| sqlx::query_scalar(concat!(
            "SELECT id FROM recordings WHERE ",
            abandoned!(now!()),
            " ORDER BY started_at ASC"
        ))
        .bind(self.me())
        .fetch_all(p)
        .await?);
        ids.iter()
            .map(|id| parse_id("id", id).map(RecordingId::from_uuid))
            .collect()
    }

    #[instrument(skip(self), fields(recording_id = %id))]
    async fn fail_abandoned(&self, id: RecordingId) -> Result<bool, DbError> {
        let id = id.to_string();
        // PostgreSQL locks the row as a deletion would, which waits for a
        // segment being added to it, and one added later waits for this.
        // One statement, so SQLite takes its write lock before it reads.
        let ended = on_clock!(self.pool, |p| {
            let mut tx = p.begin().await?;
            let ended = sqlx::query(concat!(
                "WITH mine AS MATERIALIZED (SELECT id FROM recordings WHERE id = $2 AND ",
                abandoned!(now!()),
                for_update!(),
                ") UPDATE recordings SET status = 'failed', ended_at = started_at \
                 WHERE id IN (SELECT id FROM mine) AND ",
                abandoned!(now!()),
            ))
            .bind(self.me())
            .bind(&id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if ended > 0 {
                end_at_last_segment!(tx, &id);
            }
            tx.commit().await?;
            ended
        });
        Ok(ended > 0)
    }

    #[instrument(skip(self), fields(recording_id = %id))]
    async fn settle_end(&self, id: RecordingId) -> Result<(), DbError> {
        let id = id.to_string();
        on_clock!(self.pool, |p| {
            let mut tx = p.begin().await?;
            // Changes nothing, but takes the locks of `fail_abandoned`.
            let failed = sqlx::query(concat!(
                "WITH mine AS MATERIALIZED (SELECT id FROM recordings \
                 WHERE id = $1 AND status = 'failed'",
                for_update!(),
                ") UPDATE recordings SET ended_at = ended_at \
                 WHERE id IN (SELECT id FROM mine) AND status = 'failed'"
            ))
            .bind(&id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if failed > 0 {
                end_at_last_segment!(tx, &id);
            }
            tx.commit().await?;
        });
        Ok(())
    }
}

fn parse_id(column: &str, text: &str) -> Result<Uuid, DbError> {
    Uuid::parse_str(text).map_err(|e| DbError::InvalidRow {
        entity: "recording",
        source: format!("invalid recording.{column} {text:?}: {e}").into(),
    })
}

fn row_to_recording(row: &impl DbRow) -> Result<Recording, DbError> {
    let id_str: String = row.column("id")?;
    let camera_id_str: String = row.column("camera_id")?;
    let status_str: String = row.column("status")?;
    let id = parse_id("id", &id_str)?;
    let camera_id = parse_id("camera_id", &camera_id_str)?;
    let status = RecordingStatus::parse(&status_str).ok_or_else(|| DbError::InvalidRow {
        entity: "recording",
        source: format!("invalid recording.status {status_str:?}").into(),
    })?;
    Ok(Recording {
        id: RecordingId::from_uuid(id),
        camera_id: CameraId::from_uuid(camera_id),
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        ended_at: row.column::<Option<SqlTimestamp>>("ended_at")?.map(|t| t.0),
        status,
        init_storage_key: row.column("init_storage_key")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod abandoned_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use jiff::{SignedDuration, Timestamp};

    use super::*;
    use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
    use crate::testing::contract_tests;

    contract_tests!(
        start_end_round_trip,
        init_key_starts_null_and_round_trips,
        set_init_key_missing_recording_is_not_found,
        list_for_camera_orders_by_started_desc,
    );
    use crate::types::Camera;
    use falcon_core::CameraState;

    async fn make_camera(repo: &SqlxCameraRepo) -> CameraId {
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
        repo.create(&cam).await.unwrap();
        cam.id
    }

    async fn start_end_round_trip(pool: Pool) {
        let cams = SqlxCameraRepo::new(pool.clone());
        let cid = make_camera(&cams).await;
        let recs = SqlxRecordingRepo::new(pool);
        let now = Timestamp::now();
        let r = recs.start(cid, now).await.unwrap();
        assert_eq!(r.status, RecordingStatus::Active);
        recs.end(
            r.id,
            now + SignedDuration::from_secs(60),
            RecordingStatus::Completed,
        )
        .await
        .unwrap();
        let got = recs.get(r.id).await.unwrap().unwrap();
        assert_eq!(got.status, RecordingStatus::Completed);
        assert!(got.ended_at.is_some());
    }

    async fn init_key_starts_null_and_round_trips(pool: Pool) {
        // Exercises migration 0004 applied on top of 0001-0003: the
        // `init_storage_key` column exists, defaults to NULL on a fresh row,
        // and the setter persists a value read back by `get`.
        let cams = SqlxCameraRepo::new(pool.clone());
        let cid = make_camera(&cams).await;
        let recs = SqlxRecordingRepo::new(pool);
        let r = recs.start(cid, Timestamp::now()).await.unwrap();
        assert_eq!(r.init_storage_key, None);
        assert_eq!(
            recs.get(r.id).await.unwrap().unwrap().init_storage_key,
            None
        );

        let key = format!("cameras/{cid}/segments/recording-{}/init.m4s", r.id);
        recs.set_init_key(r.id, &key).await.unwrap();
        assert_eq!(
            recs.get(r.id).await.unwrap().unwrap().init_storage_key,
            Some(key)
        );
    }

    async fn set_init_key_missing_recording_is_not_found(pool: Pool) {
        let recs = SqlxRecordingRepo::new(pool);
        let err = recs
            .set_init_key(RecordingId::new(), "cameras/x/init.m4s")
            .await
            .unwrap_err();
        assert!(matches!(err, DbError::NotFound { .. }));
    }

    async fn list_for_camera_orders_by_started_desc(pool: Pool) {
        let cams = SqlxCameraRepo::new(pool.clone());
        let cid = make_camera(&cams).await;
        let recs = SqlxRecordingRepo::new(pool);
        let t0 = Timestamp::now();
        let r1 = recs.start(cid, t0).await.unwrap();
        let r2 = recs
            .start(cid, t0 + SignedDuration::from_secs(1))
            .await
            .unwrap();
        let list = recs.list_for_camera(cid, 10, 0).await.unwrap();
        assert_eq!(list[0].id, r2.id);
        assert_eq!(list[1].id, r1.id);
    }
}
