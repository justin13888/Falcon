//! Append-only audit log.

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
use crate::types::AuditLogEntry;

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait AuditRepo: Send + Sync + 'static {
    async fn record(&self, entry: &AuditLogEntry) -> Result<(), DbError>;
    async fn list(
        &self,
        since: Option<Timestamp>,
        resource: Option<String>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<AuditLogEntry>, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxAuditRepo {
    pool: Pool,
}

impl SqlxAuditRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl AuditRepo for SqlxAuditRepo {
    #[instrument(skip(self, entry), fields(action = %entry.action, resource = %entry.resource))]
    async fn record(&self, entry: &AuditLogEntry) -> Result<(), DbError> {
        let details = entry
            .details
            .as_ref()
            .map(|v| {
                serde_json::to_string(v).map_err(|e| DbError::InvalidRow {
                    entity: "audit_log",
                    source: format!("failed to serialize details: {e}").into(),
                })
            })
            .transpose()?;
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO audit_log
             (id, occurred_at, actor, action, resource, resource_id, details_json)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(entry.id.to_string())
        .bind(SqlTimestamp(entry.occurred_at))
        .bind(&entry.actor)
        .bind(&entry.action)
        .bind(&entry.resource)
        .bind(entry.resource_id.as_deref())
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
        resource: Option<String>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<AuditLogEntry>, DbError> {
        on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(
                "SELECT id, occurred_at, actor, action, resource, resource_id, details_json
                 FROM audit_log WHERE 1=1",
            );
            if let Some(since) = since {
                q.push(" AND occurred_at >= ")
                    .push_bind(SqlTimestamp(since));
            }
            if let Some(resource) = resource {
                q.push(" AND resource = ").push_bind(resource);
            }
            q.push(" ORDER BY occurred_at DESC LIMIT ")
                .push_bind(i64::from(limit))
                .push(" OFFSET ")
                .push_bind(i64::from(offset));
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_entry)
                .collect()
        })
    }
}

fn row_to_entry(row: &impl DbRow) -> Result<AuditLogEntry, DbError> {
    let id_str: String = row.column("id")?;
    let id = Uuid::parse_str(&id_str).map_err(|e| DbError::InvalidRow {
        entity: "audit_log",
        source: format!("invalid id {id_str:?}: {e}").into(),
    })?;
    let details_str: Option<String> = row.column("details_json")?;
    let details = details_str
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| DbError::InvalidRow {
            entity: "audit_log",
            source: format!("invalid details_json: {e}").into(),
        })?;
    Ok(AuditLogEntry {
        id: EventId::from_uuid(id),
        occurred_at: row.column::<SqlTimestamp>("occurred_at")?.0,
        actor: row.column("actor")?,
        action: row.column("action")?,
        resource: row.column("resource")?,
        resource_id: row.column("resource_id")?,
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
        let repo = SqlxAuditRepo::new(pool);
        let e = AuditLogEntry {
            id: EventId::new(),
            occurred_at: Timestamp::now(),
            actor: "user:abc".into(),
            action: "camera.create".into(),
            resource: "camera".into(),
            resource_id: Some("cam-1".into()),
            details: Some(serde_json::json!({"name": "front"})),
        };
        repo.record(&e).await.unwrap();
        let list = repo.list(None, Some("camera".into()), 10, 0).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].action, "camera.create");
    }

    #[tokio::test]
    async fn list_paginates_newest_first() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxAuditRepo::new(pool);
        for i in 0..4 {
            let e = AuditLogEntry {
                id: EventId::new(),
                occurred_at: Timestamp::now() + jiff::SignedDuration::from_secs(i),
                actor: "user:abc".into(),
                action: format!("a{i}"),
                resource: "camera".into(),
                resource_id: None,
                details: None,
            };
            repo.record(&e).await.unwrap();
        }
        let page = repo.list(None, None, 2, 0).await.unwrap();
        assert_eq!(
            page.iter().map(|e| e.action.as_str()).collect::<Vec<_>>(),
            vec!["a3", "a2"]
        );
        let page = repo.list(None, None, 2, 2).await.unwrap();
        assert_eq!(
            page.iter().map(|e| e.action.as_str()).collect::<Vec<_>>(),
            vec!["a1", "a0"]
        );
    }
}
