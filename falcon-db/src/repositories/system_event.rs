//! System events — operational messages emitted by long-running tasks.

use async_trait::async_trait;
use falcon_core::EventId;
use jiff::Timestamp;
use sqlx::QueryBuilder;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{SystemEventRow, SystemEventSeverity};

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait SystemEventRepo: Send + Sync + 'static {
    async fn record(&self, event: &SystemEventRow) -> Result<(), DbError>;
    async fn list(
        &self,
        since: Option<Timestamp>,
        component: Option<String>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<SystemEventRow>, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxSystemEventRepo {
    pool: Pool,
}

impl SqlxSystemEventRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl SystemEventRepo for SqlxSystemEventRepo {
    #[instrument(skip(self, event), fields(event_id = %event.id, component = %event.component, severity = event.severity.as_str()))]
    async fn record(&self, event: &SystemEventRow) -> Result<(), DbError> {
        let details = event
            .details
            .as_ref()
            .map(|v| {
                serde_json::to_string(v).map_err(|e| DbError::InvalidRow {
                    entity: "system_event",
                    source: format!("failed to serialize details: {e}").into(),
                })
            })
            .transpose()?;
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO system_events
             (id, occurred_at, component, severity, message, details_json)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(event.id.to_string())
        .bind(SqlTimestamp(event.occurred_at))
        .bind(&event.component)
        .bind(event.severity.as_str())
        .bind(&event.message)
        .bind(details)
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self), fields(limit, offset))]
    async fn list(
        &self,
        since: Option<Timestamp>,
        component: Option<String>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<SystemEventRow>, DbError> {
        on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(
                "SELECT id, occurred_at, component, severity, message, details_json FROM system_events WHERE 1=1",
            );
            if let Some(since) = since {
                q.push(" AND occurred_at >= ")
                    .push_bind(SqlTimestamp(since));
            }
            if let Some(component) = component {
                q.push(" AND component = ").push_bind(component);
            }
            q.push(" ORDER BY occurred_at DESC LIMIT ")
                .push_bind(i64::from(limit))
                .push(" OFFSET ")
                .push_bind(i64::from(offset));
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_event)
                .collect()
        })
    }
}

fn row_to_event(row: &impl DbRow) -> Result<SystemEventRow, DbError> {
    let id_str: String = row.column("id")?;
    let sev_str: String = row.column("severity")?;
    let id = Uuid::parse_str(&id_str).map_err(|e| DbError::InvalidRow {
        entity: "system_event",
        source: format!("invalid id {id_str:?}: {e}").into(),
    })?;
    let severity = SystemEventSeverity::parse(&sev_str).ok_or_else(|| DbError::InvalidRow {
        entity: "system_event",
        source: format!("invalid severity {sev_str:?}").into(),
    })?;
    let details_str: Option<String> = row.column("details_json")?;
    let details = details_str
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| DbError::InvalidRow {
            entity: "system_event",
            source: format!("invalid details_json: {e}").into(),
        })?;
    Ok(SystemEventRow {
        id: EventId::from_uuid(id),
        occurred_at: row.column::<SqlTimestamp>("occurred_at")?.0,
        component: row.column("component")?,
        severity,
        message: row.column("message")?,
        details,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn record_and_list() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxSystemEventRepo::new(pool);
        let evt = SystemEventRow {
            id: EventId::new(),
            occurred_at: Timestamp::now(),
            component: "camera-supervisor".into(),
            severity: SystemEventSeverity::Warn,
            message: "camera dropped frames".into(),
            details: Some(serde_json::json!({"dropped": 17})),
        };
        repo.record(&evt).await.unwrap();
        let list = repo.list(None, None, 10, 0).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].severity, SystemEventSeverity::Warn);
        assert_eq!(list[0].details, Some(serde_json::json!({"dropped": 17})));
    }

    #[tokio::test]
    async fn list_paginates_newest_first() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxSystemEventRepo::new(pool);
        for i in 0..4 {
            let evt = SystemEventRow {
                id: EventId::new(),
                occurred_at: Timestamp::now() + jiff::SignedDuration::from_secs(i),
                component: "c".into(),
                severity: SystemEventSeverity::Info,
                message: format!("m{i}"),
                details: None,
            };
            repo.record(&evt).await.unwrap();
        }
        let page = repo.list(None, None, 2, 0).await.unwrap();
        assert_eq!(
            page.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(),
            vec!["m3", "m2"]
        );
        let page = repo.list(None, None, 2, 2).await.unwrap();
        assert_eq!(
            page.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(),
            vec!["m1", "m0"]
        );
    }
}
