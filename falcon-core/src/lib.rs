//! Falcon shared foundations: errors, IDs, clocks, configuration,
//! observability, graceful shutdown, and the in-process event bus.
//!
//! The layering rule: every crate in the workspace may depend on
//! `falcon-core`; `falcon-core` depends on nothing in the workspace. Keep this
//! crate small and free of integration concerns (no database driver, no HTTP
//! server, no ONNX runtime).

#![cfg_attr(docsrs, feature(doc_cfg))]

mod alerts;
mod build_info;
mod camera_stats;
mod clock;
mod config;
mod error;
mod event_bus;
mod export;
mod ids;
mod observability;
mod ports;
mod recording;
mod recording_cursor;
mod records;
mod shutdown;
mod supervise;
mod zones;

pub use alerts::{
    AlertAudience, AlertChannel, AlertChannelKind, AlertDelivery, AlertNotification, AlertNotifier,
    AlertOutbox, AlertRule, AlertStore, AlertTrigger, ArmingMode, ArmingState, ArmingTransition,
    CameraDelivery, CameraWatch, DeliveryState, DueDelivery, MAX_UTC_OFFSET_MINUTES,
    MIN_CAMERA_OFFLINE_SECONDS, MIN_REPLICATION_LAG_SECONDS, MINUTES_PER_DAY, PushKeys, PushServer,
    QuietHours, ReplicaBacklog, Weekday,
};
pub use build_info::{BuildInfo, LICENSE, REVISION, SOURCE_URL, VERSION};
pub use camera_stats::{
    AnalysisRate, CameraMeter, CameraSnapshot, CameraStats, GapSummary, LatencySummary, StreamRate,
};
pub use clock::{Clock, ClockWatch, WallClock};
pub use config::{
    AudioConfig, AuthConfig, CameraConfig, CameraIdentity, CameraPassword, CameraSettings,
    ClusterConfig, ConfigImport, DatabaseConfig, DescriptionConfig, DetectionConfig,
    EncryptionConfig, ExecutionProvider, FaceConfig, FalconConfig, IngestConfig, KeyVaultConfig,
    MOVED_TO_DATABASE, MaskConfig, MotionSource, ObservabilityConfig, PlateConfig, RtspTransport,
    RuntimeSettings, SearchConfig, SecretSource, ServerConfig, SnapshotConfig,
    StorageBackendConfig, StorageConfig, ZoneConfig, parse_trusted_proxies, validate_camera_masks,
    validate_camera_zones,
};
pub use error::{ConfigError, ObservabilityError};
pub use event_bus::{
    AudioClass, AudioEvent, BroadcastEventBus, CameraState, CameraStateChangedEvent,
    DetectionEvent, Event, EventBus, EventPayload, EventStream, EvictionLimit, FaceMatchEvent,
    FaceSeenEvent, FootageEvictedEvent, HealthRegistry, HealthSignal, HealthStatus,
    SegmentWrittenEvent, SystemHealthEvent,
};
pub use export::{
    ClipBody, ClipExporter, ClipRange, EXPORT_MAX_SPAN, ExportError, ExportJob, ExportState,
    INLINE_CLIP_MAX_SPAN, SignedManifest, Timelapse,
};
pub use ids::{
    AlertChannelId, AlertDeliveryId, AlertNotificationId, AlertRuleId, ApiTokenId, CameraGroupId,
    CameraId, EventId, ExportId, FaceEnrollmentId, FaceIdentityId, FaceSightingId, HoldId,
    IdParseError, RecordingId, ReplicaId, ReviewItemId, SegmentId, SessionId, StillId,
    UnassignedFaceId, UserId,
};
pub use observability::{
    MetricsHandle, ObservabilityGuard, init, init_minimal, init_minimal_stderr,
};
pub use ports::{
    DetectionSink, EventDescriptions, FaceGallery, FaceMemory, PortError, ReviewSink, StillStore,
};
pub use recording::{
    ClockTime, RecordingMode, RecordingSchedule, RecordingSettings, ScheduleWindow, UtcOffset,
    validate_recording_settings,
};
pub use recording_cursor::{RecordingCursors, RecordingPosition};
pub use records::{
    ActivityBucketRow, AudioEventRow, DetectionEventRow, FaceEnrollment, FaceIdentity, FaceLabel,
    FaceMatchRow, FaceSightingRow, PreviewTiles, ReviewItemRow, ReviewSeverity, StillKind,
    StillRow, UnassignedFace,
};
pub use shutdown::{GracefulShutdown, await_with_timeout};
pub use supervise::{
    Backoff, RESTART_INITIAL, RESTART_MAX, TaskExit, jittered, panic_message, spawn_supervised,
    supervise,
};
pub use zones::{ZONE_ANALYSIS_HEIGHT, ZONE_ANALYSIS_WIDTH, ZoneMask, rasterize_polygon};

#[cfg(any(test, feature = "mocks"))]
pub use clock::MockClock;
#[cfg(any(test, feature = "mocks"))]
pub use event_bus::MockEventBus;
#[cfg(any(test, feature = "mocks"))]
pub use ports::{
    MockDetectionSink, MockFaceGallery, MockFaceMemory, MockReviewSink, MockStillStore,
};
