//! Audio events emitted by the sound-event classification subsystem
//! ([cv/audio](../../../docs/cv/audio.md), [db/schema](../../../docs/db/schema.md)
//! migration 0005). The contract mirrors [`DetectionRepo`](super::detection)
//! exactly: plain `insert` (fresh `EventId`, no conflict classification),
//! `acknowledge` (0 rows → `NotFound`), and a filtered `list`/`count` pair
//! ordered `occurred_at DESC LIMIT ? OFFSET ?`.

use async_trait::async_trait;
use falcon_core::{CameraId, EventId, RecordingId, SegmentId};
use jiff::Timestamp;
use sqlx::encode::Encode;
use sqlx::types::Type;
use sqlx::{Database, QueryBuilder};
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::AudioEventRow;

/// Filter over `audio_events` — field-for-field the shape of
/// [`super::DetectionFilter`]: `since` is inclusive (`>=`), `until`
/// exclusive (`<`).
#[derive(Debug, Clone, Default)]
pub struct AudioFilter {
    pub camera_id: Option<CameraId>,
    pub label: Option<String>,
    pub since: Option<Timestamp>,
    pub until: Option<Timestamp>,
    pub only_unacknowledged: bool,
    /// Only these cameras' rows: the cameras a caller is granted
    /// (adr/0005). `None` is every camera; an empty set matches nothing.
    pub cameras: Option<Vec<CameraId>>,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait AudioRepo: Send + Sync + 'static {
    async fn insert(&self, event: &AudioEventRow) -> Result<(), DbError>;
    async fn acknowledge(&self, id: EventId, at: Timestamp) -> Result<(), DbError>;
    /// One event, to check its camera before acting on it.
    async fn get(&self, id: EventId) -> Result<Option<AudioEventRow>, DbError>;
    async fn list(
        &self,
        filter: &AudioFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<AudioEventRow>, DbError>;
    async fn count(&self, filter: &AudioFilter) -> Result<u64, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxAudioRepo {
    pool: Pool,
}

impl SqlxAudioRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// Append the shared `AudioFilter` predicates to a query of either backend.
fn push_filter<DB>(q: &mut QueryBuilder<DB>, filter: &AudioFilter)
where
    DB: Database,
    String: for<'t> Encode<'t, DB> + Type<DB>,
    SqlTimestamp: for<'t> Encode<'t, DB> + Type<DB>,
{
    if let Some(cid) = filter.camera_id {
        q.push(" AND camera_id = ").push_bind(cid.to_string());
    }
    if let Some(cameras) = &filter.cameras {
        super::push_camera_set(q, cameras);
    }
    if let Some(label) = &filter.label {
        q.push(" AND label = ").push_bind(label.clone());
    }
    if let Some(since) = filter.since {
        q.push(" AND occurred_at >= ")
            .push_bind(SqlTimestamp(since));
    }
    if let Some(until) = filter.until {
        q.push(" AND occurred_at < ").push_bind(SqlTimestamp(until));
    }
    if filter.only_unacknowledged {
        q.push(" AND acknowledged_at IS NULL");
    }
}

#[async_trait]
impl AudioRepo for SqlxAudioRepo {
    #[instrument(skip(self), fields(event_id = %event.id))]
    async fn insert(&self, event: &AudioEventRow) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO audio_events
             (id, camera_id, recording_id, segment_id, occurred_at, label, confidence,
              acknowledged_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(event.id.to_string())
        .bind(event.camera_id.to_string())
        .bind(event.recording_id.map(|id| id.to_string()))
        .bind(event.segment_id.map(|id| id.to_string()))
        .bind(SqlTimestamp(event.occurred_at))
        .bind(&event.label)
        .bind(event.confidence)
        .bind(event.acknowledged_at.map(SqlTimestamp))
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self), fields(event_id = %id))]
    async fn acknowledge(&self, id: EventId, at: Timestamp) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE audio_events SET acknowledged_at = $1 WHERE id = $2"
        )
        .bind(SqlTimestamp(at))
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "audio_event",
                id: id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(event_id = %id))]
    async fn get(&self, id: EventId) -> Result<Option<AudioEventRow>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, camera_id, recording_id, segment_id, occurred_at, label, confidence,
                    acknowledged_at
             FROM audio_events WHERE id = $1",
        )
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_audio_event)
        .transpose())
    }

    #[instrument(skip(self, filter))]
    async fn list(
        &self,
        filter: &AudioFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<AudioEventRow>, DbError> {
        on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(
                "SELECT id, camera_id, recording_id, segment_id, occurred_at, label, confidence,
                        acknowledged_at
                 FROM audio_events WHERE 1=1",
            );
            push_filter(&mut q, filter);
            q.push(" ORDER BY occurred_at DESC LIMIT ")
                .push_bind(i64::from(limit));
            q.push(" OFFSET ").push_bind(i64::from(offset));
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_audio_event)
                .collect()
        })
    }

    #[instrument(skip(self, filter))]
    async fn count(&self, filter: &AudioFilter) -> Result<u64, DbError> {
        let count: i64 = on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new("SELECT COUNT(*) FROM audio_events WHERE 1=1");
            push_filter(&mut q, filter);
            q.build_query_scalar().fetch_one(p).await?
        });
        Ok(u64::try_from(count).unwrap_or(0))
    }
}

fn row_to_audio_event(row: &impl DbRow) -> Result<AudioEventRow, DbError> {
    let id_str: String = row.column("id")?;
    let cid_str: String = row.column("camera_id")?;
    let rid_str: Option<String> = row.column("recording_id")?;
    let sid_str: Option<String> = row.column("segment_id")?;
    let id = Uuid::parse_str(&id_str).map_err(|e| DbError::InvalidRow {
        entity: "audio_event",
        source: format!("invalid id {id_str:?}: {e}").into(),
    })?;
    let cid = Uuid::parse_str(&cid_str).map_err(|e| DbError::InvalidRow {
        entity: "audio_event",
        source: format!("invalid camera_id {cid_str:?}: {e}").into(),
    })?;
    let rid = rid_str
        .map(|s| Uuid::parse_str(&s).map(RecordingId::from_uuid))
        .transpose()
        .map_err(|e| DbError::InvalidRow {
            entity: "audio_event",
            source: format!("invalid recording_id: {e}").into(),
        })?;
    let sid = sid_str
        .map(|s| Uuid::parse_str(&s).map(SegmentId::from_uuid))
        .transpose()
        .map_err(|e| DbError::InvalidRow {
            entity: "audio_event",
            source: format!("invalid segment_id: {e}").into(),
        })?;
    Ok(AudioEventRow {
        id: EventId::from_uuid(id),
        camera_id: CameraId::from_uuid(cid),
        recording_id: rid,
        segment_id: sid,
        occurred_at: row.column::<SqlTimestamp>("occurred_at")?.0,
        label: row.column("label")?,
        confidence: row.column("confidence")?,
        acknowledged_at: row
            .column::<Option<SqlTimestamp>>("acknowledged_at")?
            .map(|t| t.0),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use jiff::{SignedDuration, Timestamp};

    use super::*;
    use crate::testing::contract_tests;

    contract_tests!(
        insert_list_acknowledge,
        acknowledge_unknown_id_is_not_found,
        filter_by_label_camera_and_time,
        audio_events_survive_camera_deletion_and_need_no_camera_row,
    );

    fn make_event(cid: CameraId, label: &str, at: Timestamp) -> AudioEventRow {
        AudioEventRow {
            id: EventId::new(),
            camera_id: cid,
            recording_id: None,
            segment_id: None,
            occurred_at: at,
            label: label.into(),
            confidence: 0.8,
            acknowledged_at: None,
        }
    }

    /// S68: insert / newest-first list / acknowledge — the `DetectionRepo`
    /// contract, mirrored (db/schema.md migration 0005).
    async fn insert_list_acknowledge(pool: Pool) {
        let repo = SqlxAudioRepo::new(pool);
        let cid = CameraId::new();
        let now = Timestamp::now();
        let e1 = make_event(cid, "glass_break", now);
        let e2 = make_event(cid, "alarm", now + SignedDuration::from_secs(1));
        repo.insert(&e1).await.unwrap();
        repo.insert(&e2).await.unwrap();

        let list = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, e2.id, "newest first");
        assert_eq!(repo.get(e1.id).await.unwrap(), Some(e1.clone()));
        assert_eq!(repo.get(EventId::new()).await.unwrap(), None);

        repo.acknowledge(e1.id, Timestamp::now()).await.unwrap();
        let open = repo
            .list(
                &AudioFilter {
                    only_unacknowledged: true,
                    ..Default::default()
                },
                10,
                0,
            )
            .await
            .unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, e2.id);
    }

    async fn acknowledge_unknown_id_is_not_found(pool: Pool) {
        let repo = SqlxAudioRepo::new(pool);
        let err = repo
            .acknowledge(EventId::new(), Timestamp::now())
            .await
            .unwrap_err();
        assert!(matches!(err, DbError::NotFound { entity, .. } if entity == "audio_event"));
    }

    async fn filter_by_label_camera_and_time(pool: Pool) {
        let repo = SqlxAudioRepo::new(pool);
        let (a, b) = (CameraId::new(), CameraId::new());
        let base = Timestamp::now();
        repo.insert(&make_event(
            a,
            "speech",
            base - SignedDuration::from_hours(2),
        ))
        .await
        .unwrap();
        repo.insert(&make_event(
            a,
            "alarm",
            base - SignedDuration::from_hours(1),
        ))
        .await
        .unwrap();
        repo.insert(&make_event(b, "alarm", base)).await.unwrap();

        let filtered = repo
            .list(
                &AudioFilter {
                    camera_id: Some(a),
                    label: Some("alarm".into()),
                    since: Some(base - SignedDuration::from_hours(3)),
                    until: Some(base + SignedDuration::from_secs(1)),
                    ..Default::default()
                },
                10,
                0,
            )
            .await
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].camera_id, a);
        assert_eq!(
            repo.count(&AudioFilter {
                label: Some("alarm".into()),
                ..Default::default()
            })
            .await
            .unwrap(),
            2
        );
        // A granted camera set (adr/0005) bounds the rows.
        assert_eq!(
            repo.count(&AudioFilter {
                cameras: Some(vec![b]),
                ..Default::default()
            })
            .await
            .unwrap(),
            1
        );
        // `until` is exclusive: an event exactly at `until` is excluded.
        let excl = repo
            .list(
                &AudioFilter {
                    camera_id: Some(b),
                    until: Some(base),
                    ..Default::default()
                },
                10,
                0,
            )
            .await
            .unwrap();
        assert!(excl.is_empty());
    }

    /// db/schema.md D6: `audio_events` carries no FKs — rows survive camera
    /// deletion, and inserts never fail because the camera vanished.
    async fn audio_events_survive_camera_deletion_and_need_no_camera_row(pool: Pool) {
        let repo = SqlxAudioRepo::new(pool);
        // No `cameras` row exists for this id at all — insert must succeed.
        let cid = CameraId::new();
        repo.insert(&make_event(cid, "sharp_sound", Timestamp::now()))
            .await
            .unwrap();
        assert_eq!(repo.count(&AudioFilter::default()).await.unwrap(), 1);
    }
}
