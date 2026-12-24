//! Face identities, enrollments, and match events.

use async_trait::async_trait;
use falcon_core::{
    CameraId, EventId, FaceEnrollmentId, FaceIdentityId, RecordingId, ReviewItemId, SegmentId,
    UnassignedFaceId,
};
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{
    FaceEnrollment, FaceIdentity, FaceMatchRow, FaceMatchWithIdentity, decode_embedding,
    encode_embedding,
};

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait FaceRepo: Send + Sync + 'static {
    // Identities
    async fn create_identity(&self, identity: &FaceIdentity) -> Result<(), DbError>;
    async fn rename_identity(
        &self,
        id: FaceIdentityId,
        name: String,
        description: Option<String>,
    ) -> Result<(), DbError>;
    /// Delete the identity with its enrollments and matches. That its face
    /// was seen stays on record, without saying whose (adr/0074).
    async fn delete_identity(&self, id: FaceIdentityId) -> Result<(), DbError>;
    async fn get_identity(&self, id: FaceIdentityId) -> Result<Option<FaceIdentity>, DbError>;
    async fn list_identities(&self, limit: u32, offset: u32) -> Result<Vec<FaceIdentity>, DbError>;

    // Enrollments
    /// Insert `enrollments`, and with `create` the identity they belong to,
    /// and delete the kept faces `used` they were made of (adr/0074),
    /// atomically. A taken name is `Conflict`; an identity that does not
    /// exist is `NotFound("face_identity")`, a kept face that is gone
    /// `NotFound("unassigned_face")`.
    async fn enroll<'a>(
        &self,
        create: Option<&'a FaceIdentity>,
        enrollments: &[FaceEnrollment],
        used: &[UnassignedFaceId],
    ) -> Result<(), DbError>;
    async fn add_enrollment(&self, enrollment: &FaceEnrollment) -> Result<(), DbError>;
    async fn delete_enrollment(&self, id: FaceEnrollmentId) -> Result<(), DbError>;
    async fn list_enrollments(&self) -> Result<Vec<FaceEnrollment>, DbError>;
    async fn list_enrollments_for_identity(
        &self,
        id: FaceIdentityId,
    ) -> Result<Vec<FaceEnrollment>, DbError>;

    // Match events
    async fn record_match(&self, m: &FaceMatchRow) -> Result<(), DbError>;
    async fn list_matches_for_camera(
        &self,
        camera_id: CameraId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<FaceMatchWithIdentity>, DbError>;
    async fn list_matches_for_identity(
        &self,
        identity_id: FaceIdentityId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<FaceMatchWithIdentity>, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxFaceRepo {
    pool: Pool,
}

impl SqlxFaceRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

const INSERT_IDENTITY: &str =
    "INSERT INTO face_identities (id, name, description, created_at, updated_at)
     VALUES ($1, $2, $3, $4, $5)";

const INSERT_ENROLLMENT: &str =
    "INSERT INTO face_enrollments (id, identity_id, embedding, source_storage_key, created_at)
     VALUES ($1, $2, $3, $4, $5)";

/// An enrollment write's failure: a foreign key violation is the identity,
/// deleted or never there.
fn enrollment_error(enrollment: &FaceEnrollment, e: sqlx::Error) -> DbError {
    match &e {
        sqlx::Error::Database(db) if db.is_foreign_key_violation() => DbError::NotFound {
            entity: "face_identity",
            id: enrollment.identity_id.to_string(),
        },
        _ => DbError::Sqlx(e),
    }
}

#[async_trait]
impl FaceRepo for SqlxFaceRepo {
    #[instrument(skip(self), fields(identity_id = %identity.id))]
    async fn create_identity(&self, identity: &FaceIdentity) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(INSERT_IDENTITY)
            .bind(identity.id.to_string())
            .bind(&identity.name)
            .bind(identity.description.as_deref())
            .bind(SqlTimestamp(identity.created_at))
            .bind(SqlTimestamp(identity.updated_at))
            .execute(p)
            .await
            .map(|_| ()))
        .map_err(|e| DbError::from_sqlx("face_identity", identity.name.clone(), e))
    }

    #[instrument(skip(self), fields(identity_id = %id))]
    async fn rename_identity(
        &self,
        id: FaceIdentityId,
        name: String,
        description: Option<String>,
    ) -> Result<(), DbError> {
        let now = SqlTimestamp(Timestamp::now());
        let affected = on_pool!(self.pool, |p| {
            sqlx::query(
            "UPDATE face_identities SET name = $1, description = $2, updated_at = $3 WHERE id = $4",
        )
        .bind(&name)
        .bind(description.as_deref())
        .bind(now)
        .bind(id.to_string())
        .execute(p)
        .await
        .map(|r| r.rows_affected())
        })
        .map_err(|e| DbError::from_sqlx("face_identity", name.clone(), e))?;
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "face_identity",
                id: id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(identity_id = %id))]
    async fn delete_identity(&self, id: FaceIdentityId) -> Result<(), DbError> {
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            sqlx::query("DELETE FROM face_identities WHERE id = $1")
                .bind(id.to_string())
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "UPDATE face_sightings SET label = 'cant_tell', identity_id = NULL
                 WHERE identity_id = $1",
            )
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip(self), fields(identity_id = %id))]
    async fn get_identity(&self, id: FaceIdentityId) -> Result<Option<FaceIdentity>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, name, description, created_at, updated_at FROM face_identities
             WHERE id = $1",
        )
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_identity)
        .transpose())
    }

    #[instrument(skip(self), fields(limit, offset))]
    async fn list_identities(&self, limit: u32, offset: u32) -> Result<Vec<FaceIdentity>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, name, description, created_at, updated_at FROM face_identities
             ORDER BY name ASC LIMIT $1 OFFSET $2",
        )
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_identity)
        .collect())
    }

    #[instrument(skip_all, fields(enrollments = enrollments.len()))]
    async fn enroll<'a>(
        &self,
        create: Option<&'a FaceIdentity>,
        enrollments: &[FaceEnrollment],
        used: &[UnassignedFaceId],
    ) -> Result<(), DbError> {
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            for face in used {
                let deleted = sqlx::query("DELETE FROM unassigned_faces WHERE id = $1")
                    .bind(face.to_string())
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                if deleted == 0 {
                    return Err(DbError::NotFound {
                        entity: "unassigned_face",
                        id: face.to_string(),
                    });
                }
            }
            if let Some(identity) = create {
                sqlx::query(INSERT_IDENTITY)
                    .bind(identity.id.to_string())
                    .bind(&identity.name)
                    .bind(identity.description.as_deref())
                    .bind(SqlTimestamp(identity.created_at))
                    .bind(SqlTimestamp(identity.updated_at))
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| DbError::from_sqlx("face_identity", &identity.name, e))?;
            }
            for enrollment in enrollments {
                sqlx::query(INSERT_ENROLLMENT)
                    .bind(enrollment.id.to_string())
                    .bind(enrollment.identity_id.to_string())
                    .bind(encode_embedding(&enrollment.embedding))
                    .bind(enrollment.source_storage_key.as_deref())
                    .bind(SqlTimestamp(enrollment.created_at))
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| enrollment_error(enrollment, e))?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip(self, enrollment), fields(enrollment_id = %enrollment.id, identity_id = %enrollment.identity_id))]
    async fn add_enrollment(&self, enrollment: &FaceEnrollment) -> Result<(), DbError> {
        let blob = encode_embedding(&enrollment.embedding);
        on_pool!(self.pool, |p| {
            sqlx::query(INSERT_ENROLLMENT)
                .bind(enrollment.id.to_string())
                .bind(enrollment.identity_id.to_string())
                .bind(blob)
                .bind(enrollment.source_storage_key.as_deref())
                .bind(SqlTimestamp(enrollment.created_at))
                .execute(p)
                .await?
                .rows_affected()
        });
        Ok(())
    }

    #[instrument(skip(self), fields(enrollment_id = %id))]
    async fn delete_enrollment(&self, id: FaceEnrollmentId) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM face_enrollments WHERE id = $1"
        )
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self))]
    async fn list_enrollments(&self) -> Result<Vec<FaceEnrollment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, identity_id, embedding, source_storage_key, created_at
             FROM face_enrollments ORDER BY created_at ASC",
        )
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_enrollment)
        .collect())
    }

    #[instrument(skip(self), fields(identity_id = %id))]
    async fn list_enrollments_for_identity(
        &self,
        id: FaceIdentityId,
    ) -> Result<Vec<FaceEnrollment>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, identity_id, embedding, source_storage_key, created_at
             FROM face_enrollments WHERE identity_id = $1 ORDER BY created_at ASC",
        )
        .bind(id.to_string())
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_enrollment)
        .collect())
    }

    #[instrument(skip(self, m), fields(match_id = %m.id))]
    async fn record_match(&self, m: &FaceMatchRow) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO face_matches
             (id, camera_id, recording_id, segment_id, identity_id, enrollment_id,
              occurred_at, similarity,
              bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax, acknowledged_at,
              review_item_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
        .bind(m.id.to_string())
        .bind(m.camera_id.to_string())
        .bind(m.recording_id.map(|id| id.to_string()))
        .bind(m.segment_id.map(|id| id.to_string()))
        .bind(m.identity_id.to_string())
        .bind(m.enrollment_id.to_string())
        .bind(SqlTimestamp(m.occurred_at))
        .bind(m.similarity)
        .bind(m.bbox[0])
        .bind(m.bbox[1])
        .bind(m.bbox[2])
        .bind(m.bbox[3])
        .bind(m.acknowledged_at.map(SqlTimestamp))
        .bind(m.review_item_id.map(|id| id.to_string()))
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self), fields(camera_id = %camera_id, limit, offset))]
    async fn list_matches_for_camera(
        &self,
        camera_id: CameraId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<FaceMatchWithIdentity>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT m.id, m.camera_id, m.recording_id, m.segment_id, m.identity_id,
                    m.enrollment_id, m.occurred_at, m.similarity,
                    m.bbox_xmin, m.bbox_ymin, m.bbox_xmax, m.bbox_ymax, m.acknowledged_at,
                    m.review_item_id, i.name AS identity_name
             FROM face_matches m
             JOIN face_identities i ON i.id = m.identity_id
             WHERE m.camera_id = $1 ORDER BY m.occurred_at DESC LIMIT $2 OFFSET $3",
        )
        .bind(camera_id.to_string())
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_match_with_identity)
        .collect())
    }

    #[instrument(skip(self), fields(identity_id = %identity_id, limit, offset))]
    async fn list_matches_for_identity(
        &self,
        identity_id: FaceIdentityId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<FaceMatchWithIdentity>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT m.id, m.camera_id, m.recording_id, m.segment_id, m.identity_id,
                    m.enrollment_id, m.occurred_at, m.similarity,
                    m.bbox_xmin, m.bbox_ymin, m.bbox_xmax, m.bbox_ymax, m.acknowledged_at,
                    m.review_item_id, i.name AS identity_name
             FROM face_matches m
             JOIN face_identities i ON i.id = m.identity_id
             WHERE m.identity_id = $1 ORDER BY m.occurred_at DESC LIMIT $2 OFFSET $3",
        )
        .bind(identity_id.to_string())
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_match_with_identity)
        .collect())
    }
}

/// The join's row shape: a match plus its identity's name.
fn row_to_match_with_identity(row: &impl DbRow) -> Result<FaceMatchWithIdentity, DbError> {
    let identity_name: String = row.column("identity_name")?;
    Ok(FaceMatchWithIdentity {
        r#match: row_to_match(row)?,
        identity_name,
    })
}

fn row_to_identity(row: &impl DbRow) -> Result<FaceIdentity, DbError> {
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

fn row_to_enrollment(row: &impl DbRow) -> Result<FaceEnrollment, DbError> {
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::testing::contract_tests;

    contract_tests!(
        deleting_an_enrollment_keeps_the_matches_it_produced,
        deleting_an_identity_still_removes_its_matches,
        identity_crud,
        list_identities_paginates_ordered_by_name,
        duplicate_name_is_a_conflict,
        enrollments_round_trip_embedding,
        enrolling_writes_the_person_and_every_photo_or_nothing,
        list_enrollments_spans_every_identity_oldest_first,
        matches_round_trip,
        migration_0028_drops_enrollments_and_nothing_else,
    );

    fn make_identity(name: &str) -> FaceIdentity {
        let now = Timestamp::now();
        FaceIdentity {
            id: FaceIdentityId::new(),
            name: name.into(),
            description: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn make_enrollment(iid: FaceIdentityId) -> FaceEnrollment {
        FaceEnrollment {
            id: FaceEnrollmentId::new(),
            identity_id: iid,
            embedding: (0..512).map(|i| i as f32 * 0.001).collect(),
            source_storage_key: None,
            created_at: Timestamp::now(),
        }
    }

    fn make_match(cid: CameraId, iid: FaceIdentityId, eid: FaceEnrollmentId) -> FaceMatchRow {
        FaceMatchRow {
            id: EventId::new(),
            camera_id: cid,
            recording_id: None,
            review_item_id: None,
            segment_id: None,
            identity_id: iid,
            enrollment_id: eid,
            occurred_at: Timestamp::now(),
            similarity: 0.8,
            bbox: [0.0, 0.0, 1.0, 1.0],
            acknowledged_at: None,
        }
    }

    /// Deleting one enrollment must not delete the match history it
    /// produced. `deleteFaceEnrollment` exists so an operator can drop a
    /// single bad enrollment -- a mis-cropped face poisoning an identity's
    /// matches -- without deleting the person; silently taking their
    /// recorded matches with it turns a correction into destruction of
    /// surveillance history. A match's `enrollment_id` is a hint to
    /// resolve, exactly like the footage linkage 0007 added, so it may
    /// dangle rather than force the row away.
    async fn deleting_an_enrollment_keeps_the_matches_it_produced(pool: Pool) {
        let repo = SqlxFaceRepo::new(pool);
        let identity = make_identity("Alice");
        repo.create_identity(&identity).await.unwrap();
        let enrollment = make_enrollment(identity.id);
        repo.add_enrollment(&enrollment).await.unwrap();
        repo.record_match(&make_match(CameraId::new(), identity.id, enrollment.id))
            .await
            .unwrap();

        repo.delete_enrollment(enrollment.id).await.unwrap();

        let history = repo
            .list_matches_for_identity(identity.id, 50, 0)
            .await
            .unwrap();
        assert_eq!(
            history.len(),
            1,
            "deleting an enrollment destroyed the match history it produced"
        );
        assert_eq!(
            history[0].r#match.enrollment_id, enrollment.id,
            "the match must keep naming the enrollment it came from, even a deleted one"
        );
    }

    /// The identity-level delete keeps cascading: removing a person removes
    /// their recorded matches, which is the erasure operation an operator
    /// asks for deliberately. This pins that the enrollment fix above did
    /// not widen into it.
    async fn deleting_an_identity_still_removes_its_matches(pool: Pool) {
        let repo = SqlxFaceRepo::new(pool);
        let identity = make_identity("Bob");
        repo.create_identity(&identity).await.unwrap();
        let enrollment = make_enrollment(identity.id);
        repo.add_enrollment(&enrollment).await.unwrap();
        let cid = CameraId::new();
        repo.record_match(&make_match(cid, identity.id, enrollment.id))
            .await
            .unwrap();

        repo.delete_identity(identity.id).await.unwrap();

        assert!(
            repo.list_matches_for_camera(cid, 50, 0)
                .await
                .unwrap()
                .is_empty(),
            "deleting an identity must still take its matches with it"
        );
    }

    async fn identity_crud(pool: Pool) {
        let repo = SqlxFaceRepo::new(pool);
        let alice = make_identity("Alice");
        repo.create_identity(&alice).await.unwrap();
        assert_eq!(repo.list_identities(50, 0).await.unwrap().len(), 1);
        repo.rename_identity(alice.id, "Alice Smith".into(), Some("desc".into()))
            .await
            .unwrap();
        let got = repo.get_identity(alice.id).await.unwrap().unwrap();
        assert_eq!(got.name, "Alice Smith");
        assert_eq!(got.description.as_deref(), Some("desc"));
        repo.delete_identity(alice.id).await.unwrap();
        assert!(repo.list_identities(50, 0).await.unwrap().is_empty());
    }

    async fn list_identities_paginates_ordered_by_name(pool: Pool) {
        let repo = SqlxFaceRepo::new(pool);
        for name in ["Ann", "Bea", "Cal", "Dan"] {
            repo.create_identity(&make_identity(name)).await.unwrap();
        }
        let page = repo.list_identities(2, 0).await.unwrap();
        assert_eq!(
            page.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            vec!["Ann", "Bea"]
        );
        let page = repo.list_identities(2, 2).await.unwrap();
        assert_eq!(
            page.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            vec!["Cal", "Dan"]
        );
    }

    async fn duplicate_name_is_a_conflict(pool: Pool) {
        let repo = SqlxFaceRepo::new(pool);
        let a = make_identity("Bob");
        let b = make_identity("Bob");
        repo.create_identity(&a).await.unwrap();
        let err = repo.create_identity(&b).await.unwrap_err();
        assert!(matches!(err, DbError::Conflict { .. }));
    }

    async fn enrollments_round_trip_embedding(pool: Pool) {
        let repo = SqlxFaceRepo::new(pool);
        let id = make_identity("Carol");
        repo.create_identity(&id).await.unwrap();
        let enr = make_enrollment(id.id);
        repo.add_enrollment(&enr).await.unwrap();
        let list = repo.list_enrollments_for_identity(id.id).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].embedding, enr.embedding);
    }

    async fn enrolling_writes_the_person_and_every_photo_or_nothing(pool: Pool) {
        let repo = SqlxFaceRepo::new(pool);
        let gail = make_identity("Gail");
        let first = make_enrollment(gail.id);
        let second = make_enrollment(gail.id);

        // The second row fails on its duplicate id, after the person and the
        // first were written.
        let twice = [first.clone(), first.clone()];
        repo.enroll(Some(&gail), &twice, &[]).await.unwrap_err();
        assert!(repo.get_identity(gail.id).await.unwrap().is_none());
        assert!(repo.list_enrollments().await.unwrap().is_empty());

        // The name is still free, so a retry succeeds.
        repo.enroll(Some(&gail), &[first, second], &[])
            .await
            .unwrap();
        assert!(repo.get_identity(gail.id).await.unwrap().is_some());
        let enrolled = repo.list_enrollments_for_identity(gail.id).await.unwrap();
        assert_eq!(enrolled.len(), 2);

        // An existing person gains to their enrollments.
        repo.enroll(None, &[make_enrollment(gail.id)], &[])
            .await
            .unwrap();
        let enrolled = repo.list_enrollments_for_identity(gail.id).await.unwrap();
        assert_eq!(enrolled.len(), 3);

        let namesake = make_identity("Gail");
        let err = repo
            .enroll(Some(&namesake), &[make_enrollment(namesake.id)], &[])
            .await
            .unwrap_err();
        assert!(matches!(err, DbError::Conflict { .. }), "{err}");
        let gone = make_enrollment(FaceIdentityId::new());
        let err = repo.enroll(None, &[gone], &[]).await.unwrap_err();
        assert!(
            matches!(
                err,
                DbError::NotFound {
                    entity: "face_identity",
                    ..
                }
            ),
            "{err}"
        );
        assert_eq!(repo.list_enrollments().await.unwrap().len(), 3);
    }

    /// The matcher loads every enrollment at once: all identities, oldest
    /// first, with the embedding intact, whatever order they were added in.
    async fn list_enrollments_spans_every_identity_oldest_first(pool: Pool) {
        let repo = SqlxFaceRepo::new(pool);
        assert!(repo.list_enrollments().await.unwrap().is_empty());
        let erin = make_identity("Erin");
        let finn = make_identity("Finn");
        repo.create_identity(&erin).await.unwrap();
        repo.create_identity(&finn).await.unwrap();
        let base = Timestamp::now();
        let at = |secs: i64| {
            base.checked_sub(jiff::SignedDuration::from_secs(secs))
                .unwrap()
        };
        let mut newest = make_enrollment(erin.id);
        newest.created_at = at(0);
        let mut oldest = make_enrollment(finn.id);
        oldest.created_at = at(20);
        let mut middle = make_enrollment(erin.id);
        middle.created_at = at(10);
        for e in [&newest, &oldest, &middle] {
            repo.add_enrollment(e).await.unwrap();
        }

        let all = repo.list_enrollments().await.unwrap();
        assert_eq!(
            all.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![oldest.id, middle.id, newest.id]
        );
        assert_eq!(all[0].identity_id, finn.id);
        assert_eq!(all[0].embedding, oldest.embedding);
    }

    async fn matches_round_trip(pool: Pool) {
        let repo = SqlxFaceRepo::new(pool);
        let id = make_identity("Dave");
        repo.create_identity(&id).await.unwrap();
        let enr = make_enrollment(id.id);
        repo.add_enrollment(&enr).await.unwrap();
        let cid = CameraId::new();
        let m = FaceMatchRow {
            review_item_id: Some(ReviewItemId::new()),
            ..make_match(cid, id.id, enr.id)
        };
        repo.record_match(&m).await.unwrap();
        let listed = repo.list_matches_for_camera(cid, 10, 0).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].r#match.review_item_id, m.review_item_id);
        assert_eq!(
            repo.list_matches_for_identity(id.id, 10, 0)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    /// The migration ran on the empty database already; it is run again over
    /// a person enrolled before faces were aligned.
    async fn migration_0028_drops_enrollments_and_nothing_else(pool: Pool) {
        let repo = SqlxFaceRepo::new(pool.clone());
        let identity = make_identity("Erin");
        repo.create_identity(&identity).await.unwrap();
        let enrollment = make_enrollment(identity.id);
        repo.add_enrollment(&enrollment).await.unwrap();
        repo.record_match(&make_match(CameraId::new(), identity.id, enrollment.id))
            .await
            .unwrap();
        match pool.inner() {
            crate::pool::Inner::Sqlite(p) => {
                let sql = include_str!("../../migrations/sqlite/0028_face_enrollment_reset.sql");
                sqlx::raw_sql(sql).execute(p).await.unwrap();
            }
            crate::pool::Inner::Postgres(p) => {
                let sql = include_str!("../../migrations/postgres/0028_face_enrollment_reset.sql");
                sqlx::raw_sql(sql).execute(p).await.unwrap();
            }
        }
        assert!(repo.list_enrollments().await.unwrap().is_empty());
        assert!(repo.get_identity(identity.id).await.unwrap().is_some());
        let matches = repo
            .list_matches_for_identity(identity.id, 10, 0)
            .await
            .unwrap();
        assert_eq!(matches.len(), 1);
    }
}
