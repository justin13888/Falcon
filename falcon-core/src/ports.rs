//! Port traits: the seams subsystem crates talk through
//! (adr/0029-crate-topology.pkl).
//!
//! A subsystem that needs something another subsystem provides depends on a
//! trait here instead of on that subsystem's crate. The composition root
//! (`falcon-server`) hands it an adapter; tests hand it a fake. So
//! `falcon-vision` persists what it finds through [`DetectionSink`] and
//! reads enrolled faces through [`FaceGallery`] without a `falcon-db`
//! dependency, and `falcon-db` implements both.

use std::collections::HashMap;
use std::error::Error as StdError;

use async_trait::async_trait;
use bytes::Bytes;

use crate::records::{
    ActivityBucketRow, AudioEventRow, DetectionEventRow, FaceEnrollment, FaceIdentity,
    FaceMatchRow, FaceSightingRow, ReviewItemRow, StillRow, UnassignedFace,
};
use crate::{CameraId, FaceIdentityId, ReviewItemId, UnassignedFaceId};

/// A failure inside a port's adapter, carried opaquely to the caller.
///
/// Callers of a port only ever log, count or retry such a failure; none
/// branch on what the adapter was. The source is kept so its message and
/// chain survive. Display is the adapter's own message.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct PortError(Box<dyn StdError + Send + Sync + 'static>);

impl PortError {
    /// Wrap an adapter's error.
    pub fn new(source: impl StdError + Send + Sync + 'static) -> Self {
        Self(Box::new(source))
    }

    /// Wrap an already-boxed adapter error.
    #[must_use]
    pub fn from_boxed(source: Box<dyn StdError + Send + Sync + 'static>) -> Self {
        Self(source)
    }
}

/// Where the vision subsystem writes what it found: object detections,
/// faces seen and matched, classified sound events and the motion-activity
/// series.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait DetectionSink: Send + Sync + 'static {
    /// Persist one object detection.
    async fn insert_detection(&self, row: &DetectionEventRow) -> Result<(), PortError>;
    /// Persist one face match.
    async fn record_face_match(&self, row: &FaceMatchRow) -> Result<(), PortError>;
    /// Persist a face sighting, or the label a stored one settled on, and
    /// link it to the row's review item beside any it was linked to before.
    /// A settled label is never taken back, so writes may arrive out of
    /// order.
    async fn record_face_sighting(&self, row: &FaceSightingRow) -> Result<(), PortError>;
    /// Persist one classified sound event.
    async fn insert_sound_event(&self, row: &AudioEventRow) -> Result<(), PortError>;
    /// Persist one activity bucket (adr/0070), merging it into what is
    /// stored for the same bucket, so a repeated write is harmless.
    async fn record_activity(&self, row: &ActivityBucketRow) -> Result<(), PortError>;
}

/// Where the vision subsystem writes its review items (adr/0038).
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait ReviewSink: Send + Sync + 'static {
    /// Insert the item, or replace what analysis owns of an existing one:
    /// its severity, end, labels and zones. A reviewer's marks are never
    /// touched, so a late write cannot undo an acknowledgement.
    async fn upsert_review_item(&self, row: &ReviewItemRow) -> Result<(), PortError>;
    /// Close every item still open, of `camera_id` alone when given, except
    /// `keep`: items whose closing write was lost to a crash, a failed write
    /// at stop or a dropped retry. Returns how many closed.
    async fn close_open_review_items(
        &self,
        camera_id: Option<CameraId>,
        keep: Option<ReviewItemId>,
    ) -> Result<u64, PortError>;
}

/// Where still frames are kept (adr/0065): analysis stores them and the API
/// serves them.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait StillStore: Send + Sync + 'static {
    /// Store `jpeg` as `still`, sealed like footage. A failure stores
    /// nothing.
    async fn put(&self, still: &StillRow, jpeg: Bytes) -> Result<(), PortError>;
    /// The JPEG of a stored still, or `None` when its object is gone.
    async fn open(&self, still: &StillRow) -> Result<Option<Bytes>, PortError>;
}

/// What events show, in a sentence each (adr/0083).
#[async_trait]
pub trait EventDescriptions: Send + Sync + 'static {
    /// The descriptions that `items` have. One without is left out, and so
    /// is one whose text cannot be read.
    async fn of(&self, items: &[ReviewItemId]) -> Result<HashMap<ReviewItemId, String>, PortError>;
}

/// Where the faces of people not recognised are kept for a while (adr/0074):
/// analysis stores them and the API shows them to administrators.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait FaceMemory: Send + Sync + 'static {
    /// Keep `face` and the JPEG of its aligned crop, sealed. A failure keeps
    /// nothing.
    async fn remember(&self, face: &UnassignedFace, jpeg: Bytes) -> Result<(), PortError>;
    /// Every face kept and not expired, newest first.
    async fn list(&self) -> Result<Vec<UnassignedFace>, PortError>;
    /// The JPEG of a face kept and not expired.
    async fn thumbnail(&self, id: UnassignedFaceId) -> Result<Option<Bytes>, PortError>;
}

/// The enrolled faces the vision subsystem matches against.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait FaceGallery: Send + Sync + 'static {
    /// Every enrollment, across all identities.
    async fn list_enrollments(&self) -> Result<Vec<FaceEnrollment>, PortError>;
    /// One identity by id, or `None` if it no longer exists.
    async fn get_identity(&self, id: FaceIdentityId) -> Result<Option<FaceIdentity>, PortError>;
}
