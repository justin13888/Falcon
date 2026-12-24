//! Kept faces nobody is assigned to (adr/0074). Both blobs of a row are
//! sealed before they reach this repository. A row becomes an enrollment
//! through [`FaceRepo::enroll`](super::FaceRepo::enroll).

use async_trait::async_trait;
use falcon_core::{CameraId, FaceSightingId, UnassignedFaceId};
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

const E: &str = "unassigned_face";

/// A kept face, without its thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnassignedFaceRow {
    pub id: UnassignedFaceId,
    pub sighting_id: FaceSightingId,
    pub camera_id: CameraId,
    pub seen_at: Timestamp,
    /// Sealed.
    pub embedding: Vec<u8>,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait UnassignedFaceRepo: Send + Sync + 'static {
    /// Insert a face and its sealed thumbnail.
    async fn insert(&self, face: &UnassignedFaceRow, thumbnail: &[u8]) -> Result<(), DbError>;
    /// Every face seen at or after `since`, newest first.
    async fn list(&self, since: Timestamp) -> Result<Vec<UnassignedFaceRow>, DbError>;
    /// The sealed thumbnail of a face seen at or after `since`, and the
    /// camera whose key opens it.
    async fn thumbnail(
        &self,
        id: UnassignedFaceId,
        since: Timestamp,
    ) -> Result<Option<(CameraId, Vec<u8>)>, DbError>;
    /// Delete one face. Returns whether there was one.
    async fn delete(&self, id: UnassignedFaceId) -> Result<bool, DbError>;
    /// Delete the faces seen before `before` and all but the newest `keep`
    /// of the rest. Returns how many went.
    async fn trim(&self, before: Timestamp, keep: u32) -> Result<u64, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxUnassignedFaceRepo {
    pool: Pool,
}

impl SqlxUnassignedFaceRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl UnassignedFaceRepo for SqlxUnassignedFaceRepo {
    #[instrument(skip(self, face, thumbnail), fields(face_id = %face.id))]
    async fn insert(&self, face: &UnassignedFaceRow, thumbnail: &[u8]) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO unassigned_faces
             (id, sighting_id, camera_id, seen_at, embedding, thumbnail)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(face.id.to_string())
        .bind(face.sighting_id.to_string())
        .bind(face.camera_id.to_string())
        .bind(SqlTimestamp(face.seen_at))
        .bind(face.embedding.clone())
        .bind(thumbnail.to_vec())
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self))]
    async fn list(&self, since: Timestamp) -> Result<Vec<UnassignedFaceRow>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, sighting_id, camera_id, seen_at, embedding
             FROM unassigned_faces WHERE seen_at >= $1
             ORDER BY seen_at DESC, id DESC",
        )
        .bind(SqlTimestamp(since))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_face)
        .collect())
    }

    #[instrument(skip(self), fields(face_id = %id))]
    async fn thumbnail(
        &self,
        id: UnassignedFaceId,
        since: Timestamp,
    ) -> Result<Option<(CameraId, Vec<u8>)>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT camera_id, thumbnail FROM unassigned_faces
             WHERE id = $1 AND seen_at >= $2",
        )
        .bind(id.to_string())
        .bind(SqlTimestamp(since))
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(|row| {
            Ok((
                CameraId::from_uuid(uuid(row, "camera_id")?),
                row.column("thumbnail")?,
            ))
        })
        .transpose())
    }

    #[instrument(skip(self), fields(face_id = %id))]
    async fn delete(&self, id: UnassignedFaceId) -> Result<bool, DbError> {
        let deleted = on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM unassigned_faces WHERE id = $1"
        )
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        Ok(deleted > 0)
    }

    #[instrument(skip(self))]
    async fn trim(&self, before: Timestamp, keep: u32) -> Result<u64, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM unassigned_faces
             WHERE seen_at < $1 OR id NOT IN (
                 SELECT id FROM unassigned_faces
                 ORDER BY seen_at DESC, id DESC LIMIT $2)",
        )
        .bind(SqlTimestamp(before))
        .bind(i64::from(keep))
        .execute(p)
        .await?
        .rows_affected()))
    }
}

fn uuid(row: &impl DbRow, column: &str) -> Result<Uuid, DbError> {
    Uuid::parse_str(&row.column::<String>(column)?).map_err(|e| DbError::InvalidRow {
        entity: E,
        source: format!("invalid {column}: {e}").into(),
    })
}

fn row_to_face(row: &impl DbRow) -> Result<UnassignedFaceRow, DbError> {
    Ok(UnassignedFaceRow {
        id: UnassignedFaceId::from_uuid(uuid(row, "id")?),
        sighting_id: FaceSightingId::from_uuid(uuid(row, "sighting_id")?),
        camera_id: CameraId::from_uuid(uuid(row, "camera_id")?),
        seen_at: row.column::<SqlTimestamp>("seen_at")?.0,
        embedding: row.column("embedding")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::{FaceEnrollment, FaceEnrollmentId, FaceIdentity, FaceIdentityId};
    use jiff::SignedDuration;

    use super::*;
    use crate::repositories::camera_group::tests::camera;
    use crate::repositories::{CameraRepo, FaceRepo, SqlxCameraRepo, SqlxFaceRepo};
    use crate::testing::contract_tests;

    contract_tests!(
        a_kept_face_round_trips_and_deletes,
        trimming_takes_the_expired_and_the_oldest_beyond_the_cap,
        a_removed_camera_takes_its_faces,
        assigning_moves_every_face_or_none,
    );

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000).unwrap() + SignedDuration::from_secs(second)
    }

    async fn keep(
        repo: &SqlxUnassignedFaceRepo,
        camera: CameraId,
        second: i64,
    ) -> UnassignedFaceId {
        let face = UnassignedFaceRow {
            id: UnassignedFaceId::new(),
            sighting_id: FaceSightingId::new(),
            camera_id: camera,
            seen_at: at(second),
            embedding: vec![0, 159, 255],
        };
        repo.insert(&face, b"\xff\xd8sealed").await.unwrap();
        face.id
    }

    async fn ids(repo: &SqlxUnassignedFaceRepo) -> Vec<UnassignedFaceId> {
        let kept = repo.list(at(-1000)).await.unwrap();
        kept.into_iter().map(|f| f.id).collect()
    }

    async fn a_kept_face_round_trips_and_deletes(pool: Pool) {
        let porch = camera(&pool, "porch").await;
        let repo = SqlxUnassignedFaceRepo::new(pool);
        let old = keep(&repo, porch, 0).await;
        let new = keep(&repo, porch, 10).await;
        assert_eq!(ids(&repo).await, [new, old]);
        let recent = repo.list(at(10)).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent.first().unwrap().embedding, [0, 159, 255]);

        let image = repo.thumbnail(old, at(0)).await.unwrap();
        assert_eq!(image, Some((porch, b"\xff\xd8sealed".to_vec())));
        assert_eq!(repo.thumbnail(old, at(1)).await.unwrap(), None);

        assert!(repo.delete(old).await.unwrap());
        assert!(!repo.delete(old).await.unwrap());
        assert_eq!(ids(&repo).await, [new]);
    }

    async fn trimming_takes_the_expired_and_the_oldest_beyond_the_cap(pool: Pool) {
        let porch = camera(&pool, "porch").await;
        let repo = SqlxUnassignedFaceRepo::new(pool);
        let mut faces = Vec::new();
        for second in 0..5 {
            faces.push(keep(&repo, porch, second).await);
        }
        faces.reverse();
        assert_eq!(repo.trim(at(1), 10).await.unwrap(), 1);
        assert_eq!(ids(&repo).await, faces[..4]);
        assert_eq!(repo.trim(at(1), 2).await.unwrap(), 2);
        assert_eq!(ids(&repo).await, faces[..2]);
        assert_eq!(repo.trim(at(1), 0).await.unwrap(), 2);
        assert!(ids(&repo).await.is_empty());
    }

    async fn a_removed_camera_takes_its_faces(pool: Pool) {
        let porch = camera(&pool, "porch").await;
        let yard = camera(&pool, "yard").await;
        let repo = SqlxUnassignedFaceRepo::new(pool.clone());
        keep(&repo, porch, 0).await;
        let stays = keep(&repo, yard, 0).await;
        SqlxCameraRepo::new(pool).delete(porch).await.unwrap();
        assert_eq!(ids(&repo).await, [stays]);
    }

    /// adr/0074: the kept faces go exactly when the enrollments made of them
    /// arrive, so nobody is enrolled twice from one or half enrolled.
    async fn assigning_moves_every_face_or_none(pool: Pool) {
        let porch = camera(&pool, "porch").await;
        let repo = SqlxUnassignedFaceRepo::new(pool.clone());
        let faces = SqlxFaceRepo::new(pool);
        let kept = [keep(&repo, porch, 0).await, keep(&repo, porch, 1).await];
        let alice = FaceIdentity {
            id: FaceIdentityId::new(),
            name: "Alice".into(),
            description: None,
            created_at: at(0),
            updated_at: at(0),
        };
        let enrollment = || FaceEnrollment {
            id: FaceEnrollmentId::new(),
            identity_id: alice.id,
            embedding: vec![1.0, 0.0],
            source_storage_key: None,
            created_at: at(0),
        };

        let gone = UnassignedFaceId::new();
        let err = faces
            .enroll(
                Some(&alice),
                &[enrollment(), enrollment()],
                &[kept[0], gone],
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, DbError::NotFound { entity: "unassigned_face", id } if *id == gone.to_string()),
            "{err}"
        );
        assert!(faces.get_identity(alice.id).await.unwrap().is_none());
        assert!(faces.list_enrollments().await.unwrap().is_empty());
        assert_eq!(ids(&repo).await.len(), 2);

        faces
            .enroll(Some(&alice), &[enrollment(), enrollment()], &kept)
            .await
            .unwrap();
        assert_eq!(faces.list_enrollments().await.unwrap().len(), 2);
        assert!(ids(&repo).await.is_empty());
    }
}
