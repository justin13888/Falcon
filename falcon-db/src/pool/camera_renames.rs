//! The cameras migration 35 renamed so that each has a name of its own
//! (adr/0089).

use tracing::warn;

use super::{Pool, on_pool};
use crate::error::DbError;
use crate::row::DbRow;

/// The migration that renames cameras and adds the index on their names.
const VERSION: i64 = 35;

/// A camera that shared its name with an older one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CameraRename {
    pub(crate) camera_id: String,
    pub(crate) from: String,
    pub(crate) to: String,
}

impl CameraRename {
    pub(super) fn log(&self) {
        let Self {
            camera_id,
            from,
            to,
        } = self;
        warn!(%camera_id, %from, %to, "camera renamed: an older one has the same name");
    }
}

/// Whether `pool` is an existing database the migration has yet to run on. A
/// new one has no table of migrations, and no cameras either.
pub(super) async fn pending(pool: &Pool) -> bool {
    let applied: Result<Option<i64>, sqlx::Error> = on_pool!(pool, |p| {
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE version = $1")
            .bind(VERSION)
            .fetch_optional(p)
            .await
    });
    matches!(applied, Ok(None))
}

/// What the migration did, from the audit entries it wrote.
pub(super) async fn read(pool: &Pool) -> Result<Vec<CameraRename>, DbError> {
    fn decode(row: &impl DbRow) -> Result<CameraRename, DbError> {
        let details: String = row.column("details_json")?;
        let details: serde_json::Value =
            serde_json::from_str(&details).map_err(|e| DbError::InvalidRow {
                entity: "audit_log",
                source: e.into(),
            })?;
        let name = |key: &str| {
            let name = details.get(key).and_then(serde_json::Value::as_str);
            name.unwrap_or_default().to_owned()
        };
        Ok(CameraRename {
            camera_id: row.column("resource_id")?,
            from: name("from"),
            to: name("to"),
        })
    }
    on_pool!(pool, |p| {
        sqlx::query(
            "SELECT resource_id, details_json FROM audit_log
             WHERE action = 'camera.rename' AND actor = 'system' ORDER BY resource_id",
        )
        .fetch_all(p)
        .await?
        .iter()
        .map(decode)
        .collect()
    })
}
