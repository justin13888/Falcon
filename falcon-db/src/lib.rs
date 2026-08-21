//! Falcon persistent state: SQLite pool, migrations, per-aggregate
//! repository traits with `sqlx`-backed implementations.

mod error;
mod pool;
mod repositories;
mod types;

pub use error::DbError;
pub use pool::Pool;
pub use repositories::{
    AuditRepo, CameraRepo, DetectionFilter, DetectionRepo, FaceRepo, RecordingRepo, Repositories,
    SegmentRepo, SegmentWindow, SqlxAuditRepo, SqlxCameraRepo, SqlxDetectionRepo, SqlxFaceRepo,
    SqlxRecordingRepo, SqlxSegmentRepo, SqlxSystemEventRepo, SystemEventRepo,
};
pub use types::{
    AuditLogEntry, Camera, DetectionEventRow, FaceEnrollment, FaceIdentity, FaceMatchRow,
    Recording, RecordingStatus, Segment, SystemEventRow, SystemEventSeverity,
    camera_state_as_db_str, decode_embedding, encode_embedding, parse_camera_db_state,
};

#[cfg(any(test, feature = "mocks"))]
pub use repositories::{
    MockAuditRepo, MockCameraRepo, MockDetectionRepo, MockFaceRepo, MockRecordingRepo,
    MockSegmentRepo, MockSystemEventRepo,
};
