//! An export job as columns, and back.

use std::num::NonZeroU32;

use falcon_core::{ClipRange, ExportJob, ExportState, Timelapse};

use crate::error::DbError;
use crate::repositories::alert_row::{id, invalid, opt_ts, ts};
use crate::row::DbRow;

pub(super) const E: &str = "export_job";

/// An [`ExportState`] as its columns.
#[derive(Debug, Default)]
pub(super) struct StateColumns<'a> {
    pub(super) name: &'static str,
    pub(super) scanned: i64,
    pub(super) total: i64,
    pub(super) size_bytes: Option<i64>,
    pub(super) error: Option<&'a str>,
}

impl<'a> StateColumns<'a> {
    pub(super) fn of(state: &'a ExportState) -> Self {
        let stored = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        match state {
            ExportState::Queued => Self {
                name: "queued",
                ..Self::default()
            },
            ExportState::Running { scanned, total } => Self {
                name: "running",
                scanned: stored(*scanned),
                total: stored(*total),
                ..Self::default()
            },
            ExportState::Ready { size_bytes } => Self {
                name: "ready",
                size_bytes: Some(stored(*size_bytes)),
                ..Self::default()
            },
            ExportState::Failed { reason } => Self {
                name: "failed",
                error: Some(reason),
                ..Self::default()
            },
        }
    }
}

/// The `speed` and `duration_seconds` columns.
pub(super) fn speed_up(timelapse: Option<Timelapse>) -> (Option<i64>, Option<i64>) {
    match timelapse {
        None => (None, None),
        Some(Timelapse::Speed(n)) => (Some(n.get().into()), None),
        Some(Timelapse::Seconds(n)) => (None, Some(n.get().into())),
    }
}

fn count(row: &impl DbRow, column: &str) -> Result<u64, DbError> {
    let raw: i64 = row.column(column)?;
    u64::try_from(raw).map_err(|e| invalid(E, column, e))
}

fn factor(row: &impl DbRow, column: &str) -> Result<Option<NonZeroU32>, DbError> {
    let raw: Option<i64> = row.column(column)?;
    raw.map(|n| {
        u32::try_from(n)
            .and_then(NonZeroU32::try_from)
            .map_err(|e| invalid(E, column, e))
    })
    .transpose()
}

fn state(row: &impl DbRow) -> Result<ExportState, DbError> {
    let name: String = row.column("state")?;
    Ok(match name.as_str() {
        "queued" => ExportState::Queued,
        "running" => ExportState::Running {
            scanned: count(row, "scanned")?,
            total: count(row, "total")?,
        },
        "ready" => ExportState::Ready {
            size_bytes: count(row, "size_bytes")?,
        },
        "failed" => ExportState::Failed {
            reason: row.column("error")?,
        },
        _ => return Err(invalid(E, "state", name)),
    })
}

pub(super) fn row_to_job(row: &impl DbRow) -> Result<ExportJob, DbError> {
    let speed = factor(row, "speed")?.map(Timelapse::Speed);
    let seconds = factor(row, "duration_seconds")?.map(Timelapse::Seconds);
    Ok(ExportJob {
        id: id(E, row, "id")?,
        owner: row.column("owner")?,
        range: ClipRange {
            camera_id: id(E, row, "camera_id")?,
            from: ts(row, "started_at")?,
            to: ts(row, "ended_at")?,
        },
        timelapse: speed.or(seconds),
        state: state(row)?,
        created_at: ts(row, "created_at")?,
        finished_at: opt_ts(row, "finished_at")?,
        expires_at: opt_ts(row, "expires_at")?,
    })
}
