//! Decoding lease rows.

use std::time::Duration;

use falcon_core::CameraId;
use uuid::Uuid;

use crate::error::DbError;

pub(super) fn millis(ttl: Duration) -> i64 {
    i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX)
}

pub(super) fn invalid(entity: &'static str, what: &str, raw: &str) -> DbError {
    DbError::InvalidRow {
        entity,
        source: format!("invalid {what} {raw:?}").into(),
    }
}

pub(super) fn camera(raw: &str) -> Result<CameraId, DbError> {
    Uuid::parse_str(raw)
        .map(CameraId::from_uuid)
        .map_err(|_| invalid("camera_lease", "camera_id", raw))
}

pub(super) fn cameras(raw: Vec<String>) -> Result<Vec<CameraId>, DbError> {
    raw.iter().map(|id| camera(id)).collect()
}

/// A count or a span the database computed; never negative.
pub(super) fn unsigned<T: TryFrom<i64> + Default>(raw: i64) -> T {
    T::try_from(raw.max(0)).unwrap_or_default()
}
