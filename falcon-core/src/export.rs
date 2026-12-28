//! The clip export port (adr/0042): a camera's footage over a time range as
//! one progressive MP4, inline for short ranges and through a bounded job
//! queue for long ones.
//!
//! `falcon-live` implements [`ClipExporter`]; the API serves what it returns
//! without depending on it (adr/0077). A [`ClipBody`] knows its length and
//! reads any byte range of itself, so a download answers `Range`.

use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use jiff::{SignedDuration, Timestamp};

use crate::{CameraId, ExportId, PortError};

/// The longest range `GET /api/cameras/{camera_id}/clip` scans inline. A
/// longer one goes through an export job.
pub const INLINE_CLIP_MAX_SPAN: SignedDuration = SignedDuration::from_mins(10);

/// The longest range one export job covers: the VOD playlist's span.
pub const EXPORT_MAX_SPAN: SignedDuration = SignedDuration::from_hours(6);

/// A camera's footage over `[from, to)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipRange {
    pub camera_id: CameraId,
    pub from: Timestamp,
    pub to: Timestamp,
}

impl ClipRange {
    /// `to - from`.
    #[must_use]
    pub fn span(&self) -> SignedDuration {
        self.to.duration_since(self.from)
    }
}

/// How an export job's footage is sped up (adr/0071): its keyframes alone,
/// without audio, played at no more than [`Timelapse::MAX_FPS`].
///
/// Footage time is what the range holds, gaps closed up, not the wall-clock
/// span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Timelapse {
    /// Play the footage this many times faster than it was recorded.
    Speed(NonZeroU32),
    /// Play the footage in this many seconds. Footage shorter than that
    /// plays at the speed it was recorded.
    Seconds(NonZeroU32),
}

impl Timelapse {
    /// The most frames a timelapse shows per second. Keyframes that would
    /// exceed it are left out.
    pub const MAX_FPS: u32 = 25;
}

/// A progressive MP4 whose bytes are read on demand.
#[async_trait]
pub trait ClipBody: Send + Sync + 'static {
    /// The whole file's length in bytes.
    fn len(&self) -> u64;

    /// Whether the file is empty. A clip never is: it holds at least one
    /// sample.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A strong validator: two clips with the same tag have the same bytes.
    fn etag(&self) -> &str;

    /// The file name a download suggests.
    fn filename(&self) -> &str;

    /// Bytes `first..=last`, both within [`len`](Self::len). May return
    /// fewer than asked for; the caller asks again for the rest. Never
    /// returns none for a non-empty span.
    async fn read(&self, first: u64, last: u64) -> Result<Bytes, PortError>;
}

impl fmt::Debug for dyn ClipBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipBody")
            .field("len", &self.len())
            .field("etag", &self.etag())
            .finish_non_exhaustive()
    }
}

/// Where an export job is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportState {
    /// Waiting for the worker.
    Queued,
    /// Being scanned: `scanned` of `total` fragments read.
    Running { scanned: u64, total: u64 },
    /// Done: the clip can be downloaded until the job expires.
    Ready { size_bytes: u64 },
    /// The scan failed, or the range held no footage.
    Failed { reason: String },
}

/// One export job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportJob {
    pub id: ExportId,
    /// Who submitted it, as an audit actor (`user:<id>`).
    pub owner: String,
    pub range: ClipRange,
    /// Set when the job makes a timelapse of the range, not a clip.
    pub timelapse: Option<Timelapse>,
    pub state: ExportState,
    pub created_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    /// When a finished job is forgotten.
    pub expires_at: Option<Timestamp>,
}

/// What a server says of an export, and its signature (adr/0098). The signed
/// bytes are `manifest`'s own, so no re-encoding of this breaks it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SignedManifest {
    /// A JSON document.
    pub manifest: String,
    /// The signer's Ed25519 public key, in Base64.
    pub public_key: String,
    /// The Ed25519 signature of `manifest`, in Base64.
    pub signature: String,
}

/// Why an export could not be produced.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    /// The range holds no footage the camera recorded.
    #[error("no footage in the range")]
    NoFootage,
    /// The job queue is full.
    #[error("the export queue is full")]
    QueueFull,
    /// As many inline clips as may be are being scanned.
    #[error("too many clips are being prepared")]
    Busy,
    /// This server cannot answer for a job yet (adr/0088).
    #[error("this server takes no exports at the moment")]
    Unavailable,
    /// The range reaches footage only the server recording it can read yet
    /// (adr/0075).
    #[error(
        "the end of the range is still being recorded and cannot be read from this server yet; \
         try again in a minute"
    )]
    StillRecording,
    /// The database a job is kept in did not answer. Nothing of the job is
    /// kept; asking again may work.
    #[error("the export jobs are out of reach: {0}")]
    OutOfReach(#[source] PortError),
    /// Reading or remuxing the footage failed.
    #[error(transparent)]
    Failed(#[from] PortError),
}

/// Produces clips and runs export jobs. Of several servers sharing a
/// database, each runs the jobs submitted to it and answers for all of them
/// (adr/0088).
#[async_trait]
pub trait ClipExporter: Send + Sync + 'static {
    /// Scan `range` now and return its clip, or reuse a recent scan of the
    /// same range. The caller bounds the span.
    ///
    /// # Errors
    ///
    /// [`ExportError::Busy`] when as many inline scans run as may;
    /// [`ExportError::NoFootage`] when the range holds none;
    /// [`ExportError::StillRecording`] when only another server can read the
    /// end of it.
    async fn clip(&self, range: ClipRange) -> Result<Arc<dyn ClipBody>, ExportError>;

    /// Queue a scan of `range` for `owner`, into a clip or into `timelapse`.
    /// Nothing deletes its footage until the job finishes or is removed
    /// (adr/0066). The caller bounds the span.
    ///
    /// # Errors
    ///
    /// [`ExportError::QueueFull`] when the queue holds as many jobs as it
    /// may; [`ExportError::NoFootage`] when the camera does not exist;
    /// [`ExportError::Unavailable`] when the other servers do not know this
    /// one to be running; [`ExportError::OutOfReach`] when the database did
    /// not confirm the job. A refused job leaves nothing behind.
    async fn submit(
        &self,
        owner: String,
        range: ClipRange,
        timelapse: Option<Timelapse>,
    ) -> Result<ExportJob, ExportError>;

    /// One job, unless it never existed or has expired.
    ///
    /// # Errors
    ///
    /// The shared jobs could not be read.
    async fn job(&self, id: ExportId) -> Result<Option<ExportJob>, PortError>;

    /// Every job still known, oldest first.
    ///
    /// # Errors
    ///
    /// The shared jobs could not be read.
    async fn jobs(&self) -> Result<Vec<ExportJob>, PortError>;

    /// The clip this server made for a job and still has. Whether it may be
    /// handed out is for [`job`](Self::job) to say: only while that is
    /// [`ExportState::Ready`].
    fn download(&self, id: ExportId) -> Option<Arc<dyn ClipBody>>;

    /// What this server signed of a ready job's file. `None` when it did not
    /// run the job, or could not sign.
    fn manifest(&self, id: ExportId) -> Option<SignedManifest>;

    /// The public key manifests are signed with, in Base64: the same on
    /// every server of one database, for as long as that lasts.
    ///
    /// # Errors
    ///
    /// The key could not be read or made.
    async fn signing_key(&self) -> Result<String, PortError>;

    /// Forget a job, cancelling it if it has not finished. Returns the job
    /// as it was.
    ///
    /// # Errors
    ///
    /// The shared jobs could not be written.
    async fn remove(&self, id: ExportId) -> Result<Option<ExportJob>, PortError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_inline_span_is_shorter_than_a_job_span() {
        assert!(INLINE_CLIP_MAX_SPAN < EXPORT_MAX_SPAN);
        assert_eq!(EXPORT_MAX_SPAN.as_secs(), 21_600);
    }

    #[test]
    fn span_is_to_minus_from() {
        let from = Timestamp::UNIX_EPOCH;
        let range = ClipRange {
            camera_id: CameraId::new(),
            from,
            to: from + SignedDuration::from_secs(90),
        };
        assert_eq!(range.span(), SignedDuration::from_secs(90));
    }
}
