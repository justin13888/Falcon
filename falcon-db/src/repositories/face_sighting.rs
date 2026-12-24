//! Faces seen, recognised or not (adr/0074).

use async_trait::async_trait;
use falcon_core::{
    CameraId, FaceIdentityId, FaceLabel, FaceSightingId, FaceSightingRow, RecordingId,
    ReviewItemId, SegmentId,
};
use jiff::Timestamp;
use sqlx::encode::Encode;
use sqlx::types::Type;
use sqlx::{Database, QueryBuilder};
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

const E: &str = "face_sighting";

/// Which sightings to list. Every field is optional; none lists all.
#[derive(Debug, Clone, Default)]
pub struct FaceSightingFilter {
    pub camera_id: Option<CameraId>,
    pub label: Option<FaceLabel>,
    /// Only sightings linked to this review item.
    pub review_item_id: Option<ReviewItemId>,
    /// Only sightings at or after this instant.
    pub since: Option<Timestamp>,
    /// Only sightings before this instant.
    pub until: Option<Timestamp>,
    /// Only these cameras' sightings: the cameras a caller is granted
    /// (adr/0005). `None` is every camera; an empty set matches nothing.
    pub cameras: Option<Vec<CameraId>>,
}

/// A sighting and, when it is known whose, their name.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceSightingWithIdentity {
    pub sighting: FaceSightingRow,
    pub identity_name: Option<String>,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait FaceSightingRepo: Send + Sync + 'static {
    /// Insert the sighting, or settle the label of a stored one. A settled
    /// label stays, so writes may arrive in any order. A known one whose
    /// identity is gone is stored as one that cannot be told. The sighting is
    /// linked to the row's review item beside any earlier ones; the stored
    /// one keeps the first.
    async fn record(&self, row: &FaceSightingRow) -> Result<(), DbError>;
    /// Newest first.
    async fn list(
        &self,
        filter: &FaceSightingFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<FaceSightingWithIdentity>, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxFaceSightingRepo {
    pool: Pool,
}

impl SqlxFaceSightingRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl FaceSightingRepo for SqlxFaceSightingRepo {
    #[instrument(skip(self, row), fields(sighting_id = %row.id, label = row.label.as_str()))]
    async fn record(&self, row: &FaceSightingRow) -> Result<(), DbError> {
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            sqlx::query(
                "INSERT INTO face_sightings
             (id, camera_id, recording_id, segment_id, review_item_id, occurred_at,
              label, identity_id, confidence,
              bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax)
             VALUES ($1, $2, $3, $4, $5, $6,
                     CASE WHEN $7 <> 'known'
                            OR EXISTS (SELECT 1 FROM face_identities WHERE id = $8)
                          THEN $7 ELSE 'cant_tell' END,
                     (SELECT id FROM face_identities WHERE id = $8), $9,
                     $10, $11, $12, $13)
             ON CONFLICT (id) DO UPDATE
             SET label = excluded.label, identity_id = excluded.identity_id
             WHERE face_sightings.label = 'cant_tell'",
            )
            .bind(row.id.to_string())
            .bind(row.camera_id.to_string())
            .bind(row.recording_id.map(|id| id.to_string()))
            .bind(row.segment_id.map(|id| id.to_string()))
            .bind(row.review_item_id.map(|id| id.to_string()))
            .bind(SqlTimestamp(row.occurred_at))
            .bind(row.label.as_str())
            .bind(row.identity_id.map(|id| id.to_string()))
            .bind(row.confidence)
            .bind(row.bbox[0])
            .bind(row.bbox[1])
            .bind(row.bbox[2])
            .bind(row.bbox[3])
            .execute(&mut *tx)
            .await?;
            if let Some(item) = row.review_item_id {
                sqlx::query(
                    "INSERT INTO face_sighting_items (review_item_id, sighting_id)
                     VALUES ($1, $2) ON CONFLICT DO NOTHING",
                )
                .bind(item.to_string())
                .bind(row.id.to_string())
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip(self, filter))]
    async fn list(
        &self,
        filter: &FaceSightingFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<FaceSightingWithIdentity>, DbError> {
        on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(
                "SELECT s.id, camera_id, recording_id, segment_id, review_item_id, occurred_at,
                        label, identity_id, confidence,
                        bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax, i.name AS identity_name
                 FROM face_sightings s
                 LEFT JOIN face_identities i ON i.id = s.identity_id
                 WHERE 1=1",
            );
            push_filter(&mut q, filter);
            q.push(" ORDER BY occurred_at DESC, s.id DESC LIMIT ")
                .push_bind(i64::from(limit));
            q.push(" OFFSET ").push_bind(i64::from(offset));
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_sighting)
                .collect()
        })
    }
}

fn push_filter<DB>(q: &mut QueryBuilder<DB>, filter: &FaceSightingFilter)
where
    DB: Database,
    String: for<'t> Encode<'t, DB> + Type<DB>,
    SqlTimestamp: for<'t> Encode<'t, DB> + Type<DB>,
{
    if let Some(camera) = filter.camera_id {
        q.push(" AND camera_id = ").push_bind(camera.to_string());
    }
    if let Some(cameras) = &filter.cameras {
        super::push_camera_set(q, cameras);
    }
    if let Some(label) = filter.label {
        q.push(" AND label = ").push_bind(label.as_str().to_owned());
    }
    if let Some(item) = filter.review_item_id {
        q.push(" AND s.id IN (SELECT sighting_id FROM face_sighting_items WHERE review_item_id = ")
            .push_bind(item.to_string())
            .push(")");
    }
    if let Some(since) = filter.since {
        q.push(" AND occurred_at >= ")
            .push_bind(SqlTimestamp(since));
    }
    if let Some(until) = filter.until {
        q.push(" AND occurred_at < ").push_bind(SqlTimestamp(until));
    }
}

fn invalid(what: &str, e: impl std::fmt::Display) -> DbError {
    DbError::InvalidRow {
        entity: E,
        source: format!("invalid {what}: {e}").into(),
    }
}

fn row_to_sighting(row: &impl DbRow) -> Result<FaceSightingWithIdentity, DbError> {
    let id = |column: &str| -> Result<Uuid, DbError> {
        Uuid::parse_str(&row.column::<String>(column)?).map_err(|e| invalid(column, e))
    };
    let optional = |column: &str| -> Result<Option<Uuid>, DbError> {
        row.column::<Option<String>>(column)?
            .map(|s| Uuid::parse_str(&s).map_err(|e| invalid(column, e)))
            .transpose()
    };
    let label: String = row.column("label")?;
    Ok(FaceSightingWithIdentity {
        sighting: FaceSightingRow {
            id: FaceSightingId::from_uuid(id("id")?),
            camera_id: CameraId::from_uuid(id("camera_id")?),
            recording_id: optional("recording_id")?.map(RecordingId::from_uuid),
            segment_id: optional("segment_id")?.map(SegmentId::from_uuid),
            review_item_id: optional("review_item_id")?.map(ReviewItemId::from_uuid),
            occurred_at: row.column::<SqlTimestamp>("occurred_at")?.0,
            label: FaceLabel::parse(&label).ok_or_else(|| invalid("label", &label))?,
            identity_id: optional("identity_id")?.map(FaceIdentityId::from_uuid),
            confidence: row.column("confidence")?,
            bbox: [
                row.column("bbox_xmin")?,
                row.column("bbox_ymin")?,
                row.column("bbox_xmax")?,
                row.column("bbox_ymax")?,
            ],
        },
        identity_name: row.column("identity_name")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::FaceIdentity;
    use jiff::SignedDuration;

    use super::*;
    use crate::repositories::{FaceRepo, SqlxFaceRepo};
    use crate::testing::contract_tests;

    contract_tests!(
        a_label_settles_once_in_any_order,
        a_sighting_is_found_by_every_review_item_it_was_recorded_in,
        list_filters_and_orders_newest_first,
        deleting_a_person_leaves_their_sightings_unnamed,
    );

    fn sighting(label: FaceLabel, identity_id: Option<FaceIdentityId>) -> FaceSightingRow {
        FaceSightingRow {
            id: FaceSightingId::new(),
            camera_id: CameraId::new(),
            recording_id: Some(RecordingId::new()),
            segment_id: Some(SegmentId::new()),
            review_item_id: Some(ReviewItemId::new()),
            occurred_at: Timestamp::from_second(1_800_000_000).unwrap(),
            label,
            identity_id,
            confidence: 0.75,
            bbox: [1.0, 2.0, 3.0, 4.0],
        }
    }

    async fn person(pool: &Pool, name: &str) -> FaceIdentityId {
        let id = FaceIdentityId::new();
        let now = Timestamp::now();
        SqlxFaceRepo::new(pool.clone())
            .create_identity(&FaceIdentity {
                id,
                name: name.into(),
                description: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        id
    }

    async fn all(repo: &SqlxFaceSightingRepo) -> Vec<FaceSightingWithIdentity> {
        repo.list(&FaceSightingFilter::default(), 50, 0)
            .await
            .unwrap()
    }

    /// The first write and the settled one may swap places, as they do when
    /// one of them waits out a database outage.
    async fn a_label_settles_once_in_any_order(pool: Pool) {
        let alice = person(&pool, "Alice").await;
        let repo = SqlxFaceSightingRepo::new(pool);
        let first = sighting(FaceLabel::CantTell, None);
        let settled = FaceSightingRow {
            label: FaceLabel::Known,
            identity_id: Some(alice),
            ..first.clone()
        };
        for row in [&first, &settled, &first] {
            repo.record(row).await.unwrap();
        }
        assert_eq!(
            all(&repo).await,
            [FaceSightingWithIdentity {
                sighting: settled,
                identity_name: Some("Alice".into()),
            }]
        );
    }

    /// Somebody who stays in view is recorded again in each item that opens,
    /// and is still one sighting, of the item they were first seen in.
    async fn a_sighting_is_found_by_every_review_item_it_was_recorded_in(pool: Pool) {
        let repo = SqlxFaceSightingRepo::new(pool);
        let first = sighting(FaceLabel::Unknown, None);
        let later = FaceSightingRow {
            review_item_id: Some(ReviewItemId::new()),
            ..first.clone()
        };
        for row in [&first, &later, &later] {
            repo.record(row).await.unwrap();
        }
        assert_eq!(all(&repo).await.len(), 1);
        for (item, found) in [
            (first.review_item_id, vec![first.clone()]),
            (later.review_item_id, vec![first.clone()]),
            (Some(ReviewItemId::new()), vec![]),
        ] {
            let filter = FaceSightingFilter {
                review_item_id: item,
                ..FaceSightingFilter::default()
            };
            let got = repo.list(&filter, 50, 0).await.unwrap();
            let got: Vec<_> = got.into_iter().map(|s| s.sighting).collect();
            assert_eq!(got, found);
        }
    }

    async fn list_filters_and_orders_newest_first(pool: Pool) {
        let repo = SqlxFaceSightingRepo::new(pool);
        let old = sighting(FaceLabel::Unknown, None);
        let new = FaceSightingRow {
            occurred_at: old.occurred_at + SignedDuration::from_secs(1),
            ..sighting(FaceLabel::CantTell, None)
        };
        repo.record(&old).await.unwrap();
        repo.record(&new).await.unwrap();
        let none = FaceSightingFilter::default;
        for (filter, expected) in [
            (none(), vec![new.id, old.id]),
            (
                FaceSightingFilter {
                    camera_id: Some(old.camera_id),
                    ..none()
                },
                vec![old.id],
            ),
            (
                FaceSightingFilter {
                    label: Some(FaceLabel::CantTell),
                    ..none()
                },
                vec![new.id],
            ),
            (
                FaceSightingFilter {
                    review_item_id: old.review_item_id,
                    ..none()
                },
                vec![old.id],
            ),
            (
                FaceSightingFilter {
                    since: Some(new.occurred_at),
                    ..none()
                },
                vec![new.id],
            ),
            (
                FaceSightingFilter {
                    until: Some(new.occurred_at),
                    ..none()
                },
                vec![old.id],
            ),
            (
                FaceSightingFilter {
                    cameras: Some(vec![new.camera_id]),
                    ..none()
                },
                vec![new.id],
            ),
            (
                FaceSightingFilter {
                    cameras: Some(Vec::new()),
                    ..none()
                },
                vec![],
            ),
        ] {
            let got: Vec<_> = repo
                .list(&filter, 50, 0)
                .await
                .unwrap()
                .into_iter()
                .map(|s| s.sighting.id)
                .collect();
            assert_eq!(got, expected, "{filter:?}");
        }
        let second = repo.list(&none(), 1, 1).await.unwrap();
        assert_eq!(second.first().map(|s| s.sighting.id), Some(old.id));
    }

    /// That a face was seen stays on record; whose it was does not. A late
    /// write naming them cannot bring them back.
    async fn deleting_a_person_leaves_their_sightings_unnamed(pool: Pool) {
        let alice = person(&pool, "Alice").await;
        let bob = person(&pool, "Bob").await;
        let faces = SqlxFaceRepo::new(pool.clone());
        let repo = SqlxFaceSightingRepo::new(pool);
        let of_alice = sighting(FaceLabel::Known, Some(alice));
        let of_bob = sighting(FaceLabel::Known, Some(bob));
        repo.record(&of_alice).await.unwrap();
        repo.record(&of_bob).await.unwrap();

        faces.delete_identity(alice).await.unwrap();
        repo.record(&of_alice).await.unwrap();

        let rows = all(&repo).await;
        assert_eq!(rows.len(), 2);
        for row in rows {
            let expected = if row.sighting.id == of_bob.id {
                (FaceLabel::Known, Some(bob), Some("Bob".to_owned()))
            } else {
                (FaceLabel::CantTell, None, None)
            };
            let s = row.sighting;
            assert_eq!((s.label, s.identity_id, row.identity_name), expected);
        }
    }
}
