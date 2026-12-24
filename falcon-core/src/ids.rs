//! Typed newtype identifiers backed by UUIDv7.
//!
//! UUIDv7 is lexicographically sortable by timestamp, which makes the IDs
//! useful as natural sort keys for time-ordered tables (segments, events).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Errors returned when parsing an identifier from a string.
#[derive(Debug, thiserror::Error)]
#[error("failed to parse {kind} from {input:?}: {source}")]
pub struct IdParseError {
    pub kind: &'static str,
    pub input: String,
    #[source]
    pub source: uuid::Error,
}

macro_rules! define_id {
    ($(#[$attr:meta])* $name:ident, $kind:literal) => {
        $(#[$attr])*
        #[derive(
            Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub Uuid);

        impl $name {
            #[must_use]
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            #[must_use]
            pub const fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            #[must_use]
            pub const fn as_uuid(&self) -> Uuid {
                self.0
            }

            #[must_use]
            pub const fn kind(&self) -> &'static str {
                $kind
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl FromStr for $name {
            type Err = IdParseError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(s)
                    .map(Self)
                    .map_err(|source| IdParseError { kind: $kind, input: s.to_string(), source })
            }
        }

        impl From<Uuid> for $name {
            fn from(uuid: Uuid) -> Self {
                Self(uuid)
            }
        }

        impl From<$name> for Uuid {
            fn from(id: $name) -> Self {
                id.0
            }
        }
    };
}

define_id!(
    /// Identifier for a configured camera.
    CameraId,
    "CameraId"
);
define_id!(
    /// Identifier for a camera group: a named, ordered set of cameras that
    /// a grant, a filter or an alert rule can name as one.
    CameraGroupId,
    "CameraGroupId"
);
define_id!(
    /// Identifier for a recording session (one per `start_streaming` invocation per camera).
    RecordingId,
    "RecordingId"
);
define_id!(
    /// Identifier for an individual fMP4 segment within a recording.
    SegmentId,
    "SegmentId"
);
define_id!(
    /// Identifier for one run of a server process on its database
    /// (adr/0075). A restart is another replica, so what a run held is never
    /// taken for its successor's.
    ReplicaId,
    "ReplicaId"
);
define_id!(
    /// Identifier for a detection or other system event.
    EventId,
    "EventId"
);
define_id!(
    /// Identifier for a review item: the tracked objects of one camera
    /// grouped into one event to review (adr/0038).
    ReviewItemId,
    "ReviewItemId"
);
define_id!(
    /// Identifier for a stored still frame (adr/0065).
    StillId,
    "StillId"
);
define_id!(
    /// Identifier for an enrolled face identity (a person).
    FaceIdentityId,
    "FaceIdentityId"
);
define_id!(
    /// Identifier for a single face enrollment sample (one per enrolled image).
    FaceEnrollmentId,
    "FaceEnrollmentId"
);
define_id!(
    /// Identifier for one tracked person's face having been seen (adr/0074).
    FaceSightingId,
    "FaceSightingId"
);
define_id!(
    /// Identifier for a kept face nobody is assigned to (adr/0074).
    UnassignedFaceId,
    "UnassignedFaceId"
);
define_id!(
    /// Identifier for a Falcon account, local or linked to an OIDC subject
    /// (adr/0005).
    UserId,
    "UserId"
);
define_id!(
    /// Identifier for a server-side login session.
    SessionId,
    "SessionId"
);
define_id!(
    /// Identifier for a scoped API token.
    ApiTokenId,
    "ApiTokenId"
);
define_id!(
    /// Identifier for a clip export job (adr/0042).
    ExportId,
    "ExportId"
);
define_id!(
    /// Identifier for a retention hold: footage nothing may delete while
    /// it stands (adr/0064).
    HoldId,
    "HoldId"
);
define_id!(
    /// Identifier for a user's alert rule (adr/0072).
    AlertRuleId,
    "AlertRuleId"
);
define_id!(
    /// Identifier for a user's alert delivery channel: a webhook or a
    /// UnifiedPush endpoint (adr/0072).
    AlertChannelId,
    "AlertChannelId"
);
define_id!(
    /// Identifier for a notification raised for one user (adr/0072).
    AlertNotificationId,
    "AlertNotificationId"
);
define_id!(
    /// Identifier for one notification's delivery to one channel: a row of
    /// the delivery outbox (adr/0072).
    AlertDeliveryId,
    "AlertDeliveryId"
);

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_increasing() {
        let a = CameraId::new();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = CameraId::new();
        assert_ne!(a, b);
        assert!(
            b > a,
            "UUIDv7 should be monotonically increasing across calls"
        );
    }

    #[test]
    fn round_trips_through_string() {
        let id = SegmentId::new();
        let s = id.to_string();
        let parsed: SegmentId = s.parse().unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn rejects_invalid_uuid() {
        let err = "not-a-uuid".parse::<EventId>().unwrap_err();
        assert_eq!(err.kind, "EventId");
        assert_eq!(err.input, "not-a-uuid");
    }

    #[test]
    fn distinct_id_types_do_not_unify() {
        // Compile-time guarantee: this test exists to make the intent explicit.
        // Concretely: `let _: CameraId = SegmentId::new();` does not compile.
        let cam = CameraId::new();
        let seg = SegmentId::new();
        assert_ne!(cam.as_uuid(), seg.as_uuid());
    }

    #[test]
    fn serde_round_trip() {
        let id = FaceIdentityId::new();
        let json = serde_json::to_string(&id).unwrap();
        let back: FaceIdentityId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, back);
    }
}
