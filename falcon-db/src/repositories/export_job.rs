//! Export jobs of the servers sharing a database (adr/0088, migration
//! 0034).
//!
//! A job runs on one server, its holder, which alone has its file and writes
//! its row. Every server reads the rows, so all of them answer for a job
//! alike. The job of a holder that is gone is settled by whoever looks
//! first: it failed, and nobody holds it any more.

use std::collections::BTreeSet;

use async_trait::async_trait;
use falcon_core::{ExportId, ExportJob, ReplicaId};
use jiff::Timestamp;
use tracing::instrument;

use super::alert_row::id;
use super::camera_lease::on_clock;
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

mod rows;

use rows::{E, StateColumns, row_to_job, speed_up};

/// Who holds an export job's file, and where the other servers reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportHolder {
    pub replica: ReplicaId,
    pub address: Option<String>,
}

#[async_trait]
pub trait ExportJobRepo: Send + Sync + 'static {
    /// Store a job `holder` took, and drop the ones that have expired.
    /// Returns false, storing nothing, when `holder` is not among the
    /// servers known to run: its job would at once count as lost.
    async fn insert(&self, holder: ReplicaId, job: &ExportJob) -> Result<bool, DbError>;
    /// Write how far `holder`'s job is. Returns whether it is still
    /// `holder`'s: false for one deleted, or settled as lost, meanwhile.
    async fn update(&self, holder: ReplicaId, job: &ExportJob) -> Result<bool, DbError>;
    /// End, as failed for `reason`, every job whose holder is gone, a ready
    /// one included, for its file went too. One that had not finished did so
    /// at `now`, and expires at `expires_at`. One that failed keeps its own
    /// reason.
    async fn settle_lost(
        &self,
        reason: &str,
        now: Timestamp,
        expires_at: Timestamp,
    ) -> Result<u64, DbError>;
    /// One job, unless it has expired.
    async fn get(&self, id: ExportId) -> Result<Option<ExportJob>, DbError>;
    /// Every job that has not expired, oldest first.
    async fn list(&self) -> Result<Vec<ExportJob>, DbError>;
    /// The jobs that are still `holder`'s: neither deleted nor settled as
    /// lost.
    async fn held(&self, holder: ReplicaId) -> Result<BTreeSet<ExportId>, DbError>;
    /// The running server that holds a job, if one does.
    async fn holder(&self, id: ExportId) -> Result<Option<ExportHolder>, DbError>;
    /// Forget a job, whoever holds it. Returns it as it was.
    async fn delete(&self, id: ExportId) -> Result<Option<ExportJob>, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxExportJobRepo {
    pool: Pool,
}

impl SqlxExportJobRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

macro_rules! columns {
    () => {
        "id, owner, camera_id, started_at, ended_at, speed, duration_seconds, state, scanned, \
         total, size_bytes, error, created_at, finished_at, expires_at"
    };
}

#[async_trait]
impl ExportJobRepo for SqlxExportJobRepo {
    #[instrument(skip(self, job), fields(replica = %holder, export_id = %job.id))]
    async fn insert(&self, holder: ReplicaId, job: &ExportJob) -> Result<bool, DbError> {
        let state = StateColumns::of(&job.state);
        let (speed, seconds) = speed_up(job.timelapse);
        let stored = on_clock!(self.pool, |p| {
            sqlx::query("DELETE FROM export_jobs WHERE expires_at <= $1")
                .bind(SqlTimestamp(Timestamp::now()))
                .execute(p)
                .await?;
            sqlx::query(concat!(
                "INSERT INTO export_jobs (",
                columns!(),
                ", replica)
                 SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, r.id
                 FROM replicas r WHERE r.id = $16 AND r.expires_at > ",
                now!()
            ))
            .bind(job.id.to_string())
            .bind(&job.owner)
            .bind(job.range.camera_id.to_string())
            .bind(SqlTimestamp(job.range.from))
            .bind(SqlTimestamp(job.range.to))
            .bind(speed)
            .bind(seconds)
            .bind(state.name)
            .bind(state.scanned)
            .bind(state.total)
            .bind(state.size_bytes)
            .bind(state.error)
            .bind(SqlTimestamp(job.created_at))
            .bind(job.finished_at.map(SqlTimestamp))
            .bind(job.expires_at.map(SqlTimestamp))
            .bind(holder.to_string())
            .execute(p)
            .await?
            .rows_affected()
        });
        Ok(stored > 0)
    }

    #[instrument(skip(self, job), fields(replica = %holder, export_id = %job.id))]
    async fn update(&self, holder: ReplicaId, job: &ExportJob) -> Result<bool, DbError> {
        let state = StateColumns::of(&job.state);
        let written = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE export_jobs SET state = $1, scanned = $2, total = $3, size_bytes = $4,
                    error = $5, finished_at = $6, expires_at = $7
             WHERE id = $8 AND replica = $9"
        )
        .bind(state.name)
        .bind(state.scanned)
        .bind(state.total)
        .bind(state.size_bytes)
        .bind(state.error)
        .bind(job.finished_at.map(SqlTimestamp))
        .bind(job.expires_at.map(SqlTimestamp))
        .bind(job.id.to_string())
        .bind(holder.to_string())
        .execute(p)
        .await?
        .rows_affected());
        Ok(written > 0)
    }

    #[instrument(skip(self, reason))]
    async fn settle_lost(
        &self,
        reason: &str,
        now: Timestamp,
        expires_at: Timestamp,
    ) -> Result<u64, DbError> {
        let settled = on_clock!(self.pool, |p| sqlx::query(concat!(
            "UPDATE export_jobs
             SET replica = NULL, state = 'failed', size_bytes = NULL,
                 error = COALESCE(error, $1),
                 finished_at = COALESCE(finished_at, $2),
                 expires_at = COALESCE(expires_at, $3)
             WHERE replica IS NOT NULL AND NOT EXISTS
                 (SELECT 1 FROM replicas r
                  WHERE r.id = export_jobs.replica AND r.expires_at > ",
            now!(),
            ")"
        ))
        .bind(reason)
        .bind(SqlTimestamp(now))
        .bind(SqlTimestamp(expires_at))
        .execute(p)
        .await?
        .rows_affected());
        Ok(settled)
    }

    #[instrument(skip(self), fields(export_id = %id))]
    async fn get(&self, id: ExportId) -> Result<Option<ExportJob>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM export_jobs WHERE id = $1 AND (expires_at IS NULL OR expires_at > $2)"
        ))
        .bind(id.to_string())
        .bind(SqlTimestamp(Timestamp::now()))
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_job)
        .transpose())
    }

    #[instrument(skip(self))]
    async fn list(&self) -> Result<Vec<ExportJob>, DbError> {
        // Ids are UUIDv7, so this is submission order.
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM export_jobs WHERE expires_at IS NULL OR expires_at > $1 ORDER BY id"
        ))
        .bind(SqlTimestamp(Timestamp::now()))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_job)
        .collect())
    }

    #[instrument(skip(self), fields(replica = %holder))]
    async fn held(&self, holder: ReplicaId) -> Result<BTreeSet<ExportId>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id FROM export_jobs WHERE replica = $1"
        )
        .bind(holder.to_string())
        .fetch_all(p)
        .await?
        .iter()
        .map(|row| id(E, row, "id"))
        .collect())
    }

    #[instrument(skip(self), fields(export_id = %export))]
    async fn holder(&self, export: ExportId) -> Result<Option<ExportHolder>, DbError> {
        on_clock!(self.pool, |p| {
            let row = sqlx::query(concat!(
                "SELECT r.id AS replica, r.address AS address
                 FROM export_jobs j JOIN replicas r ON r.id = j.replica
                 WHERE j.id = $1 AND r.expires_at > ",
                now!()
            ))
            .bind(export.to_string())
            .fetch_optional(p)
            .await?;
            row.map(|row| {
                Ok(ExportHolder {
                    replica: id(E, &row, "replica")?,
                    address: row.column("address")?,
                })
            })
            .transpose()
        })
    }

    #[instrument(skip(self), fields(export_id = %id))]
    async fn delete(&self, id: ExportId) -> Result<Option<ExportJob>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "DELETE FROM export_jobs WHERE id = $1 RETURNING ",
            columns!()
        ))
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_job)
        .transpose())
    }
}

#[cfg(test)]
mod tests;
