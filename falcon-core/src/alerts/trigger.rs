//! What a rule may ask to hear about (adr/0072): review items, and faults
//! of the system itself.

use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::CameraId;

/// The kind of thing that raises a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertTrigger {
    /// A review item analysis wrote.
    ReviewItem,
    /// A camera meant to run has delivered no video for the rule's
    /// `camera_offline_seconds`.
    CameraOffline,
    /// A camera that was offline that long delivers video again.
    CameraOnline,
    /// A camera delivers video and none of it is being stored.
    RecordingGap,
    /// A store refuses or fails what is written to it.
    StorageFailure,
    /// A store short of room gave up footage before its camera's recording
    /// settings would have (adr/0066).
    FootageEvicted,
    /// An off-site copy is further behind than the rule's
    /// `replication_lag_seconds`.
    ReplicationLag,
}

impl AlertTrigger {
    /// Every trigger, in declaration order.
    pub const ALL: [Self; 7] = [
        Self::ReviewItem,
        Self::CameraOffline,
        Self::CameraOnline,
        Self::RecordingGap,
        Self::StorageFailure,
        Self::FootageEvicted,
        Self::ReplicationLag,
    ];

    /// The stored and wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReviewItem => "review_item",
            Self::CameraOffline => "camera_offline",
            Self::CameraOnline => "camera_online",
            Self::RecordingGap => "recording_gap",
            Self::StorageFailure => "storage_failure",
            Self::FootageEvicted => "footage_evicted",
            Self::ReplicationLag => "replication_lag",
        }
    }

    /// The inverse of [`Self::as_str`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == s)
    }

    /// Whether a rule's cooldown for this trigger is kept for each camera
    /// apart. The others concern a store, which every camera shares.
    #[must_use]
    pub fn cools_down_per_camera(self) -> bool {
        match self {
            Self::ReviewItem | Self::CameraOffline | Self::CameraOnline | Self::RecordingGap => {
                true
            }
            Self::StorageFailure | Self::FootageEvicted | Self::ReplicationLag => false,
        }
    }
}

/// What a running camera has delivered of late.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraDelivery {
    pub camera_id: CameraId,
    /// How long the camera has been running under its present settings.
    pub running_for: Duration,
    /// How long ago its last video frame came; `None` when none has since
    /// it began running.
    pub last_frame_ago: Option<Duration>,
    /// How long ago footage of it was last stored; `None` likewise. An age,
    /// like the others, as the clock may have been stepped since.
    pub last_footage_ago: Option<Duration>,
}

/// Watches the cameras this process runs.
pub trait CameraWatch: Send + Sync + 'static {
    /// Every camera running now. One that is disabled, or between two
    /// settings, is left out.
    fn deliveries(&self) -> Vec<CameraDelivery>;
}

/// What an off-site store is still owed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaBacklog {
    /// The store's location (adr/0061).
    pub target: String,
    /// When the oldest live operation it is owed was queued. A backfill of
    /// older footage is not counted: it is expected to take long, and live
    /// work goes ahead of it.
    pub oldest_queued_at: Timestamp,
}

/// The least `camera_offline_seconds` a rule may name: a camera silent for
/// less is reconnecting.
pub const MIN_CAMERA_OFFLINE_SECONDS: u32 = 10;

/// The least `replication_lag_seconds` a rule may name. Footage is sent a
/// chunk at a time, so a healthy copy is seconds behind, not minutes.
pub const MIN_REPLICATION_LAG_SECONDS: u32 = 60;
