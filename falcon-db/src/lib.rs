//! Falcon persistent state: a SQLite or PostgreSQL pool (adr/0006), each
//! backend's migrations, and per-aggregate repository traits with one
//! `sqlx`-backed implementation that serves both backends.

mod error;
mod pool;
mod repositories;
mod row;
#[cfg(test)]
mod testing;
mod time;
mod types;

pub use error::DbError;
pub use pool::{Backend, Pool};
pub use repositories::{
    AudioFilter, AudioRepo, AuditRepo, CameraRepo, ChunkRepo, DetectionFilter, DetectionRepo,
    EventJournalRepo, FaceRepo, JournalEntry, JournalPage, RecordingRepo, Repositories,
    ReviewFilter, ReviewMark, ReviewRepo, SegmentRepo, SegmentWindow, SqlxAudioRepo, SqlxAuditRepo,
    SqlxCameraRepo, SqlxChunkRepo, SqlxDetectionRepo, SqlxEventJournalRepo, SqlxFaceRepo,
    SqlxRecordingRepo, SqlxReviewRepo, SqlxSegmentRepo, SqlxSystemEventRepo, SystemEventRepo,
};
pub use types::{
    AudioEventRow, AuditLogEntry, Camera, Chunk, ChunkState, DetectionEventRow, FaceEnrollment,
    FaceIdentity, FaceMatchRow, FaceMatchWithIdentity, Recording, RecordingStatus, Segment,
    SystemEventRow, SystemEventSeverity, camera_state_as_db_str, decode_embedding,
    encode_embedding, parse_camera_db_state,
};

#[cfg(any(test, feature = "mocks"))]
pub use repositories::{
    MockAudioRepo, MockAuditRepo, MockCameraRepo, MockChunkRepo, MockDetectionRepo,
    MockEventJournalRepo, MockFaceRepo, MockRecordingRepo, MockReviewRepo, MockSegmentRepo,
    MockSystemEventRepo,
};
