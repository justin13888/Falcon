//! Falcon persistent state: SQLite pool, migrations, per-aggregate
//! repository traits with `sqlx`-backed implementations.

pub mod error;
pub mod pool;
pub mod repositories;
pub mod types;

pub use error::DbError;
pub use pool::Pool;
pub use repositories::{
    AuditRepo, CameraRepo, DetectionRepo, FaceRepo, RecordingRepo, Repositories, SegmentRepo,
    SqlxAuditRepo, SqlxCameraRepo, SqlxDetectionRepo, SqlxFaceRepo, SqlxRecordingRepo,
    SqlxSegmentRepo, SqlxSystemEventRepo, SystemEventRepo,
};
pub use repositories::detection::DetectionFilter;
pub use repositories::segment::SegmentWindow;
pub use types::{
    AuditLogEntry, Camera, CameraDbState, DetectionEventRow, FaceEnrollment, FaceIdentity,
    FaceMatchRow, Recording, RecordingStatus, Segment, SystemEventRow, SystemEventSeverity,
    decode_embedding, encode_embedding,
};

#[cfg(any(test, feature = "mocks"))]
pub use repositories::{
    MockAuditRepo, MockCameraRepo, MockDetectionRepo, MockFaceRepo, MockRecordingRepo,
    MockSegmentRepo, MockSystemEventRepo,
};
