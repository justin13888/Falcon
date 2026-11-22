//! Helpers for converting between `async_graphql::ID` and the typed
//! UUID newtypes in `falcon_core`.
//!
//! GraphQL surfaces represent IDs as opaque strings (`ID` scalar). Resolvers
//! parse them back into typed IDs via the helpers below; conversion the
//! other way is `IntoId::into_id()`. [`DateTime`] is the `DateTime` scalar
//! every timestamp field and argument uses.

use async_graphql::{ID, InputValueError, InputValueResult, Scalar, ScalarType, Value};
use falcon_core::{CameraId, EventId, FaceEnrollmentId, FaceIdentityId, RecordingId, SegmentId};
use jiff::Timestamp;

use crate::error::bad_request;

pub(crate) trait IntoId {
    fn into_id(self) -> ID;
}

macro_rules! impl_into_id {
    ($t:ty) => {
        impl IntoId for $t {
            fn into_id(self) -> ID {
                ID(self.to_string())
            }
        }
    };
}

impl_into_id!(CameraId);
impl_into_id!(RecordingId);
impl_into_id!(SegmentId);
impl_into_id!(EventId);
impl_into_id!(FaceIdentityId);
impl_into_id!(FaceEnrollmentId);

macro_rules! impl_parse {
    ($name:ident, $t:ty, $label:literal) => {
        /// Parse the opaque `ID`; malformed input is a `BAD_REQUEST`-coded
        /// field error with the pinned `invalid <Type>: …` message
        /// (api/graphql.md scalars).
        pub(crate) fn $name(id: &ID) -> Result<$t, async_graphql::Error> {
            id.0.parse::<$t>()
                .map_err(|e| bad_request(format!(concat!("invalid ", $label, ": {}"), e)))
        }
    };
}

impl_parse!(parse_camera_id, CameraId, "CameraId");
impl_parse!(parse_recording_id, RecordingId, "RecordingId");
impl_parse!(parse_event_id, EventId, "EventId");
impl_parse!(parse_face_identity_id, FaceIdentityId, "FaceIdentityId");
impl_parse!(
    parse_face_enrollment_id,
    FaceEnrollmentId,
    "FaceEnrollmentId"
);

/// The `DateTime` scalar: an instant as an RFC 3339 string.
///
/// Input accepts any RFC 3339 offset; output is always UTC with a `Z`
/// suffix and the shortest exact fractional second. async-graphql ships no
/// scalar for jiff 1, so this wraps [`Timestamp`] under the scalar name the
/// schema already used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DateTime(pub(crate) Timestamp);

#[Scalar(
    name = "DateTime",
    specified_by_url = "https://datatracker.ietf.org/doc/html/rfc3339"
)]
impl ScalarType for DateTime {
    fn parse(value: Value) -> InputValueResult<Self> {
        match &value {
            Value::String(s) => Ok(Self(s.parse::<Timestamp>()?)),
            _ => Err(InputValueError::expected_type(value)),
        }
    }

    fn to_value(&self) -> Value {
        Value::String(self.0.to_string())
    }
}

impl From<Timestamp> for DateTime {
    fn from(ts: Timestamp) -> Self {
        Self(ts)
    }
}

impl From<DateTime> for Timestamp {
    fn from(dt: DateTime) -> Self {
        dt.0
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn date_time_reads_any_offset_and_writes_utc() {
        let parsed = DateTime::parse(Value::String("2026-01-02T05:04:05.5+02:00".into())).unwrap();
        assert_eq!(
            parsed.0,
            Timestamp::new(1_767_323_045, 500_000_000).unwrap()
        );
        assert_eq!(
            parsed.to_value(),
            Value::String("2026-01-02T03:04:05.5Z".into())
        );
    }

    #[test]
    fn date_time_refuses_a_missing_offset_and_non_strings() {
        assert!(DateTime::parse(Value::String("2026-01-02T03:04:05".into())).is_err());
        assert!(DateTime::parse(Value::Number(1.into())).is_err());
    }
}
