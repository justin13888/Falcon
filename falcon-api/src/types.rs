//! The API's wire types: what requests carry and responses return.
//!
//! Field names are `snake_case`, ids are UUIDs and instants are RFC 3339
//! UTC strings. Each type converts from the repository row or bus event it
//! presents; none is stored.

mod alerts;
mod camera_check;
mod camera_groups;
mod camera_recording;
mod cameras;
mod events;
mod export;
mod faces;
mod holds;
mod identity;
mod playback;
mod review;
mod search;
mod settings;
mod stills;
mod system;

pub use alerts::{
    AlertChannel, AlertChannelKind, AlertDelivery, AlertNotification, AlertNotificationDetail,
    AlertRule, AlertRuleInput, AlertTrigger, Arming, ArmingMode, ArmingTransition,
    CreateAlertChannel, CreatedAlertChannel, DeliveryState, PushKey, PushSubscriptionKeys,
    QuietHours, SetArming, Weekday,
};
pub use camera_check::{
    CameraCheck, CameraCheckId, CameraCheckResult, CameraCheckStatus, CheckCamera, CheckedStream,
};
pub use camera_groups::{CameraGroup, CameraGroupGrants, CameraGroupInput};
pub use camera_recording::{
    CameraRecording, RecordingMode, RecordingSchedule, RecordingSettings, ScheduleWindow,
};
pub use cameras::{
    AddCamera, Camera, CameraCredentialsInput, CameraMask, CameraSettings, CameraSettingsPatch,
    CameraState, CameraZone, LiveStream, MotionSource, SetMasks, SetZones, StreamKind, StreamToken,
    UpdateCamera,
};
pub use events::{
    AudioEvent, CameraStateChange, DetectionEvent, EvictionLimit, FootageEvicted, SegmentWritten,
    StreamEvent, SystemHealth,
};
pub use export::{CreateExport, Export, ExportManifest, ExportSigningKey, ExportStatus, Timelapse};
pub use faces::{
    AssignFaces, EnrollFace, FaceIdentity, FaceLabel, FaceMatch, FaceSighting, RenameFaceIdentity,
    UnassignedFace, UnassignedFaceGroup,
};
pub use holds::{CreateHold, Hold};
pub use identity::{
    Account, AccountRole, ApiTokenInfo, CameraGrants, ChangePassword, CreateAccount,
    CreateApiToken, CreatedApiToken, CredentialType, Login, LoginSession, LoginTransport, Me,
    SessionInfo, Setup, SetupStatus, TokenScope, UpdateAccount,
};
pub use playback::{
    ActivityBucket, ActivitySeries, PlaybackGap, PlaybackRecording, PlaybackSegment,
    PlaybackTimeline, Recording, RecordingStatus, Segment,
};
pub use review::{ReviewDay, ReviewItem, ReviewPage, ReviewSeverity, ReviewedItem};
pub use search::SearchMatch;
pub use settings::{
    AudioSettings, DetectionSettings, ExecutionProvider, FaceSettings, IngestSettings, Settings,
    UpdateSettings,
};
pub use stills::{PreviewTiles, Still, StillKind};
pub use system::{
    AnalysisRate, AuditEntry, AuditedFootage, BuildIdentity, CameraFootage, CameraGaps,
    CameraHealth, DeletionReason, DiscoveredCamera, FootageDeletion, FootageWarning,
    ForecastOutcome, HealthStatus, Latency, StorageDisk, StorageForecast, StorageHealth,
};
