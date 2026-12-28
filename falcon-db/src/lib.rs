//! Falcon persistent state: a SQLite or PostgreSQL pool (adr/0006), each
//! backend's migrations, and per-aggregate repository traits with one
//! `sqlx`-backed implementation that serves both backends.

mod error;
mod instance_lock;
mod pool;
mod repositories;
mod row;
mod signals;
#[cfg(test)]
mod testing;
mod time;
mod types;

pub use error::DbError;
pub use instance_lock::InstanceLock;
pub use pool::{Backend, Pool};
pub use repositories::{ActivityRepo, SqlxActivityRepo};
pub use repositories::{
    AdminGuarded, AlertChannelRepo, AlertNotificationRepo, AlertOutboxRepo, AlertRuleRepo,
    ArmingRepo, SqlxAlertChannelRepo, SqlxAlertNotificationRepo, SqlxAlertOutboxRepo,
    SqlxAlertRuleRepo, SqlxArmingRepo,
};
pub use repositories::{
    ApiTokenRepo, AudioFilter, AudioRepo, AuditRepo, CameraRepo, CameraWrites, ChunkRepo,
    DetectionFilter, DetectionRepo, EventJournalRepo, FaceRepo, GrantRepo, JournalEntry,
    JournalPage, RecordingRepo, Repositories, ReviewFilter, ReviewMark, ReviewRepo, SegmentRepo,
    SegmentWindow, SessionRepo, SqlxApiTokenRepo, SqlxAudioRepo, SqlxAuditRepo, SqlxCameraRepo,
    SqlxChunkRepo, SqlxDetectionRepo, SqlxEventJournalRepo, SqlxFaceRepo, SqlxGrantRepo,
    SqlxRecordingRepo, SqlxReviewRepo, SqlxSegmentRepo, SqlxSessionRepo, SqlxSystemEventRepo,
    SqlxUserRepo, SystemEventRepo, TierUsage, UserChanges, UserRepo,
};
pub use repositories::{CameraGroup, CameraGroupRepo, SqlxCameraGroupRepo};
pub use repositories::{CameraLeaseRepo, ClusterView, SqlxCameraLeaseRepo};
pub use repositories::{CameraRecord, SettingsRepo, SqlxSettingsRepo, StoredSettings};
pub use repositories::{ChunkFootage, ChunkWriter, OpenChunk};
pub use repositories::{DataKey, DataKeyRepo, SqlxDataKeyRepo};
pub use repositories::{DescriptionRepo, SqlxDescriptionRepo, StillDescription};
pub use repositories::{
    EmbeddingFilter, EmbeddingRepo, SqlxEmbeddingRepo, StillEmbedding, ThumbnailCursor,
};
pub use repositories::{ExportHolder, ExportJobRepo, SqlxExportJobRepo};
pub use repositories::{
    FaceSightingFilter, FaceSightingRepo, FaceSightingWithIdentity, SqlxFaceSightingRepo,
};
pub use repositories::{Hold, HoldFilter, HoldRepo, SqlxHoldRepo};
pub use repositories::{IdentityRepo, SqlxIdentityRepo};
pub use repositories::{OidcLogin, OidcLoginRepo, SqlxOidcLoginRepo};
pub use repositories::{
    ReplicationOp, ReplicationRepo, ReplicationStatus, ReplicationTask, SqlxReplicationRepo,
};
pub use repositories::{ReviewCursor, ReviewDay, ReviewedItem};
pub use repositories::{Setup, SetupTokenRepo, SqlxSetupTokenRepo};
pub use repositories::{SqlxStillRepo, StillFilter, StillRepo};
pub use repositories::{SqlxStoreIdentityRepo, StoreIdentityRepo, StoreOpenRow, StoreRow};
pub use repositories::{SqlxUnassignedFaceRepo, UnassignedFaceRepo, UnassignedFaceRow};
pub use signals::{Signal, Signals};
pub use types::{
    ApiToken, AudioEventRow, AuditLogEntry, Camera, Chunk, ChunkState, ChunkTier, DeletionReason,
    DetectionEventRow, FaceEnrollment, FaceIdentity, FaceMatchRow, FaceMatchWithIdentity,
    FootageDeletion, OidcLink, Recording, RecordingStatus, Role, Segment, Session,
    SessionTransport, SystemEventRow, SystemEventSeverity, User, camera_state_as_db_str,
    decode_embedding, encode_embedding, parse_camera_db_state,
};

#[cfg(any(test, feature = "mocks"))]
pub use repositories::MockActivityRepo;
#[cfg(any(test, feature = "mocks"))]
pub use repositories::MockCameraGroupRepo;
#[cfg(any(test, feature = "mocks"))]
pub use repositories::MockCameraLeaseRepo;
#[cfg(any(test, feature = "mocks"))]
pub use repositories::MockEmbeddingRepo;
#[cfg(any(test, feature = "mocks"))]
pub use repositories::MockHoldRepo;
#[cfg(any(test, feature = "mocks"))]
pub use repositories::{
    MockAlertChannelRepo, MockAlertNotificationRepo, MockAlertOutboxRepo, MockAlertRuleRepo,
    MockArmingRepo,
};
#[cfg(any(test, feature = "mocks"))]
pub use repositories::{
    MockApiTokenRepo, MockAudioRepo, MockAuditRepo, MockCameraRepo, MockChunkRepo,
    MockDetectionRepo, MockEventJournalRepo, MockFaceRepo, MockGrantRepo, MockRecordingRepo,
    MockReviewRepo, MockSegmentRepo, MockSessionRepo, MockSystemEventRepo, MockUserRepo,
};
#[cfg(any(test, feature = "mocks"))]
pub use repositories::{
    MockDataKeyRepo, MockReplicationRepo, MockSettingsRepo, MockStillRepo, MockStoreIdentityRepo,
};
#[cfg(any(test, feature = "mocks"))]
pub use repositories::{MockFaceSightingRepo, MockUnassignedFaceRepo};
