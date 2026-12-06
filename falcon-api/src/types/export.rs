//! Clip export jobs (adr/0041).

use falcon_core::{ExportJob, ExportState};
use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The footage an export job covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CreateExport {
    /// Start of the range, inclusive.
    pub from: Timestamp,
    /// End of the range, exclusive; after `from`, and at most 6 hours on.
    pub to: Timestamp,
}

/// Where an export job is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum ExportStatus {
    /// Waiting for the worker.
    Queued,
    /// Being scanned; `scanned_fragments` of `total_fragments` read.
    Running,
    /// Done: download it from `download_url` until `expires_at`.
    Ready,
    /// The scan failed, or the range held no footage; see `error`.
    Failed,
}

/// One export job: a camera's footage over a range, as a progressive MP4.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct Export {
    pub id: Uuid,
    pub camera_id: Uuid,
    pub from: Timestamp,
    pub to: Timestamp,
    pub status: ExportStatus,
    /// Fragments read so far, while running.
    pub scanned_fragments: Option<u64>,
    /// Fragments the range holds, while running.
    pub total_fragments: Option<u64>,
    /// The file's size, once ready.
    pub size_bytes: Option<u64>,
    /// Why the job failed.
    pub error: Option<String>,
    pub created_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    /// When a finished job is forgotten, its download with it.
    pub expires_at: Option<Timestamp>,
    /// Where the file is downloaded, once ready.
    pub download_url: Option<String>,
}

impl Export {
    /// `job` as the API presents it; `origin` prefixes its download URL.
    #[must_use]
    pub fn from_job(job: ExportJob, origin: &str) -> Self {
        let (status, scanned, total, size, error) = match job.state {
            ExportState::Queued => (ExportStatus::Queued, None, None, None, None),
            ExportState::Running { scanned, total } => (
                ExportStatus::Running,
                Some(scanned),
                Some(total),
                None,
                None,
            ),
            ExportState::Ready { size_bytes } => {
                (ExportStatus::Ready, None, None, Some(size_bytes), None)
            }
            ExportState::Failed { reason } => {
                (ExportStatus::Failed, None, None, None, Some(reason))
            }
        };
        Self {
            id: job.id.as_uuid(),
            camera_id: job.range.camera_id.as_uuid(),
            from: job.range.from,
            to: job.range.to,
            status,
            scanned_fragments: scanned,
            total_fragments: total,
            size_bytes: size,
            error,
            created_at: job.created_at,
            finished_at: job.finished_at,
            expires_at: job.expires_at,
            download_url: (status == ExportStatus::Ready)
                .then(|| format!("{origin}/api/exports/{}/download", job.id)),
        }
    }
}
