//! Detection events emitted by the CV pipeline.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use falcon_core::{CameraId, EventId, RecordingId, SegmentId};
use sqlx::Row;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::Pool;
use crate::types::DetectionEventRow;

#[derive(Debug, Clone, Default)]
pub struct DetectionFilter {
    pub camera_id: Option<CameraId>,
    pub label: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub only_unacknowledged: bool,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait DetectionRepo: Send + Sync + 'static {
    async fn insert(&self, event: &DetectionEventRow) -> Result<(), DbError>;
    async fn acknowledge(
        &self,
        id: EventId,
        at: DateTime<Utc>,
    ) -> Result<(), DbError>;
    async fn list(
        &self,
        filter: &DetectionFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<DetectionEventRow>, DbError>;
    async fn count(&self, filter: &DetectionFilter) -> Result<u64, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxDetectionRepo {
    pool: Pool,
}

impl SqlxDetectionRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl DetectionRepo for SqlxDetectionRepo {
    #[instrument(skip(self), fields(event_id = %event.id))]
    async fn insert(&self, event: &DetectionEventRow) -> Result<(), DbError> {
        sqlx::query(
            "INSERT INTO detection_events
             (id, camera_id, recording_id, segment_id, occurred_at, label, confidence,
              bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax, acknowledged_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(event.id.to_string())
        .bind(event.camera_id.to_string())
        .bind(event.recording_id.map(|id| id.to_string()))
        .bind(event.segment_id.map(|id| id.to_string()))
        .bind(event.occurred_at)
        .bind(&event.label)
        .bind(event.confidence)
        .bind(event.bbox[0])
        .bind(event.bbox[1])
        .bind(event.bbox[2])
        .bind(event.bbox[3])
        .bind(event.acknowledged_at)
        .execute(self.pool.inner())
        .await?;
        Ok(())
    }

    #[instrument(skip(self), fields(event_id = %id))]
    async fn acknowledge(&self, id: EventId, at: DateTime<Utc>) -> Result<(), DbError> {
        let res = sqlx::query("UPDATE detection_events SET acknowledged_at = ? WHERE id = ?")
            .bind(at)
            .bind(id.to_string())
            .execute(self.pool.inner())
            .await?;
        if res.rows_affected() == 0 {
            return Err(DbError::NotFound {
                entity: "detection_event",
                id: id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self, filter))]
    async fn list(
        &self,
        filter: &DetectionFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<DetectionEventRow>, DbError> {
        let mut q = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT id, camera_id, recording_id, segment_id, occurred_at, label, confidence,
                    bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax, acknowledged_at
             FROM detection_events WHERE 1=1",
        );
        if let Some(cid) = filter.camera_id {
            q.push(" AND camera_id = ").push_bind(cid.to_string());
        }
        if let Some(label) = &filter.label {
            q.push(" AND label = ").push_bind(label.clone());
        }
        if let Some(since) = filter.since {
            q.push(" AND occurred_at >= ").push_bind(since);
        }
        if let Some(until) = filter.until {
            q.push(" AND occurred_at < ").push_bind(until);
        }
        if filter.only_unacknowledged {
            q.push(" AND acknowledged_at IS NULL");
        }
        q.push(" ORDER BY occurred_at DESC LIMIT ").push_bind(limit);
        q.push(" OFFSET ").push_bind(offset);

        let rows = q.build().fetch_all(self.pool.inner()).await?;
        rows.into_iter().map(row_to_detection).collect()
    }

    #[instrument(skip(self, filter))]
    async fn count(&self, filter: &DetectionFilter) -> Result<u64, DbError> {
        let mut q = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT COUNT(*) FROM detection_events WHERE 1=1",
        );
        if let Some(cid) = filter.camera_id {
            q.push(" AND camera_id = ").push_bind(cid.to_string());
        }
        if let Some(label) = &filter.label {
            q.push(" AND label = ").push_bind(label.clone());
        }
        if let Some(since) = filter.since {
            q.push(" AND occurred_at >= ").push_bind(since);
        }
        if let Some(until) = filter.until {
            q.push(" AND occurred_at < ").push_bind(until);
        }
        if filter.only_unacknowledged {
            q.push(" AND acknowledged_at IS NULL");
        }
        let row = q.build().fetch_one(self.pool.inner()).await?;
        let count: i64 = row.try_get(0)?;
        Ok(u64::try_from(count).unwrap_or(0))
    }
}

fn row_to_detection(row: sqlx::sqlite::SqliteRow) -> Result<DetectionEventRow, DbError> {
    let id_str: String = row.try_get("id")?;
    let cid_str: String = row.try_get("camera_id")?;
    let rid_str: Option<String> = row.try_get("recording_id")?;
    let sid_str: Option<String> = row.try_get("segment_id")?;
    let id = Uuid::parse_str(&id_str).map_err(|e| DbError::InvalidRow {
        entity: "detection_event",
        source: anyhow::anyhow!("invalid id {id_str:?}: {e}"),
    })?;
    let cid = Uuid::parse_str(&cid_str).map_err(|e| DbError::InvalidRow {
        entity: "detection_event",
        source: anyhow::anyhow!("invalid camera_id {cid_str:?}: {e}"),
    })?;
    let rid = rid_str
        .map(|s| Uuid::parse_str(&s).map(RecordingId::from_uuid))
        .transpose()
        .map_err(|e| DbError::InvalidRow {
            entity: "detection_event",
            source: anyhow::anyhow!("invalid recording_id: {e}"),
        })?;
    let sid = sid_str
        .map(|s| Uuid::parse_str(&s).map(SegmentId::from_uuid))
        .transpose()
        .map_err(|e| DbError::InvalidRow {
            entity: "detection_event",
            source: anyhow::anyhow!("invalid segment_id: {e}"),
        })?;
    Ok(DetectionEventRow {
        id: EventId::from_uuid(id),
        camera_id: CameraId::from_uuid(cid),
        recording_id: rid,
        segment_id: sid,
        occurred_at: row.try_get("occurred_at")?,
        label: row.try_get("label")?,
        confidence: row.try_get("confidence")?,
        bbox: [
            row.try_get("bbox_xmin")?,
            row.try_get("bbox_ymin")?,
            row.try_get("bbox_xmax")?,
            row.try_get("bbox_ymax")?,
        ],
        acknowledged_at: row.try_get("acknowledged_at")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use chrono::Duration;

    use super::*;

    fn make_event(cid: CameraId, label: &str, at: DateTime<Utc>) -> DetectionEventRow {
        DetectionEventRow {
            id: EventId::new(),
            camera_id: cid,
            recording_id: None,
            segment_id: None,
            occurred_at: at,
            label: label.into(),
            confidence: 0.9,
            bbox: [0.0, 0.0, 1.0, 1.0],
            acknowledged_at: None,
        }
    }

    #[tokio::test]
    async fn insert_list_acknowledge() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxDetectionRepo::new(pool);
        let cid = CameraId::new();
        let now = Utc::now();
        let e1 = make_event(cid, "person", now);
        let e2 = make_event(cid, "car", now + Duration::seconds(1));
        repo.insert(&e1).await.unwrap();
        repo.insert(&e2).await.unwrap();

        let list = repo
            .list(&DetectionFilter::default(), 10, 0)
            .await
            .unwrap();
        assert_eq!(list.len(), 2);
        // Newest first.
        assert_eq!(list[0].id, e2.id);

        repo.acknowledge(e1.id, Utc::now()).await.unwrap();
        let only_open = repo
            .list(
                &DetectionFilter {
                    only_unacknowledged: true,
                    ..Default::default()
                },
                10,
                0,
            )
            .await
            .unwrap();
        assert_eq!(only_open.len(), 1);
        assert_eq!(only_open[0].id, e2.id);
    }

    #[tokio::test]
    async fn filter_by_label_and_time() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxDetectionRepo::new(pool);
        let cid = CameraId::new();
        let base = Utc::now();
        repo.insert(&make_event(cid, "person", base - Duration::hours(2))).await.unwrap();
        repo.insert(&make_event(cid, "car", base - Duration::hours(1))).await.unwrap();
        repo.insert(&make_event(cid, "person", base)).await.unwrap();

        let filtered = repo
            .list(
                &DetectionFilter {
                    label: Some("person".into()),
                    since: Some(base - Duration::hours(3)),
                    until: Some(base + Duration::seconds(1)),
                    ..Default::default()
                },
                10,
                0,
            )
            .await
            .unwrap();
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().all(|e| e.label == "person"));
        assert_eq!(
            repo.count(&DetectionFilter {
                label: Some("person".into()),
                ..Default::default()
            })
            .await
            .unwrap(),
            2
        );
    }
}
