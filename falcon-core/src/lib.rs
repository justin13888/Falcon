//! Falcon shared foundations: errors, IDs, clocks, configuration,
//! observability, graceful shutdown, and the in-process event bus.
//!
//! Other crates in the workspace depend on `falcon-core` and nothing else
//! from this repo. Keep this crate small and free of integration concerns
//! (no database driver, no HTTP server, no ONNX runtime).

#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod clock;
pub mod config;
pub mod error;
pub mod event_bus;
pub mod ids;
pub mod observability;
pub mod shutdown;

pub use clock::{Clock, WallClock};
pub use config::{
    AuthConfig, CameraConfig, DatabaseConfig, DetectionConfig, EncryptionConfig, FaceConfig,
    FalconConfig, KeyVaultConfig, ObservabilityConfig, RtspTransport, ServerConfig,
    StorageBackendConfig, StorageConfig,
};
pub use error::{ConfigError, ObservabilityError, ShutdownError};
pub use event_bus::{
    BroadcastEventBus, CameraState, CameraStateChangedEvent, DetectionEvent, Event, EventBus,
    EventBusError, EventPayload, EventStream, FaceMatchEvent, HealthStatus, SegmentWrittenEvent,
    SystemHealthEvent,
};
pub use ids::{
    CameraId, EventId, FaceEnrollmentId, FaceIdentityId, IdParseError, RecordingId, SegmentId,
    UserId,
};
pub use observability::{init, init_minimal, MetricsHandle, ObservabilityGuard};
pub use shutdown::{
    await_with_timeout, spawn_supervised, spawn_supervised_unit, GracefulShutdown,
};
