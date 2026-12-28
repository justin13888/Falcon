//! Clip export jobs (adr/0042), and timelapses (adr/0071).

use std::num::NonZeroU32;

use falcon_core::{ExportJob, ExportState};
use jiff::{SignedDuration, Timestamp};
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// How a timelapse speeds footage up: give one of the two. Gaps are closed
/// up first, so both count the footage the range holds, not its wall-clock
/// span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum Timelapse {
    /// Play this many times faster than recorded, from 2 to 21600.
    Speed(#[schema(minimum = 2, maximum = 21600)] u32),
    /// Play for this many seconds, at least 1 and less than the range
    /// lasts. A range holding less footage than this plays at the speed it
    /// was recorded.
    DurationSeconds(#[schema(minimum = 1, maximum = 21599)] u32),
}

impl Timelapse {
    /// The port's timelapse over a range of `span`. The schema has bounded
    /// both numbers; only the range bounds the duration further.
    ///
    /// # Errors
    ///
    /// What is wrong with the speed or duration, for the caller.
    pub(crate) fn checked(self, span: SignedDuration) -> Result<falcon_core::Timelapse, String> {
        let timelapse = match self {
            Self::Speed(speed) => NonZeroU32::new(speed).map(falcon_core::Timelapse::Speed),
            Self::DurationSeconds(seconds) => {
                if SignedDuration::from_secs(i64::from(seconds)) >= span {
                    return Err(
                        "timelapse duration_seconds must be less than the range lasts".into(),
                    );
                }
                NonZeroU32::new(seconds).map(falcon_core::Timelapse::Seconds)
            }
        };
        timelapse.ok_or_else(|| "a timelapse speed or duration must not be 0".into())
    }
}

impl From<falcon_core::Timelapse> for Timelapse {
    fn from(t: falcon_core::Timelapse) -> Self {
        match t {
            falcon_core::Timelapse::Speed(speed) => Self::Speed(speed.get()),
            falcon_core::Timelapse::Seconds(seconds) => Self::DurationSeconds(seconds.get()),
        }
    }
}

/// The footage an export job covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CreateExport {
    /// Start of the range, inclusive.
    pub from: Timestamp,
    /// End of the range, exclusive; after `from`, and at most 6 hours on.
    pub to: Timestamp,
    /// Make a timelapse: the footage's keyframes alone, sped up, at most 25
    /// frames per second and without audio. Left out, the export is every
    /// frame at the speed it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timelapse: Option<Timelapse>,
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
    /// How the footage is sped up, when the job makes a timelapse.
    pub timelapse: Option<Timelapse>,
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
    /// Where the file's signed manifest is, once ready.
    pub manifest_url: Option<String>,
}

/// What the server says of an export's file, signed: its SHA-256, the camera
/// and range, what the file holds and lacks, and steps of the server's
/// clock. `falcon export verify` checks it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct ExportManifest {
    /// A JSON document, exactly as it was signed.
    pub manifest: String,
    /// The Ed25519 public key it was signed with, in Base64. To trust it,
    /// compare it with one got from the server at another time.
    pub public_key: String,
    /// The Ed25519 signature of `manifest`, in Base64.
    pub signature: String,
}

impl From<falcon_core::SignedManifest> for ExportManifest {
    fn from(signed: falcon_core::SignedManifest) -> Self {
        Self {
            manifest: signed.manifest,
            public_key: signed.public_key,
            signature: signed.signature,
        }
    }
}

/// The key exports are signed with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct ExportSigningKey {
    /// An Ed25519 public key, in Base64. It never changes while the database
    /// lasts.
    pub public_key: String,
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
            timelapse: job.timelapse.map(Timelapse::from),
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
            manifest_url: (status == ExportStatus::Ready)
                .then(|| format!("{origin}/api/exports/{}/manifest", job.id)),
        }
    }
}
