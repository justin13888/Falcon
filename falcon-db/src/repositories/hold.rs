//! Retention holds (adr/0064, migration 0021): footage no deletion path
//! takes while a hold on it is active.
//!
//! What a hold pins is decided by one predicate, [`held_chunk`], that every
//! chunk query retention deletes from shares ([`super::chunk`]).

use async_trait::async_trait;
use falcon_core::{CameraId, ClipRange, ExportId, HoldId, ReviewItemId};
use jiff::Timestamp;
use sqlx::QueryBuilder;
use tracing::instrument;

use super::alert_row::{id, opt_id, opt_ts, ts};
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

const E: &str = "hold";

/// Whether an active hold pins the row in scope as `$row`, which has a
/// `camera_id`, `started_at` and `ended_at`, as SQL; `$now` is the
/// placeholder bound to the current time. A hold pins every row of its
/// camera its span touches: the review item's as it stands now, an open one
/// having no end yet, or the range given. A macro so queries stay
/// `&'static str`.
macro_rules! held {
    ($row:literal, $now:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM retention_holds h \
             LEFT JOIN review_items r ON r.id = h.review_item_id \
             WHERE h.camera_id = ",
            $row,
            ".camera_id AND (h.expires_at IS NULL OR h.expires_at > ",
            $now,
            ") AND ((h.started_at <= ",
            $row,
            ".ended_at AND h.ended_at >= ",
            $row,
            ".started_at) OR (r.started_at <= ",
            $row,
            ".ended_at AND (r.ended_at IS NULL OR r.ended_at >= ",
            $row,
            ".started_at))))"
        )
    };
}
pub(crate) use held;

/// [`held`] of the row of `chunks` in scope.
macro_rules! held_chunk {
    ($now:literal) => {
        $crate::repositories::hold::held!("chunks", $now)
    };
}
pub(crate) use held_chunk;

/// Footage somebody asked to keep, until they release it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub id: HoldId,
    pub camera_id: CameraId,
    /// The review item held; `None` for a hold on a range.
    pub review_item_id: Option<ReviewItemId>,
    /// Start of the held span. A review item's span is always read from the
    /// item, so [`HoldRepo::create`] ignores it, and `to`, for one.
    pub from: Timestamp,
    /// End of the held span; `None` while the held item is still open.
    pub to: Option<Timestamp>,
    /// Who created it, as an audit actor (`user:<id>`).
    pub created_by: String,
    pub created_at: Timestamp,
}

/// Which holds to list; an empty filter lists all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HoldFilter {
    pub camera_id: Option<CameraId>,
    pub review_item_id: Option<ReviewItemId>,
    /// Only these cameras' holds, the caller's grants; `None` is every
    /// camera.
    pub cameras: Option<Vec<CameraId>>,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait HoldRepo: Send + Sync + 'static {
    /// Store a hold on a review item, or on the range `from..=to`. An
    /// unknown camera is `NotFound("camera")`.
    async fn create(&self, hold: &Hold) -> Result<(), DbError>;
    /// One hold somebody created; an export's is not found here.
    async fn get(&self, id: HoldId) -> Result<Option<Hold>, DbError>;
    /// The holds people created, newest first; never an export's.
    async fn list(
        &self,
        filter: &HoldFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Hold>, DbError>;
    /// Release a hold somebody created. A missing one, or an export's, is
    /// `NotFound`.
    async fn delete(&self, id: HoldId) -> Result<(), DbError>;
    /// Hold `range` for export job `export` until `expires_at`, and drop
    /// the leases already past theirs. An unknown camera is
    /// `NotFound("camera")`.
    async fn hold_export(
        &self,
        export: ExportId,
        range: ClipRange,
        owner: &str,
        expires_at: Timestamp,
    ) -> Result<(), DbError>;
    /// Move the end of these exports' leases to `expires_at`. One already
    /// released stays so.
    async fn renew_exports(
        &self,
        exports: &[ExportId],
        expires_at: Timestamp,
    ) -> Result<(), DbError>;
    /// Release an export's hold, if it has one.
    async fn release_export(&self, export: ExportId) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxHoldRepo {
    pool: Pool,
}

impl SqlxHoldRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// An insert's failure: a foreign key violation is the camera, since the
/// review item, when there is one, names its own.
fn insert_error(hold: HoldId, camera: CameraId, e: sqlx::Error) -> DbError {
    match &e {
        sqlx::Error::Database(db) if db.is_foreign_key_violation() => DbError::NotFound {
            entity: "camera",
            id: camera.to_string(),
        },
        _ => DbError::from_sqlx(E, hold.to_string(), e),
    }
}

/// Holds people created, each with its span; filters are appended.
const SELECT: &str = "SELECT h.id, h.camera_id, h.review_item_id, \
     COALESCE(h.started_at, r.item_start) AS span_start, \
     COALESCE(h.ended_at, r.item_end) AS span_end, h.created_by, h.created_at \
     FROM retention_holds h LEFT JOIN \
     (SELECT id AS item_id, started_at AS item_start, ended_at AS item_end FROM review_items) r \
     ON r.item_id = h.review_item_id \
     WHERE h.export_id IS NULL";

#[async_trait]
impl HoldRepo for SqlxHoldRepo {
    #[instrument(skip(self, hold), fields(hold_id = %hold.id, camera_id = %hold.camera_id))]
    async fn create(&self, hold: &Hold) -> Result<(), DbError> {
        let range = hold.review_item_id.is_none();
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO retention_holds
             (id, camera_id, review_item_id, started_at, ended_at, created_by, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(hold.id.to_string())
        .bind(hold.camera_id.to_string())
        .bind(hold.review_item_id.map(|id| id.to_string()))
        .bind(range.then_some(SqlTimestamp(hold.from)))
        .bind(hold.to.filter(|_| range).map(SqlTimestamp))
        .bind(&hold.created_by)
        .bind(SqlTimestamp(hold.created_at))
        .execute(p)
        .await
        .map_err(|e| insert_error(hold.id, hold.camera_id, e))?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self), fields(hold_id = %id))]
    async fn get(&self, id: HoldId) -> Result<Option<Hold>, DbError> {
        on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(SELECT);
            q.push(" AND h.id = ").push_bind(id.to_string());
            q.build()
                .fetch_optional(p)
                .await?
                .as_ref()
                .map(row_to_hold)
                .transpose()
        })
    }

    #[instrument(skip(self, filter))]
    async fn list(
        &self,
        filter: &HoldFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Hold>, DbError> {
        on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(SELECT);
            if let Some(camera) = filter.camera_id {
                q.push(" AND h.camera_id = ").push_bind(camera.to_string());
            }
            if let Some(item) = filter.review_item_id {
                q.push(" AND h.review_item_id = ")
                    .push_bind(item.to_string());
            }
            if let Some(cameras) = &filter.cameras {
                super::push_camera_set(&mut q, cameras);
            }
            q.push(" ORDER BY h.created_at DESC, h.id DESC LIMIT ")
                .push_bind(i64::from(limit));
            q.push(" OFFSET ").push_bind(i64::from(offset));
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_hold)
                .collect()
        })
    }

    #[instrument(skip(self), fields(hold_id = %id))]
    async fn delete(&self, id: HoldId) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM retention_holds WHERE id = $1 AND export_id IS NULL"
        )
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: E,
                id: id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self, range), fields(export_id = %export, camera_id = %range.camera_id))]
    async fn hold_export(
        &self,
        export: ExportId,
        range: ClipRange,
        owner: &str,
        expires_at: Timestamp,
    ) -> Result<(), DbError> {
        let id = HoldId::new();
        let now = Timestamp::now();
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            sqlx::query("DELETE FROM retention_holds WHERE expires_at <= $1")
                .bind(SqlTimestamp(now))
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO retention_holds
                 (id, camera_id, started_at, ended_at, export_id, expires_at, created_by,
                  created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            )
            .bind(id.to_string())
            .bind(range.camera_id.to_string())
            .bind(SqlTimestamp(range.from))
            .bind(SqlTimestamp(range.to))
            .bind(export.to_string())
            .bind(SqlTimestamp(expires_at))
            .bind(owner)
            .bind(SqlTimestamp(now))
            .execute(&mut *tx)
            .await
            .map_err(|e| insert_error(id, range.camera_id, e))?;
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip(self, exports), fields(exports = exports.len()))]
    async fn renew_exports(
        &self,
        exports: &[ExportId],
        expires_at: Timestamp,
    ) -> Result<(), DbError> {
        if exports.is_empty() {
            return Ok(());
        }
        on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new("UPDATE retention_holds SET expires_at = ");
            q.push_bind(SqlTimestamp(expires_at));
            q.push(" WHERE export_id IN (");
            let mut list = q.separated(", ");
            for export in exports {
                list.push_bind(export.to_string());
            }
            q.push(")");
            q.build().execute(p).await?.rows_affected()
        });
        Ok(())
    }

    #[instrument(skip(self), fields(export_id = %export))]
    async fn release_export(&self, export: ExportId) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM retention_holds WHERE export_id = $1"
        )
        .bind(export.to_string())
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }
}

fn row_to_hold(row: &impl DbRow) -> Result<Hold, DbError> {
    Ok(Hold {
        id: id(E, row, "id")?,
        camera_id: id(E, row, "camera_id")?,
        review_item_id: opt_id(E, row, "review_item_id")?,
        from: ts(row, "span_start")?,
        to: opt_ts(row, "span_end")?,
        created_by: row.column("created_by")?,
        created_at: ts(row, "created_at")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use assert_matches::assert_matches;
    use falcon_core::{ReviewItemRow, ReviewSeverity};
    use jiff::SignedDuration;

    use super::*;
    use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
    use crate::repositories::camera_group::tests::camera;
    use crate::repositories::review::{ReviewRepo, SqlxReviewRepo};
    use crate::testing::contract_tests;

    contract_tests!(
        create_get_list_and_delete_round_trip,
        a_review_items_hold_follows_the_item,
        an_unknown_camera_is_not_found,
        an_exports_hold_is_not_a_persons,
        a_new_export_drops_expired_leases,
        a_held_camera_cannot_be_deleted,
    );

    fn at(minute: i64) -> Timestamp {
        "2026-12-07T12:00:00Z".parse::<Timestamp>().unwrap() + SignedDuration::from_mins(minute)
    }

    fn range(camera_id: CameraId, from: i64, to: i64, created: i64) -> Hold {
        Hold {
            id: HoldId::new(),
            camera_id,
            review_item_id: None,
            from: at(from),
            to: Some(at(to)),
            created_by: "user:a".into(),
            created_at: at(created),
        }
    }

    fn clip(camera_id: CameraId) -> ClipRange {
        ClipRange {
            camera_id,
            from: at(0),
            to: at(5),
        }
    }

    async fn rows(pool: &Pool) -> i64 {
        async fn count(pool: &Pool) -> Result<i64, DbError> {
            Ok(on_pool!(pool, |p| sqlx::query_scalar(
                "SELECT COUNT(*) FROM retention_holds"
            )
            .fetch_one(p)
            .await?))
        }
        count(pool).await.unwrap()
    }

    async fn create_get_list_and_delete_round_trip(pool: Pool) {
        let (a, b) = (camera(&pool, "a").await, camera(&pool, "b").await);
        let repo = SqlxHoldRepo::new(pool);
        let older = range(a, 0, 5, 0);
        let newer = range(b, 1, 2, 1);
        for h in [&older, &newer] {
            repo.create(h).await.unwrap();
        }
        assert_eq!(repo.get(older.id).await.unwrap(), Some(older.clone()));
        assert_eq!(repo.get(HoldId::new()).await.unwrap(), None);

        let list = |filter: HoldFilter, limit, offset| {
            let repo = repo.clone();
            async move { repo.list(&filter, limit, offset).await.unwrap() }
        };
        let all = HoldFilter::default();
        assert_eq!(
            list(all.clone(), 10, 0).await,
            [newer.clone(), older.clone()],
            "newest first"
        );
        assert_eq!(list(all.clone(), 1, 1).await, std::slice::from_ref(&older));
        let of_a = HoldFilter {
            camera_id: Some(a),
            ..HoldFilter::default()
        };
        assert_eq!(list(of_a, 10, 0).await, std::slice::from_ref(&older));
        let granted = |cameras| HoldFilter {
            cameras: Some(cameras),
            ..HoldFilter::default()
        };
        assert_eq!(
            list(granted(vec![b]), 10, 0).await,
            std::slice::from_ref(&newer)
        );
        assert!(list(granted(vec![]), 10, 0).await.is_empty());

        repo.delete(older.id).await.unwrap();
        assert_eq!(list(all, 10, 0).await, [newer]);
        assert_matches!(
            repo.delete(older.id).await,
            Err(DbError::NotFound { entity: E, .. })
        );
    }

    /// The span is the item's own at each read, not a copy taken when it
    /// was held.
    async fn a_review_items_hold_follows_the_item(pool: Pool) {
        let a = camera(&pool, "a").await;
        let reviews = SqlxReviewRepo::new(pool.clone());
        let repo = SqlxHoldRepo::new(pool);
        let mut item = ReviewItemRow {
            id: ReviewItemId::new(),
            camera_id: a,
            severity: ReviewSeverity::Alert,
            started_at: at(3),
            ended_at: None,
            labels: Vec::new(),
            label_scores: std::collections::BTreeMap::new(),
            zones: Vec::new(),
            recording_id: None,
            segment_id: None,
            acknowledged_at: None,
            bookmarked_at: None,
            false_positive_at: None,
        };
        reviews.upsert(&item).await.unwrap();
        let hold = Hold {
            review_item_id: Some(item.id),
            ..range(a, 100, 101, 4)
        };
        repo.create(&hold).await.unwrap();
        repo.create(&range(a, 0, 1, 5)).await.unwrap();
        let read = repo.get(hold.id).await.unwrap().unwrap();
        assert_eq!((read.from, read.to), (at(3), None));

        item.ended_at = Some(at(9));
        reviews.upsert(&item).await.unwrap();
        let listed = repo
            .list(
                &HoldFilter {
                    review_item_id: Some(item.id),
                    ..HoldFilter::default()
                },
                10,
                0,
            )
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].from, listed[0].to), (at(3), Some(at(9))));
    }

    async fn an_unknown_camera_is_not_found(pool: Pool) {
        let repo = SqlxHoldRepo::new(pool.clone());
        let ghost = CameraId::new();
        assert_matches!(
            repo.create(&range(ghost, 0, 1, 0)).await,
            Err(DbError::NotFound {
                entity: "camera",
                ..
            })
        );
        assert_matches!(
            repo.hold_export(ExportId::new(), clip(ghost), "user:a", at(9))
                .await,
            Err(DbError::NotFound {
                entity: "camera",
                ..
            })
        );
        assert_eq!(rows(&pool).await, 0);
    }

    /// An export's hold is the queue's to release: nobody lists, reads or
    /// deletes it as their own.
    async fn an_exports_hold_is_not_a_persons(pool: Pool) {
        let a = camera(&pool, "a").await;
        let repo = SqlxHoldRepo::new(pool.clone());
        let export = ExportId::new();
        let later = Timestamp::now() + SignedDuration::from_mins(10);
        repo.hold_export(export, clip(a), "user:a", later)
            .await
            .unwrap();
        assert_eq!(rows(&pool).await, 1);
        assert!(
            repo.list(&HoldFilter::default(), 10, 0)
                .await
                .unwrap()
                .is_empty()
        );
        repo.release_export(ExportId::new()).await.unwrap();
        assert_eq!(rows(&pool).await, 1, "another export's release");
        repo.release_export(export).await.unwrap();
        assert_eq!(rows(&pool).await, 0);
        repo.renew_exports(&[export], later).await.unwrap();
        assert_eq!(rows(&pool).await, 0, "a renewal revives nothing");
    }

    async fn a_new_export_drops_expired_leases(pool: Pool) {
        let a = camera(&pool, "a").await;
        let repo = SqlxHoldRepo::new(pool.clone());
        let past = Timestamp::now() - SignedDuration::from_mins(1);
        let later = Timestamp::now() + SignedDuration::from_mins(10);
        repo.create(&range(a, 0, 1, 0)).await.unwrap();
        for expires in [past, later, later] {
            repo.hold_export(ExportId::new(), clip(a), "user:a", expires)
                .await
                .unwrap();
        }
        assert_eq!(rows(&pool).await, 3, "the hold and the two live leases");
    }

    /// Deleting a camera takes its footage by cascade, so a hold refuses it
    /// and nothing of the camera goes; a lapsed lease refuses nothing.
    async fn a_held_camera_cannot_be_deleted(pool: Pool) {
        let a = camera(&pool, "a").await;
        let cameras = SqlxCameraRepo::new(pool.clone());
        let repo = SqlxHoldRepo::new(pool);
        let hold = range(a, 0, 1, 0);
        repo.create(&hold).await.unwrap();
        assert_matches!(
            cameras.delete(a).await,
            Err(DbError::Held {
                entity: "camera",
                ..
            })
        );
        assert!(cameras.get(a).await.unwrap().is_some());

        repo.delete(hold.id).await.unwrap();
        let past = Timestamp::now() - SignedDuration::from_mins(1);
        repo.hold_export(ExportId::new(), clip(a), "user:a", past)
            .await
            .unwrap();
        cameras.delete(a).await.unwrap();
        assert!(cameras.get(a).await.unwrap().is_none());
    }
}
