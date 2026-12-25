//! Review items (adr/0038): one camera's tracked objects grouped into one
//! event, and a reviewer's acknowledge, bookmark and false-positive marks.

mod filter;
mod rows;

use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use falcon_core::{CameraId, ReviewItemId, ReviewItemRow, ReviewSeverity, UserId};
use jiff::Timestamp;
use jiff::civil::Date;
use sqlx::QueryBuilder;
use tracing::instrument;
use uuid::Uuid;

pub use self::filter::ReviewFilter;
pub(super) use self::filter::push_any_of;
use self::filter::{day_sql, push_filter, viewer_text};
use self::rows::{parse_uuid, row_to_day_count, row_to_item, row_to_reviewed};
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::repositories::camera_lease::on_clock;
use crate::row::DbRow;
use crate::time::SqlTimestamp;

/// Where a page of [`ReviewRepo::search`] ended: its last item's place in
/// the order, neither part of which ever changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewCursor {
    pub started_at: Timestamp,
    pub id: ReviewItemId,
}

/// A review item as one user sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewedItem {
    pub item: ReviewItemRow,
    /// When [`ReviewFilter::viewer`] marked it reviewed.
    pub reviewed_at: Option<Timestamp>,
}

/// How many review items started on one day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewDay {
    pub day: Date,
    pub alerts: u64,
    pub detections: u64,
}

/// A reviewer's mark on a review item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewMark {
    Acknowledged,
    Bookmarked,
    FalsePositive,
}

impl ReviewMark {
    fn column(self) -> &'static str {
        match self {
            Self::Acknowledged => "acknowledged_at",
            Self::Bookmarked => "bookmarked_at",
            Self::FalsePositive => "false_positive_at",
        }
    }

    fn update(self) -> &'static str {
        match self {
            Self::Acknowledged => "UPDATE review_items SET acknowledged_at = $1 WHERE id = $2",
            Self::Bookmarked => "UPDATE review_items SET bookmarked_at = $1 WHERE id = $2",
            Self::FalsePositive => "UPDATE review_items SET false_positive_at = $1 WHERE id = $2",
        }
    }
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait ReviewRepo: Send + Sync + 'static {
    /// Insert the item, or replace the columns analysis owns (severity,
    /// end, labels and their scores, zones) of an existing one; the marks
    /// are never touched.
    async fn upsert(&self, item: &ReviewItemRow) -> Result<(), DbError>;
    /// Close every open item, of `camera_id` alone when given, except
    /// `keep`: items whose closing write was lost. Each ends at its last
    /// reported detection, or where it started when it has none. Returns
    /// how many closed.
    async fn close_open(
        &self,
        camera_id: Option<CameraId>,
        keep: Option<ReviewItemId>,
    ) -> Result<u64, DbError>;
    /// [`Self::close_open`] for every camera no replica holds a lease on
    /// (adr/0075): another replica may be adding to the items of the rest.
    /// Without leases, as on SQLite, that is every camera.
    async fn close_unowned(&self) -> Result<u64, DbError>;
    async fn get(&self, id: ReviewItemId) -> Result<Option<ReviewItemRow>, DbError>;
    /// Newest first.
    async fn list(
        &self,
        filter: &ReviewFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<ReviewItemRow>, DbError>;
    /// The items `filter` passes that come after `after`, newest first
    /// (`started_at`, then `id`), each with whether the filter's viewer
    /// reviewed it (adr/0069).
    async fn search(
        &self,
        filter: &ReviewFilter,
        after: Option<ReviewCursor>,
        limit: u32,
    ) -> Result<Vec<ReviewedItem>, DbError>;
    /// The items `filter` passes counted by the day they started on, at
    /// this offset from UTC, newest day first. A day without any is absent.
    async fn summary(
        &self,
        filter: &ReviewFilter,
        utc_offset_minutes: i32,
    ) -> Result<Vec<ReviewDay>, DbError>;
    /// Set (`Some`) or clear (`None`) one user's own reviewed mark. A
    /// missing user or item is `NotFound` when setting it.
    async fn set_reviewed(
        &self,
        user: UserId,
        id: ReviewItemId,
        at: Option<Timestamp>,
    ) -> Result<(), DbError>;
    /// Set (`Some`) or clear (`None`) one mark. A missing item is
    /// `NotFound`.
    async fn set_mark(
        &self,
        id: ReviewItemId,
        mark: ReviewMark,
        at: Option<Timestamp>,
    ) -> Result<(), DbError>;
    /// Whether an item of the camera not marked false positive overlaps
    /// `[from, to]`, an open item reaching to now: what makes footage
    /// event footage for retention (adr/0044).
    async fn overlaps(
        &self,
        camera_id: CameraId,
        from: Timestamp,
        to: Timestamp,
    ) -> Result<bool, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxReviewRepo {
    pool: Pool,
}

impl SqlxReviewRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

fn to_json(values: &[String]) -> Result<String, DbError> {
    serde_json::to_string(values).map_err(|e| DbError::InvalidRow {
        entity: "review_item",
        source: format!("unserializable list: {e}").into(),
    })
}

impl SqlxReviewRepo {
    /// Fill in each item's label scores, which are rows of their own.
    async fn with_scores(
        &self,
        mut items: Vec<ReviewItemRow>,
    ) -> Result<Vec<ReviewItemRow>, DbError> {
        if items.is_empty() {
            return Ok(items);
        }
        let mut scores: HashMap<Uuid, BTreeMap<String, f32>> = HashMap::new();
        on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(
                "SELECT review_item_id, label, score FROM review_item_labels
                 WHERE score IS NOT NULL",
            );
            push_any_of(
                &mut q,
                "review_item_id",
                items.iter().map(|i| i.id.to_string()),
            );
            for row in q.build().fetch_all(p).await? {
                let id = parse_uuid("review_item_id", &row.column::<String>("review_item_id")?)?;
                scores
                    .entry(id)
                    .or_default()
                    .insert(row.column("label")?, row.column("score")?);
            }
        });
        for item in &mut items {
            item.label_scores = scores.remove(&item.id.as_uuid()).unwrap_or_default();
        }
        Ok(items)
    }
}

/// End open items at their last detection. A macro so queries stay
/// `&'static str` (`concat!`).
macro_rules! close_sql {
    () => {
        "UPDATE review_items SET ended_at = COALESCE(
           (SELECT MAX(d.occurred_at) FROM detection_events d
            WHERE d.review_item_id = review_items.id
              AND d.occurred_at > review_items.started_at),
           started_at)
         WHERE ended_at IS NULL"
    };
}

#[async_trait]
impl ReviewRepo for SqlxReviewRepo {
    #[instrument(skip(self, item), fields(review_item_id = %item.id))]
    async fn upsert(&self, item: &ReviewItemRow) -> Result<(), DbError> {
        let labels = to_json(&item.labels)?;
        let zones = to_json(&item.zones)?;
        let id = item.id.to_string();
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            sqlx::query(
                "INSERT INTO review_items
             (id, camera_id, severity, started_at, ended_at, labels_json, zones_json,
              recording_id, segment_id, acknowledged_at, bookmarked_at, false_positive_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT(id) DO UPDATE SET
               severity = excluded.severity,
               ended_at = excluded.ended_at,
               labels_json = excluded.labels_json,
               zones_json = excluded.zones_json",
            )
            .bind(&id)
            .bind(item.camera_id.to_string())
            .bind(item.severity.as_str())
            .bind(SqlTimestamp(item.started_at))
            .bind(item.ended_at.map(SqlTimestamp))
            .bind(labels)
            .bind(zones)
            .bind(item.recording_id.map(|id| id.to_string()))
            .bind(item.segment_id.map(|id| id.to_string()))
            .bind(item.acknowledged_at.map(SqlTimestamp))
            .bind(item.bookmarked_at.map(SqlTimestamp))
            .bind(item.false_positive_at.map(SqlTimestamp))
            .execute(&mut *tx)
            .await?;
            // What search filters by (adr/0069), replaced as a whole.
            for clear in [
                "DELETE FROM review_item_labels WHERE review_item_id = $1",
                "DELETE FROM review_item_zones WHERE review_item_id = $1",
            ] {
                sqlx::query(clear).bind(&id).execute(&mut *tx).await?;
            }
            for label in &item.labels {
                sqlx::query(
                    "INSERT INTO review_item_labels (review_item_id, label, score)
                     VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                )
                .bind(&id)
                .bind(label)
                .bind(item.label_scores.get(label).copied())
                .execute(&mut *tx)
                .await?;
            }
            for zone in &item.zones {
                sqlx::query(
                    "INSERT INTO review_item_zones (review_item_id, zone)
                     VALUES ($1, $2) ON CONFLICT DO NOTHING",
                )
                .bind(&id)
                .bind(zone)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
        });

        Ok(())
    }

    #[instrument(skip(self))]
    async fn close_open(
        &self,
        camera_id: Option<CameraId>,
        keep: Option<ReviewItemId>,
    ) -> Result<u64, DbError> {
        // Fixed-width timestamps (crate::time) make MAX the latest instant.
        // Only detections after the start count, so the end never precedes
        // it; neither backend has a two-argument maximum the other accepts.
        Ok(on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(close_sql!());
            if let Some(cid) = camera_id {
                q.push(" AND camera_id = ").push_bind(cid.to_string());
            }
            if let Some(keep) = keep {
                q.push(" AND id != ").push_bind(keep.to_string());
            }
            q.build().execute(p).await?.rows_affected()
        }))
    }

    #[instrument(skip(self))]
    async fn close_unowned(&self) -> Result<u64, DbError> {
        Ok(on_clock!(self.pool, |p| sqlx::query(concat!(
            close_sql!(),
            " AND NOT EXISTS (SELECT 1 FROM camera_leases l
                 WHERE l.camera_id = review_items.camera_id AND l.expires_at > ",
            now!(),
            ")"
        ))
        .execute(p)
        .await?
        .rows_affected()))
    }

    #[instrument(skip(self), fields(camera_id = %camera_id))]
    async fn overlaps(
        &self,
        camera_id: CameraId,
        from: Timestamp,
        to: Timestamp,
    ) -> Result<bool, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query(
            "SELECT id FROM review_items
             WHERE camera_id = $1 AND false_positive_at IS NULL
               AND started_at <= $2 AND (ended_at IS NULL OR ended_at >= $3)
             LIMIT 1",
        )
        .bind(camera_id.to_string())
        .bind(SqlTimestamp(to))
        .bind(SqlTimestamp(from))
        .fetch_optional(p)
        .await?
        .is_some()))
    }

    #[instrument(skip(self), fields(review_item_id = %id))]
    async fn get(&self, id: ReviewItemId) -> Result<Option<ReviewItemRow>, DbError> {
        let found = on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, camera_id, severity, started_at, ended_at, labels_json, zones_json,
                    recording_id, segment_id, acknowledged_at, bookmarked_at, false_positive_at
             FROM review_items WHERE id = $1",
        )
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_item)
        .transpose())?;
        Ok(self.with_scores(found.into_iter().collect()).await?.pop())
    }

    #[instrument(skip(self, filter))]
    async fn list(
        &self,
        filter: &ReviewFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<ReviewItemRow>, DbError> {
        let items = on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(
                "SELECT id, camera_id, severity, started_at, ended_at, labels_json, zones_json,
                        recording_id, segment_id, acknowledged_at, bookmarked_at, false_positive_at
                 FROM review_items WHERE 1=1",
            );
            push_filter(&mut q, filter);
            q.push(" ORDER BY started_at DESC, id DESC LIMIT ")
                .push_bind(i64::from(limit));
            q.push(" OFFSET ").push_bind(i64::from(offset));
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_item)
                .collect::<Result<Vec<_>, _>>()
        })?;
        self.with_scores(items).await
    }

    #[instrument(skip(self, filter))]
    async fn search(
        &self,
        filter: &ReviewFilter,
        after: Option<ReviewCursor>,
        limit: u32,
    ) -> Result<Vec<ReviewedItem>, DbError> {
        let found = on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new(
                "SELECT id, camera_id, severity, started_at, ended_at, labels_json, zones_json,
                        recording_id, segment_id, acknowledged_at, bookmarked_at, false_positive_at,
                        (SELECT reviewed_at FROM user_reviews
                         WHERE review_item_id = review_items.id AND user_id = ",
            );
            q.push_bind(viewer_text(filter.viewer))
                .push(") AS reviewed_at FROM review_items WHERE 1=1");
            push_filter(&mut q, filter);
            if let Some(after) = after {
                q.push(" AND (started_at, id) < (")
                    .push_bind(SqlTimestamp(after.started_at))
                    .push(", ")
                    .push_bind(after.id.to_string())
                    .push(")");
            }
            q.push(" ORDER BY started_at DESC, id DESC LIMIT ")
                .push_bind(i64::from(limit));
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_reviewed)
                .collect::<Result<Vec<_>, _>>()
        })?;
        let (items, reviewed): (Vec<_>, Vec<_>) =
            found.into_iter().map(|r| (r.item, r.reviewed_at)).unzip();
        Ok(self
            .with_scores(items)
            .await?
            .into_iter()
            .zip(reviewed)
            .map(|(item, reviewed_at)| ReviewedItem { item, reviewed_at })
            .collect())
    }

    #[instrument(skip(self, filter))]
    async fn summary(
        &self,
        filter: &ReviewFilter,
        utc_offset_minutes: i32,
    ) -> Result<Vec<ReviewDay>, DbError> {
        let day = day_sql(self.pool.backend(), utc_offset_minutes);
        let rows = on_pool!(self.pool, |p| {
            let mut q = QueryBuilder::new("SELECT ");
            q.push(day)
                .push(" AS on_day, severity, COUNT(*) AS items FROM review_items WHERE 1=1");
            push_filter(&mut q, filter);
            q.push(" GROUP BY on_day, severity ORDER BY on_day DESC");
            q.build()
                .fetch_all(p)
                .await?
                .iter()
                .map(row_to_day_count)
                .collect::<Result<Vec<_>, _>>()
        })?;
        let mut days: Vec<ReviewDay> = Vec::new();
        for (day, severity, items) in rows {
            if days.last().is_none_or(|d| d.day != day) {
                days.push(ReviewDay {
                    day,
                    alerts: 0,
                    detections: 0,
                });
            }
            if let Some(last) = days.last_mut() {
                match severity {
                    ReviewSeverity::Alert => last.alerts = items,
                    ReviewSeverity::Detection => last.detections = items,
                }
            }
        }
        Ok(days)
    }

    #[instrument(skip(self), fields(user_id = %user, review_item_id = %id, set = at.is_some()))]
    async fn set_reviewed(
        &self,
        user: UserId,
        id: ReviewItemId,
        at: Option<Timestamp>,
    ) -> Result<(), DbError> {
        on_pool!(self.pool, |p| match at {
            Some(at) => sqlx::query(
                "INSERT INTO user_reviews (user_id, review_item_id, reviewed_at)
                 VALUES ($1, $2, $3)
                 ON CONFLICT(user_id, review_item_id) DO UPDATE SET
                   reviewed_at = excluded.reviewed_at",
            )
            .bind(user.to_string())
            .bind(id.to_string())
            .bind(SqlTimestamp(at))
            .execute(p)
            .await
            .map(|_| ()),
            None =>
                sqlx::query("DELETE FROM user_reviews WHERE user_id = $1 AND review_item_id = $2",)
                    .bind(user.to_string())
                    .bind(id.to_string())
                    .execute(p)
                    .await
                    .map(|_| ()),
        })
        .map_err(|e| match &e {
            sqlx::Error::Database(db) if db.is_foreign_key_violation() => DbError::NotFound {
                entity: "user or review_item",
                id: format!("{user}, {id}"),
            },
            _ => DbError::Sqlx(e),
        })
    }

    #[instrument(skip(self), fields(review_item_id = %id, mark = ?mark, set = at.is_some()))]
    async fn set_mark(
        &self,
        id: ReviewItemId,
        mark: ReviewMark,
        at: Option<Timestamp>,
    ) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(mark.update())
            .bind(at.map(SqlTimestamp))
            .bind(id.to_string())
            .execute(p)
            .await?
            .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "review_item",
                id: id.to_string(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
