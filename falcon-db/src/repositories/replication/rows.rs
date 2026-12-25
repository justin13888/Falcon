//! Decoding replication rows.

use falcon_core::ReplicaBacklog;

use super::{E, ReplicationOp, ReplicationStatus, ReplicationTask};
use crate::error::DbError;
use crate::row::DbRow;
use crate::time::SqlTimestamp;

pub(super) fn invalid(detail: String) -> DbError {
    DbError::InvalidRow {
        entity: E,
        source: detail.into(),
    }
}

fn count(row: &impl DbRow, column: &str) -> Result<u64, DbError> {
    let value: i64 = row.column(column)?;
    Ok(u64::try_from(value).unwrap_or(0))
}

pub(super) fn row_to_object(row: &impl DbRow) -> Result<(String, u64), DbError> {
    Ok((row.column("storage_key")?, count(row, "size_bytes")?))
}

pub(super) fn row_to_status(row: &impl DbRow) -> Result<ReplicationStatus, DbError> {
    let pending = count(row, "pending")?;
    let deletes = count(row, "deletes")?;
    Ok(ReplicationStatus {
        copies: pending.saturating_sub(deletes),
        deletes,
        oldest_queued_at: row
            .column::<Option<SqlTimestamp>>("oldest_queued_at")?
            .map(|at| at.0),
    })
}

pub(super) fn row_to_backlog(row: &impl DbRow) -> Result<ReplicaBacklog, DbError> {
    Ok(ReplicaBacklog {
        target: row.column("target")?,
        oldest_queued_at: row.column::<SqlTimestamp>("oldest_queued_at")?.0,
    })
}

pub(super) fn row_to_task(row: &impl DbRow) -> Result<ReplicationTask, DbError> {
    let op: String = row.column("op")?;
    Ok(ReplicationTask {
        target: row.column("target")?,
        storage_key: row.column("storage_key")?,
        op: ReplicationOp::parse(&op).ok_or_else(|| invalid(format!("invalid op {op:?}")))?,
        backfill: row.column("backfill")?,
        queued_at: row.column::<SqlTimestamp>("queued_at")?.0,
        next_attempt_at: row.column::<SqlTimestamp>("next_attempt_at")?.0,
        attempts: u32::try_from(row.column::<i64>("attempts")?).unwrap_or(u32::MAX),
        version: row.column("version")?,
    })
}
