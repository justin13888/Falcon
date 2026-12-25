//! Face identities, enrollments, and match events.

mod rows;

use async_trait::async_trait;
use falcon_core::{CameraId, FaceEnrollmentId, FaceIdentityId, UnassignedFaceId};
use jiff::Timestamp;
use tracing::instrument;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::time::SqlTimestamp;
use crate::types::{
    FaceEnrollment, FaceIdentity, FaceMatchRow, FaceMatchWithIdentity, encode_embedding,
};

use rows::{enrollment_error, row_to_enrollment, row_to_identity, row_to_match_with_identity};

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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
