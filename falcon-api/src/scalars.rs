//! Helpers for converting between `async_graphql::ID` and the typed
//! UUID newtypes in `falcon_core`.
//!
//! GraphQL surfaces represent IDs as opaque strings (`ID` scalar). Resolvers
//! parse them back into typed IDs via the helpers below; conversion the
//! other way is `IntoId::into_id()`.

use async_graphql::ID;
use falcon_core::{CameraId, EventId, FaceEnrollmentId, FaceIdentityId, RecordingId, SegmentId};

use crate::error::ApiError;

pub trait IntoId {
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
        pub fn $name(id: &ID) -> Result<$t, ApiError> {
            id.0.parse::<$t>()
                .map_err(|e| ApiError::BadRequest(format!(concat!("invalid ", $label, ": {}"), e)))
        }
    };
}

impl_parse!(parse_camera_id, CameraId, "CameraId");
impl_parse!(parse_recording_id, RecordingId, "RecordingId");
impl_parse!(parse_segment_id, SegmentId, "SegmentId");
impl_parse!(parse_event_id, EventId, "EventId");
impl_parse!(parse_face_identity_id, FaceIdentityId, "FaceIdentityId");
impl_parse!(
    parse_face_enrollment_id,
    FaceEnrollmentId,
    "FaceEnrollmentId"
);
