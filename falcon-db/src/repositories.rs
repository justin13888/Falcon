//! Per-aggregate repository traits + sqlx-backed implementations.
//!
//! Each module exposes:
//! - a `Trait` defining async CRUD operations using `falcon-core` IDs
//! - a `Sqlx<Trait>` struct implementing the trait by talking to a `Pool`
//!
//! The `Repositories` bundle below groups them so server wiring can pass
//! one struct around.

mod activity;
mod alert_channel;
mod alert_notification;
mod alert_outbox;
mod alert_ports;
mod alert_row;
mod alert_rule;
mod api_token;
mod arming;
mod audio;
mod audit;
mod camera;
mod camera_group;
mod camera_lease;
mod chunk;
mod data_key;
mod description;
mod detection;
mod embedding;
mod face;
mod face_sighting;
mod grant;
mod hold;
mod journal;
mod recording;
mod replication;
mod review;
mod segment;
mod session;
mod settings;
mod still;
mod store_identity;
mod system_event;
mod unassigned_face;
mod user;

use std::sync::Arc;

use falcon_core::ReplicaId;

use crate::Pool;
pub use activity::{ActivityRepo, SqlxActivityRepo};
pub use alert_channel::{AlertChannelRepo, SqlxAlertChannelRepo};
pub use alert_notification::{AlertNotificationRepo, SqlxAlertNotificationRepo};
pub use alert_outbox::{AlertOutboxRepo, SqlxAlertOutboxRepo};
pub use alert_rule::{AlertRuleRepo, SqlxAlertRuleRepo};
pub use api_token::{ApiTokenRepo, SqlxApiTokenRepo};
pub use arming::{ArmingRepo, SqlxArmingRepo};
pub use audio::{AudioFilter, AudioRepo, SqlxAudioRepo};
pub use audit::{AuditRepo, SqlxAuditRepo};
pub use camera::{CameraRecord, CameraRepo, SqlxCameraRepo};
pub use camera_group::{CameraGroup, CameraGroupRepo, SqlxCameraGroupRepo};
pub use camera_lease::{CameraLeaseRepo, ClusterView, SqlxCameraLeaseRepo};
pub use chunk::{
    CameraWrites, ChunkFootage, ChunkRepo, ChunkWriter, OpenChunk, SqlxChunkRepo, TierUsage,
};
pub use data_key::{DataKey, DataKeyRepo, SqlxDataKeyRepo};
pub use description::{DescriptionRepo, SqlxDescriptionRepo, StillDescription};
pub use detection::{DetectionFilter, DetectionRepo, SqlxDetectionRepo};
pub use embedding::{
    EmbeddingFilter, EmbeddingRepo, SqlxEmbeddingRepo, StillEmbedding, ThumbnailCursor,
};
pub use face::{FaceRepo, SqlxFaceRepo};
pub use face_sighting::{
    FaceSightingFilter, FaceSightingRepo, FaceSightingWithIdentity, SqlxFaceSightingRepo,
};
pub use grant::{GrantRepo, SqlxGrantRepo};
pub use hold::{Hold, HoldFilter, HoldRepo, SqlxHoldRepo};
pub use journal::{EventJournalRepo, JournalEntry, JournalPage, SqlxEventJournalRepo};
pub use recording::{RecordingRepo, SqlxRecordingRepo};
pub use replication::{
    ReplicationOp, ReplicationRepo, ReplicationStatus, ReplicationTask, SqlxReplicationRepo,
};
pub use review::{
    ReviewCursor, ReviewDay, ReviewFilter, ReviewMark, ReviewRepo, ReviewedItem, SqlxReviewRepo,
};
pub use segment::{SegmentRepo, SegmentWindow, SqlxSegmentRepo};
pub use session::{SessionRepo, SqlxSessionRepo};
pub use settings::{SettingsRepo, SqlxSettingsRepo, StoredSettings};
pub use still::{SqlxStillRepo, StillFilter, StillRepo};
pub use store_identity::{SqlxStoreIdentityRepo, StoreIdentityRepo, StoreOpenRow, StoreRow};
pub use system_event::{SqlxSystemEventRepo, SystemEventRepo};
pub use unassigned_face::{SqlxUnassignedFaceRepo, UnassignedFaceRepo, UnassignedFaceRow};
pub use user::{AdminGuarded, SqlxUserRepo, UserChanges, UserRepo};

#[cfg(any(test, feature = "mocks"))]
pub use activity::MockActivityRepo;
#[cfg(any(test, feature = "mocks"))]
pub use alert_channel::MockAlertChannelRepo;
#[cfg(any(test, feature = "mocks"))]
pub use alert_notification::MockAlertNotificationRepo;
#[cfg(any(test, feature = "mocks"))]
pub use alert_outbox::MockAlertOutboxRepo;
#[cfg(any(test, feature = "mocks"))]
pub use alert_rule::MockAlertRuleRepo;
#[cfg(any(test, feature = "mocks"))]
pub use api_token::MockApiTokenRepo;
#[cfg(any(test, feature = "mocks"))]
pub use arming::MockArmingRepo;
#[cfg(any(test, feature = "mocks"))]
pub use audio::MockAudioRepo;
#[cfg(any(test, feature = "mocks"))]
pub use audit::MockAuditRepo;
#[cfg(any(test, feature = "mocks"))]
pub use camera::MockCameraRepo;
#[cfg(any(test, feature = "mocks"))]
pub use camera_group::MockCameraGroupRepo;
#[cfg(any(test, feature = "mocks"))]
pub use camera_lease::MockCameraLeaseRepo;
#[cfg(any(test, feature = "mocks"))]
pub use chunk::MockChunkRepo;
#[cfg(any(test, feature = "mocks"))]
pub use data_key::MockDataKeyRepo;
#[cfg(any(test, feature = "mocks"))]
pub use detection::MockDetectionRepo;
#[cfg(any(test, feature = "mocks"))]
pub use embedding::MockEmbeddingRepo;
#[cfg(any(test, feature = "mocks"))]
pub use face::MockFaceRepo;
#[cfg(any(test, feature = "mocks"))]
pub use face_sighting::MockFaceSightingRepo;
#[cfg(any(test, feature = "mocks"))]
pub use grant::MockGrantRepo;
#[cfg(any(test, feature = "mocks"))]
pub use hold::MockHoldRepo;
#[cfg(any(test, feature = "mocks"))]
pub use journal::MockEventJournalRepo;
#[cfg(any(test, feature = "mocks"))]
pub use recording::MockRecordingRepo;
#[cfg(any(test, feature = "mocks"))]
pub use replication::MockReplicationRepo;
#[cfg(any(test, feature = "mocks"))]
pub use review::MockReviewRepo;
#[cfg(any(test, feature = "mocks"))]
pub use segment::MockSegmentRepo;
#[cfg(any(test, feature = "mocks"))]
pub use session::MockSessionRepo;
#[cfg(any(test, feature = "mocks"))]
pub use settings::MockSettingsRepo;
#[cfg(any(test, feature = "mocks"))]
pub use still::MockStillRepo;
#[cfg(any(test, feature = "mocks"))]
pub use store_identity::MockStoreIdentityRepo;
#[cfg(any(test, feature = "mocks"))]
pub use system_event::MockSystemEventRepo;
#[cfg(any(test, feature = "mocks"))]
pub use unassigned_face::MockUnassignedFaceRepo;
#[cfg(any(test, feature = "mocks"))]
pub use user::MockUserRepo;

/// Append ` AND camera_id IN (...)` for `cameras` to a query of either
/// backend; an empty set appends a predicate no row satisfies.
pub(crate) fn push_camera_set<DB>(q: &mut sqlx::QueryBuilder<DB>, cameras: &[falcon_core::CameraId])
where
    DB: sqlx::Database,
    String: for<'t> sqlx::Encode<'t, DB> + sqlx::Type<DB>,
{
    if cameras.is_empty() {
        q.push(" AND 1 = 0");
        return;
    }
    q.push(" AND camera_id IN (");
    let mut list = q.separated(", ");
    for camera in cameras {
        list.push_bind(camera.to_string());
    }
    q.push(")");
}

/// Bundle of all repositories. Use this in app code to avoid threading a
/// bag of `Arc<dyn XRepo>` arguments through every constructor.
#[derive(Clone)]
pub struct Repositories {
    pub cameras: Arc<dyn CameraRepo>,
    pub camera_groups: Arc<dyn CameraGroupRepo>,
    /// Which replica records each camera (adr/0075).
    pub camera_leases: Arc<dyn CameraLeaseRepo>,
    pub recordings: Arc<dyn RecordingRepo>,
    pub chunks: Arc<dyn ChunkRepo>,
    pub segments: Arc<dyn SegmentRepo>,
    pub detections: Arc<dyn DetectionRepo>,
    pub audio: Arc<dyn AudioRepo>,
    pub faces: Arc<dyn FaceRepo>,
    /// Faces seen, recognised or not (adr/0074).
    pub face_sightings: Arc<dyn FaceSightingRepo>,
    /// Kept faces nobody is assigned to (adr/0074).
    pub unassigned_faces: Arc<dyn UnassignedFaceRepo>,
    pub system_events: Arc<dyn SystemEventRepo>,
    pub audit: Arc<dyn AuditRepo>,
    pub journal: Arc<dyn EventJournalRepo>,
    pub reviews: Arc<dyn ReviewRepo>,
    /// Footage nothing may delete (adr/0066).
    pub holds: Arc<dyn HoldRepo>,
    pub users: Arc<dyn UserRepo>,
    pub grants: Arc<dyn GrantRepo>,
    pub sessions: Arc<dyn SessionRepo>,
    pub api_tokens: Arc<dyn ApiTokenRepo>,
    pub alert_rules: Arc<dyn AlertRuleRepo>,
    pub alert_channels: Arc<dyn AlertChannelRepo>,
    pub alert_notifications: Arc<dyn AlertNotificationRepo>,
    pub alert_outbox: Arc<dyn AlertOutboxRepo>,
    pub arming: Arc<dyn ArmingRepo>,
    /// The global runtime settings (adr/0046).
    pub settings: Arc<dyn SettingsRepo>,
    /// Data keys wrapped under the master key (adr/0052).
    pub data_keys: Arc<dyn DataKeyRepo>,
    /// This database's id and the stores it records in (adr/0061).
    pub stores: Arc<dyn StoreIdentityRepo>,
    /// What each off-site target is still owed (adr/0063).
    pub replication: Arc<dyn ReplicationRepo>,
    /// Still frames (adr/0065).
    pub stills: Arc<dyn StillRepo>,
    /// CLIP embeddings of the thumbnails (adr/0081).
    pub embeddings: Arc<dyn EmbeddingRepo>,
    /// What the thumbnails show, in a sentence each (adr/0083).
    pub descriptions: Arc<dyn DescriptionRepo>,
    /// The motion-activity series (adr/0070).
    pub activity: Arc<dyn ActivityRepo>,
}

impl Repositories {
    /// Build the bundle from a real database pool, for the one process
    /// using it.
    #[must_use]
    pub fn from_pool(pool: Pool) -> Self {
        Self::build(pool, None)
    }

    /// Build the bundle for one of several replicas on `pool`: it signs the
    /// chunks it opens, tells them from the others', and leaves the state of
    /// the cameras the others hold alone (adr/0075).
    #[must_use]
    pub fn for_replica(pool: Pool, replica: ReplicaId) -> Self {
        Self::build(pool, Some(replica))
    }

    fn build(pool: Pool, replica: Option<ReplicaId>) -> Self {
        Self {
            cameras: Arc::new(SqlxCameraRepo::new(pool.clone()).as_replica(replica)),
            camera_groups: Arc::new(SqlxCameraGroupRepo::new(pool.clone())),
            recordings: Arc::new(SqlxRecordingRepo::new(pool.clone())),
            camera_leases: Arc::new(SqlxCameraLeaseRepo::new(pool.clone())),
            chunks: Arc::new(SqlxChunkRepo::new(pool.clone()).with_writer(replica)),
            segments: Arc::new(SqlxSegmentRepo::new(pool.clone())),
            detections: Arc::new(SqlxDetectionRepo::new(pool.clone())),
            audio: Arc::new(SqlxAudioRepo::new(pool.clone())),
            faces: Arc::new(SqlxFaceRepo::new(pool.clone())),
            face_sightings: Arc::new(SqlxFaceSightingRepo::new(pool.clone())),
            unassigned_faces: Arc::new(SqlxUnassignedFaceRepo::new(pool.clone())),
            system_events: Arc::new(SqlxSystemEventRepo::new(pool.clone())),
            audit: Arc::new(SqlxAuditRepo::new(pool.clone())),
            journal: Arc::new(SqlxEventJournalRepo::new(pool.clone())),
            reviews: Arc::new(SqlxReviewRepo::new(pool.clone())),
            holds: Arc::new(SqlxHoldRepo::new(pool.clone())),
            users: Arc::new(SqlxUserRepo::new(pool.clone())),
            grants: Arc::new(SqlxGrantRepo::new(pool.clone())),
            sessions: Arc::new(SqlxSessionRepo::new(pool.clone())),
            api_tokens: Arc::new(SqlxApiTokenRepo::new(pool.clone())),
            alert_rules: Arc::new(SqlxAlertRuleRepo::new(pool.clone())),
            alert_channels: Arc::new(SqlxAlertChannelRepo::new(pool.clone())),
            alert_notifications: Arc::new(SqlxAlertNotificationRepo::new(pool.clone())),
            alert_outbox: Arc::new(SqlxAlertOutboxRepo::new(pool.clone())),
            arming: Arc::new(SqlxArmingRepo::new(pool.clone())),
            settings: Arc::new(SqlxSettingsRepo::new(pool.clone())),
            data_keys: Arc::new(SqlxDataKeyRepo::new(pool.clone())),
            stores: Arc::new(SqlxStoreIdentityRepo::new(pool.clone())),
            replication: Arc::new(SqlxReplicationRepo::new(pool.clone())),
            stills: Arc::new(SqlxStillRepo::new(pool.clone())),
            embeddings: Arc::new(SqlxEmbeddingRepo::new(pool.clone())),
            descriptions: Arc::new(SqlxDescriptionRepo::new(pool.clone())),
            activity: Arc::new(SqlxActivityRepo::new(pool)),
        }
    }
}

impl std::fmt::Debug for Repositories {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repositories").finish_non_exhaustive()
    }
}

// The vision subsystem's ports (adr/0077): the bundle is
// the adapter the composition root hands `falcon-vision`, so analysis never
// depends on this crate. Each method forwards to the one repository that
// owns the row.
#[async_trait::async_trait]
impl falcon_core::DetectionSink for Repositories {
    async fn insert_detection(
        &self,
        row: &falcon_core::DetectionEventRow,
    ) -> Result<(), falcon_core::PortError> {
        self.detections
            .insert(row)
            .await
            .map_err(falcon_core::PortError::new)
    }

    async fn record_face_match(
        &self,
        row: &falcon_core::FaceMatchRow,
    ) -> Result<(), falcon_core::PortError> {
        self.faces
            .record_match(row)
            .await
            .map_err(falcon_core::PortError::new)
    }

    async fn record_face_sighting(
        &self,
        row: &falcon_core::FaceSightingRow,
    ) -> Result<(), falcon_core::PortError> {
        self.face_sightings
            .record(row)
            .await
            .map_err(falcon_core::PortError::new)
    }

    async fn insert_sound_event(
        &self,
        row: &falcon_core::AudioEventRow,
    ) -> Result<(), falcon_core::PortError> {
        self.audio
            .insert(row)
            .await
            .map_err(falcon_core::PortError::new)
    }

    async fn record_activity(
        &self,
        row: &falcon_core::ActivityBucketRow,
    ) -> Result<(), falcon_core::PortError> {
        self.activity
            .upsert(row)
            .await
            .map_err(falcon_core::PortError::new)
    }
}

#[async_trait::async_trait]
impl falcon_core::ReviewSink for Repositories {
    async fn upsert_review_item(
        &self,
        row: &falcon_core::ReviewItemRow,
    ) -> Result<(), falcon_core::PortError> {
        self.reviews
            .upsert(row)
            .await
            .map_err(falcon_core::PortError::new)
    }

    async fn close_open_review_items(
        &self,
        camera_id: Option<falcon_core::CameraId>,
        keep: Option<falcon_core::ReviewItemId>,
    ) -> Result<u64, falcon_core::PortError> {
        self.reviews
            .close_open(camera_id, keep)
            .await
            .map_err(falcon_core::PortError::new)
    }
}

#[async_trait::async_trait]
impl falcon_core::FaceGallery for Repositories {
    async fn list_enrollments(
        &self,
    ) -> Result<Vec<falcon_core::FaceEnrollment>, falcon_core::PortError> {
        self.faces
            .list_enrollments()
            .await
            .map_err(falcon_core::PortError::new)
    }

    async fn get_identity(
        &self,
        id: falcon_core::FaceIdentityId,
    ) -> Result<Option<falcon_core::FaceIdentity>, falcon_core::PortError> {
        self.faces
            .get_identity(id)
            .await
            .map_err(falcon_core::PortError::new)
    }
}
