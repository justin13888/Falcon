//! Decoding face identity, enrollment and match rows.

use falcon_core::{
    CameraId, EventId, FaceEnrollmentId, FaceIdentityId, RecordingId, ReviewItemId, SegmentId,
};
use uuid::Uuid;

use crate::error::DbError;
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{
    FaceEnrollment, FaceIdentity, FaceMatchRow, FaceMatchWithIdentity, decode_embedding,
};

/// An enrollment write's failure: a foreign key violation is the identity,
/// deleted or never there.
pub(super) fn enrollment_error(enrollment: &FaceEnrollment, e: sqlx::Error) -> DbError {
    match &e {
        sqlx::Error::Database(db) if db.is_foreign_key_violation() => DbError::NotFound {
            entity: "face_identity",
            id: enrollment.identity_id.to_string(),
        },
        _ => DbError::Sqlx(e),
    }
}

/// The join's row shape: a match plus its identity's name.
pub(super) fn row_to_match_with_identity(
    row: &impl DbRow,
) -> Result<FaceMatchWithIdentity, DbError> {
    let identity_name: String = row.column("identity_name")?;
    Ok(FaceMatchWithIdentity {
        r#match: row_to_match(row)?,
        identity_name,
    })
}

pub(super) fn row_to_identity(row: &impl DbRow) -> Result<FaceIdentity, DbError> {
    let id_str: String = row.column("id")?;
    let id = Uuid::parse_str(&id_str).map_err(|e| DbError::InvalidRow {
        entity: "face_identity",
        source: format!("invalid id {id_str:?}: {e}").into(),
    })?;
    Ok(FaceIdentity {
        id: FaceIdentityId::from_uuid(id),
        name: row.column("name")?,
        description: row.column("description")?,
        created_at: row.column::<SqlTimestamp>("created_at")?.0,
        updated_at: row.column::<SqlTimestamp>("updated_at")?.0,
    })
}

pub(super) fn row_to_enrollment(row: &impl DbRow) -> Result<FaceEnrollment, DbError> {
    let id_str: String = row.column("id")?;
    let iid_str: String = row.column("identity_id")?;
    let blob: Vec<u8> = row.column("embedding")?;
    let id = Uuid::parse_str(&id_str).map_err(|e| DbError::InvalidRow {
        entity: "face_enrollment",
        source: format!("invalid id {id_str:?}: {e}").into(),
    })?;
    let iid = Uuid::parse_str(&iid_str).map_err(|e| DbError::InvalidRow {
        entity: "face_enrollment",
        source: format!("invalid identity_id {iid_str:?}: {e}").into(),
    })?;
    let embedding = decode_embedding(&blob).map_err(|e| DbError::InvalidRow {
        entity: "face_enrollment",
        source: format!("invalid embedding blob: {e}").into(),
    })?;
    Ok(FaceEnrollment {
        id: FaceEnrollmentId::from_uuid(id),
        identity_id: FaceIdentityId::from_uuid(iid),
        embedding,
        source_storage_key: row.column("source_storage_key")?,
        created_at: row.column::<SqlTimestamp>("created_at")?.0,
    })
}

fn row_to_match(row: &impl DbRow) -> Result<FaceMatchRow, DbError> {
    let id_str: String = row.column("id")?;
    let cid_str: String = row.column("camera_id")?;
    let iid_str: String = row.column("identity_id")?;
    let eid_str: String = row.column("enrollment_id")?;
    let id = Uuid::parse_str(&id_str).map_err(|e| DbError::InvalidRow {
        entity: "face_match",
        source: format!("invalid id {id_str:?}: {e}").into(),
    })?;
    let cid = Uuid::parse_str(&cid_str).map_err(|e| DbError::InvalidRow {
        entity: "face_match",
        source: format!("invalid camera_id {cid_str:?}: {e}").into(),
    })?;
    let iid = Uuid::parse_str(&iid_str).map_err(|e| DbError::InvalidRow {
        entity: "face_match",
        source: format!("invalid identity_id {iid_str:?}: {e}").into(),
    })?;
    let eid = Uuid::parse_str(&eid_str).map_err(|e| DbError::InvalidRow {
        entity: "face_match",
        source: format!("invalid enrollment_id {eid_str:?}: {e}").into(),
    })?;
    // Optional linkage: a NULL is the ordinary case for a camera that was
    // not recording, so an absent value must never be an error. A present
    // but unparseable value IS an error -- it means something wrote a
    // malformed id, which silently dropping would hide.
    let rid_str: Option<String> = row.column("recording_id")?;
    let sid_str: Option<String> = row.column("segment_id")?;
    let rid = rid_str
        .map(|s| Uuid::parse_str(&s))
        .transpose()
        .map_err(|e| DbError::InvalidRow {
            entity: "face_match",
            source: format!("invalid recording_id: {e}").into(),
        })?
        .map(RecordingId::from_uuid);
    let sid = sid_str
        .map(|s| Uuid::parse_str(&s))
        .transpose()
        .map_err(|e| DbError::InvalidRow {
            entity: "face_match",
            source: format!("invalid segment_id: {e}").into(),
        })?
        .map(SegmentId::from_uuid);
    let review_item_id = row
        .column::<Option<String>>("review_item_id")?
        .map(|s| Uuid::parse_str(&s))
        .transpose()
        .map_err(|e| DbError::InvalidRow {
            entity: "face_match",
            source: format!("invalid review_item_id: {e}").into(),
        })?
        .map(ReviewItemId::from_uuid);
    Ok(FaceMatchRow {
        id: EventId::from_uuid(id),
        camera_id: CameraId::from_uuid(cid),
        recording_id: rid,
        review_item_id,
        segment_id: sid,
        identity_id: FaceIdentityId::from_uuid(iid),
        enrollment_id: FaceEnrollmentId::from_uuid(eid),
        occurred_at: row.column::<SqlTimestamp>("occurred_at")?.0,
        similarity: row.column("similarity")?,
        bbox: [
            row.column("bbox_xmin")?,
            row.column("bbox_ymin")?,
            row.column("bbox_xmax")?,
            row.column("bbox_ymax")?,
        ],
        acknowledged_at: row
            .column::<Option<SqlTimestamp>>("acknowledged_at")?
            .map(|t| t.0),
    })
}
