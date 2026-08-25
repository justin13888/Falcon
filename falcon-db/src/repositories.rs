//! Per-aggregate repository traits + sqlx-backed implementations.
//!
//! Each module exposes:
//! - a `Trait` defining async CRUD operations using `falcon-core` IDs
//! - a `Sqlx<Trait>` struct implementing the trait by talking to a `Pool`
//!
//! The `Repositories` bundle below groups them so server wiring can pass
//! one struct around.

mod audio;
mod audit;
mod camera;
mod detection;
mod face;
mod recording;
mod segment;
mod system_event;

use std::sync::Arc;

use crate::Pool;
pub use audio::{AudioFilter, AudioRepo, SqlxAudioRepo};
pub use audit::{AuditRepo, SqlxAuditRepo};
pub use camera::{CameraRepo, SqlxCameraRepo};
pub use detection::{DetectionFilter, DetectionRepo, SqlxDetectionRepo};
pub use face::{FaceRepo, SqlxFaceRepo};
pub use recording::{RecordingRepo, SqlxRecordingRepo};
pub use segment::{SegmentRepo, SegmentWindow, SqlxSegmentRepo};
pub use system_event::{SqlxSystemEventRepo, SystemEventRepo};

#[cfg(any(test, feature = "mocks"))]
pub use audio::MockAudioRepo;
#[cfg(any(test, feature = "mocks"))]
pub use audit::MockAuditRepo;
#[cfg(any(test, feature = "mocks"))]
pub use camera::MockCameraRepo;
#[cfg(any(test, feature = "mocks"))]
pub use detection::MockDetectionRepo;
#[cfg(any(test, feature = "mocks"))]
pub use face::MockFaceRepo;
#[cfg(any(test, feature = "mocks"))]
pub use recording::MockRecordingRepo;
#[cfg(any(test, feature = "mocks"))]
pub use segment::MockSegmentRepo;
#[cfg(any(test, feature = "mocks"))]
pub use system_event::MockSystemEventRepo;

/// Bundle of all repositories. Use this in app code to avoid threading a
/// bag of `Arc<dyn XRepo>` arguments through every constructor.
#[derive(Clone)]
pub struct Repositories {
    pub cameras: Arc<dyn CameraRepo>,
    pub recordings: Arc<dyn RecordingRepo>,
    pub segments: Arc<dyn SegmentRepo>,
    pub detections: Arc<dyn DetectionRepo>,
    pub audio: Arc<dyn AudioRepo>,
    pub faces: Arc<dyn FaceRepo>,
    pub system_events: Arc<dyn SystemEventRepo>,
    pub audit: Arc<dyn AuditRepo>,
}

impl Repositories {
    /// Build the bundle from a real database pool.
    #[must_use]
    pub fn from_pool(pool: Pool) -> Self {
        Self {
            cameras: Arc::new(SqlxCameraRepo::new(pool.clone())),
            recordings: Arc::new(SqlxRecordingRepo::new(pool.clone())),
            segments: Arc::new(SqlxSegmentRepo::new(pool.clone())),
            detections: Arc::new(SqlxDetectionRepo::new(pool.clone())),
            audio: Arc::new(SqlxAudioRepo::new(pool.clone())),
            faces: Arc::new(SqlxFaceRepo::new(pool.clone())),
            system_events: Arc::new(SqlxSystemEventRepo::new(pool.clone())),
            audit: Arc::new(SqlxAuditRepo::new(pool)),
        }
    }
}

impl std::fmt::Debug for Repositories {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repositories").finish_non_exhaustive()
    }
}
