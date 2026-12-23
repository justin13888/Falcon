//! Review items (adr/0038): one camera's tracked objects grouped into one
//! event, and a reviewer's acknowledge, bookmark and false-positive marks.

use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use falcon_core::{CameraId, RecordingId, ReviewItemId, ReviewItemRow, ReviewSeverity, SegmentId};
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

/// Which review items to list. Every field is optional; none lists all.
#[derive(Debug, Clone, Default)]
pub struct ReviewFilter {
    pub camera_id: Option<CameraId>,
    pub severity: Option<ReviewSeverity>,
    /// Only items that started at or after this instant.
    pub since: Option<Timestamp>,
    /// Only items that started before this instant.
    pub until: Option<Timestamp>,
    /// `Some(true)` only acknowledged items, `Some(false)` only the rest.
    pub acknowledged: Option<bool>,
    pub bookmarked: Option<bool>,
    pub false_positive: Option<bool>,
    /// Only these cameras' rows: the cameras a caller is granted
    /// (adr/0005). `None` is every camera; an empty set matches nothing.
    pub cameras: Option<Vec<CameraId>>,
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
    async fn get(&self, id: ReviewItemId) -> Result<Option<ReviewItemRow>, DbError>;
    /// Newest first.
    async fn list(
        &self,
        filter: &ReviewFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<ReviewItemRow>, DbError>;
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

/// Append ` AND column IN (...)` for `values`, which must not be empty.
fn push_any_of<DB>(
    q: &mut QueryBuilder<DB>,
    column: &'static str,
    values: impl IntoIterator<Item = String>,
) where
    DB: Database,
    String: for<'t> Encode<'t, DB> + Type<DB>,
{
    q.push(" AND ").push(column).push(" IN (");
    let mut list = q.separated(", ");
    for value in values {
        list.push_bind(value);
    }
    q.push(")");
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
            // What search filters by (adr/0068), replaced as a whole.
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
            let mut q = QueryBuilder::new(
                "UPDATE review_items SET ended_at = COALESCE(
                   (SELECT MAX(d.occurred_at) FROM detection_events d
                    WHERE d.review_item_id = review_items.id
                      AND d.occurred_at > review_items.started_at),
                   started_at)
                 WHERE ended_at IS NULL",
            );
            if let Some(cid) = camera_id {
                q.push(" AND camera_id = ").push_bind(cid.to_string());
            }
            if let Some(keep) = keep {
                q.push(" AND id != ").push_bind(keep.to_string());
            }
            q.build().execute(p).await?.rows_affected()
        }))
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

fn push_filter<DB>(q: &mut QueryBuilder<DB>, filter: &ReviewFilter)
where
    DB: Database,
    String: for<'t> Encode<'t, DB> + Type<DB>,
    SqlTimestamp: for<'t> Encode<'t, DB> + Type<DB>,
{
    if let Some(cid) = filter.camera_id {
        q.push(" AND camera_id = ").push_bind(cid.to_string());
    }
    if let Some(cameras) = &filter.cameras {
        super::push_camera_set(q, cameras);
    }
    if let Some(severity) = filter.severity {
        q.push(" AND severity = ")
            .push_bind(severity.as_str().to_owned());
    }
    if let Some(since) = filter.since {
        q.push(" AND started_at >= ").push_bind(SqlTimestamp(since));
    }
    if let Some(until) = filter.until {
        q.push(" AND started_at < ").push_bind(SqlTimestamp(until));
    }
    for (mark, wanted) in [
        (ReviewMark::Acknowledged, filter.acknowledged),
        (ReviewMark::Bookmarked, filter.bookmarked),
        (ReviewMark::FalsePositive, filter.false_positive),
    ] {
        if let Some(wanted) = wanted {
            q.push(" AND ").push(mark.column()).push(if wanted {
                " IS NOT NULL"
            } else {
                " IS NULL"
            });
        }
    }
}

fn invalid(what: &str, e: impl std::fmt::Display) -> DbError {
    DbError::InvalidRow {
        entity: "review_item",
        source: format!("invalid {what}: {e}").into(),
    }
}

fn parse_uuid(what: &str, s: &str) -> Result<Uuid, DbError> {
    Uuid::parse_str(s).map_err(|e| invalid(what, e))
}

fn row_to_item(row: &impl DbRow) -> Result<ReviewItemRow, DbError> {
    let severity: String = row.column("severity")?;
    let labels: String = row.column("labels_json")?;
    let zones: String = row.column("zones_json")?;
    let ts = |col: &str| -> Result<Option<Timestamp>, DbError> {
        Ok(row.column::<Option<SqlTimestamp>>(col)?.map(|t| t.0))
    };
    Ok(ReviewItemRow {
        id: ReviewItemId::from_uuid(parse_uuid("id", &row.column::<String>("id")?)?),
        camera_id: CameraId::from_uuid(parse_uuid(
            "camera_id",
            &row.column::<String>("camera_id")?,
        )?),
        severity: ReviewSeverity::parse(&severity).ok_or_else(|| invalid("severity", &severity))?,
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        ended_at: ts("ended_at")?,
        labels: serde_json::from_str(&labels).map_err(|e| invalid("labels_json", e))?,
        // Rows of their own: `SqlxReviewRepo::with_scores` fills them in.
        label_scores: BTreeMap::new(),
        zones: serde_json::from_str(&zones).map_err(|e| invalid("zones_json", e))?,
        recording_id: row
            .column::<Option<String>>("recording_id")?
            .map(|s| parse_uuid("recording_id", &s).map(RecordingId::from_uuid))
            .transpose()?,
        segment_id: row
            .column::<Option<String>>("segment_id")?
            .map(|s| parse_uuid("segment_id", &s).map(SegmentId::from_uuid))
            .transpose()?,
        acknowledged_at: ts("acknowledged_at")?,
        bookmarked_at: ts("bookmarked_at")?,
        false_positive_at: ts("false_positive_at")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use jiff::SignedDuration;

    use super::*;
    use crate::testing::contract_tests;

    contract_tests!(
        upsert_inserts_then_updates_what_analysis_owns,
        an_upsert_never_clears_a_mark,
        migrating_links_items_stored_before_search,
        close_open_ends_leftover_items_at_their_last_detection,
        marks_set_and_clear_independently,
        list_filters_and_orders_newest_first,
        overlaps_sees_open_and_closed_items_but_not_false_positives,
    );

    fn item(camera: CameraId, started_at: Timestamp, severity: ReviewSeverity) -> ReviewItemRow {
        ReviewItemRow {
            id: ReviewItemId::new(),
            camera_id: camera,
            severity,
            started_at,
            ended_at: None,
            labels: vec!["person".into()],
            label_scores: BTreeMap::new(),
            zones: Vec::new(),
            recording_id: Some(RecordingId::new()),
            segment_id: None,
            acknowledged_at: None,
            bookmarked_at: None,
            false_positive_at: None,
        }
    }

    /// Timestamps the database stores at its own precision.
    fn now() -> Timestamp {
        Timestamp::from_second(Timestamp::now().as_second()).unwrap()
    }

    /// Retention's event check (adr/0044): a closed item overlaps the
    /// ranges it touches, an open one every range after its start, and an
    /// item marked false positive none.
    async fn overlaps_sees_open_and_closed_items_but_not_false_positives(pool: Pool) {
        let repo = SqlxReviewRepo::new(pool);
        let cam = CameraId::new();
        let t0 = now() - SignedDuration::from_hours(2);
        let min = |m: i64| t0 + SignedDuration::from_mins(m);
        let closed = ReviewItemRow {
            ended_at: Some(min(10)),
            ..item(cam, min(5), ReviewSeverity::Alert)
        };
        repo.upsert(&closed).await.unwrap();
        assert!(
            repo.overlaps(cam, min(0), min(5)).await.unwrap(),
            "touching its start"
        );
        assert!(
            repo.overlaps(cam, min(7), min(8)).await.unwrap(),
            "inside it"
        );
        assert!(
            repo.overlaps(cam, min(10), min(12)).await.unwrap(),
            "touching its end"
        );
        assert!(!repo.overlaps(cam, min(11), min(12)).await.unwrap());
        assert!(!repo.overlaps(cam, min(0), min(4)).await.unwrap());
        assert!(
            !repo
                .overlaps(CameraId::new(), min(0), min(60))
                .await
                .unwrap()
        );

        let open = item(cam, min(30), ReviewSeverity::Detection);
        repo.upsert(&open).await.unwrap();
        assert!(
            repo.overlaps(cam, min(90), min(91)).await.unwrap(),
            "an open item reaches now"
        );

        repo.set_mark(open.id, ReviewMark::FalsePositive, Some(now()))
            .await
            .unwrap();
        assert!(
            !repo.overlaps(cam, min(90), min(91)).await.unwrap(),
            "false positives keep nothing"
        );
    }

    async fn upsert_inserts_then_updates_what_analysis_owns(pool: Pool) {
        let repo = SqlxReviewRepo::new(pool);
        let mut row = item(CameraId::new(), now(), ReviewSeverity::Detection);
        repo.upsert(&row).await.unwrap();
        assert_eq!(repo.get(row.id).await.unwrap(), Some(row.clone()));

        row.severity = ReviewSeverity::Alert;
        row.labels = vec!["car".into(), "person".into()];
        row.label_scores = BTreeMap::from([("person".into(), 0.9)]);
        row.zones = vec!["porch".into()];
        row.ended_at = Some(row.started_at + SignedDuration::from_secs(40));
        repo.upsert(&row).await.unwrap();
        assert_eq!(repo.get(row.id).await.unwrap(), Some(row.clone()));
        // Twice, so replacing the label and zone rows leaves no other's.
        row.label_scores.insert("car".into(), 0.7);
        repo.upsert(&row).await.unwrap();
        assert_eq!(
            repo.list(&ReviewFilter::default(), 10, 0).await.unwrap(),
            vec![row]
        );
    }

    /// Migration 0024 fills what search reads for rows stored before it: a
    /// label's best reported detection, each zone, and the item a face
    /// match's camera had open at the time.
    async fn migrating_links_items_stored_before_search(pool: Pool) {
        let repo = SqlxReviewRepo::new(pool.clone());
        let cam = CameraId::new();
        let start = now() - SignedDuration::from_hours(1);
        let sec = |s: i64| start + SignedDuration::from_secs(s);
        let first = ReviewItemRow {
            ended_at: Some(sec(20)),
            labels: vec!["car".into(), "person".into()],
            zones: vec!["porch".into(), "yard".into()],
            ..item(cam, start, ReviewSeverity::Alert)
        };
        let open = item(cam, sec(100), ReviewSeverity::Detection);
        for row in [&first, &open] {
            repo.upsert(row).await.unwrap();
        }
        let face = |camera: CameraId, at: Timestamp| (falcon_core::EventId::new(), camera, at);
        let faces = [
            (face(cam, sec(10)), Some(first.id)),
            (face(cam, sec(50)), None),
            (face(cam, sec(130)), Some(open.id)),
            (face(CameraId::new(), sec(10)), None),
        ];
        let migration = match pool.backend() {
            crate::Backend::Sqlite => {
                include_str!("../../migrations/sqlite/0024_review_search.sql")
            }
            crate::Backend::Postgres => {
                include_str!("../../migrations/postgres/0024_review_search.sql")
            }
        };
        let linked = on_pool!(pool, |p| {
            for confidence in [0.5_f32, 0.75] {
                sqlx::query(
                    "INSERT INTO detection_events
                     (id, camera_id, occurred_at, label, confidence,
                      bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax, review_item_id)
                     VALUES ($1, $2, $3, 'person', $4, 0, 0, 1, 1, $5)",
                )
                .bind(falcon_core::EventId::new().to_string())
                .bind(cam.to_string())
                .bind(SqlTimestamp(start))
                .bind(confidence)
                .bind(first.id.to_string())
                .execute(p)
                .await
                .unwrap();
            }
            sqlx::raw_sql(
                "DROP TABLE review_item_labels;
                 DROP TABLE review_item_zones;
                 DROP TABLE user_reviews;
                 DROP INDEX idx_face_matches_review_item;
                 ALTER TABLE face_matches DROP COLUMN review_item_id;
                 INSERT INTO face_identities VALUES ('who', 'Who', NULL, '', '');",
            )
            .execute(p)
            .await
            .unwrap();
            for ((id, camera, at), _) in &faces {
                sqlx::query(
                    "INSERT INTO face_matches
                     (id, camera_id, identity_id, enrollment_id, occurred_at, similarity,
                      bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax)
                     VALUES ($1, $2, 'who', '', $3, 0.9, 0, 0, 1, 1)",
                )
                .bind(id.to_string())
                .bind(camera.to_string())
                .bind(SqlTimestamp(*at))
                .execute(p)
                .await
                .unwrap();
            }
            sqlx::raw_sql(migration).execute(p).await.unwrap();
            let mut linked = Vec::new();
            for ((id, ..), _) in &faces {
                linked.push(
                    sqlx::query("SELECT review_item_id FROM face_matches WHERE id = $1")
                        .bind(id.to_string())
                        .fetch_one(p)
                        .await
                        .unwrap()
                        .column::<Option<String>>("review_item_id")
                        .unwrap(),
                );
            }
            let zones = sqlx::query(
                "SELECT zone FROM review_item_zones WHERE review_item_id = $1 ORDER BY zone",
            )
            .bind(first.id.to_string())
            .fetch_all(p)
            .await
            .unwrap()
            .iter()
            .map(|r| r.column::<String>("zone").unwrap())
            .collect::<Vec<_>>();
            assert_eq!(zones, first.zones);
            linked
        });
        assert_eq!(linked, faces.map(|(_, item)| item.map(|id| id.to_string())));
        let got = repo.get(first.id).await.unwrap().unwrap();
        assert_eq!(
            got.label_scores,
            BTreeMap::from([("person".into(), 0.75)]),
            "no car was reported, so it has no score"
        );
    }

    /// A reviewer's mark survives a later analysis upsert of the same item.
    async fn an_upsert_never_clears_a_mark(pool: Pool) {
        let repo = SqlxReviewRepo::new(pool);
        let row = item(CameraId::new(), now(), ReviewSeverity::Alert);
        repo.upsert(&row).await.unwrap();
        let at = now();
        repo.set_mark(row.id, ReviewMark::Acknowledged, Some(at))
            .await
            .unwrap();
        repo.set_mark(row.id, ReviewMark::Bookmarked, Some(at))
            .await
            .unwrap();
        repo.set_mark(row.id, ReviewMark::FalsePositive, Some(at))
            .await
            .unwrap();
        repo.upsert(&ReviewItemRow {
            ended_at: Some(at),
            ..row.clone()
        })
        .await
        .unwrap();
        let got = repo.get(row.id).await.unwrap().unwrap();
        assert_eq!(got.acknowledged_at, Some(at));
        assert_eq!(got.bookmarked_at, Some(at));
        assert_eq!(got.false_positive_at, Some(at));
        assert_eq!(got.ended_at, Some(at));
    }

    /// An item whose closing write was lost is closed at its last reported
    /// detection, or at its start without one; a closed item, the kept
    /// item and another camera's items are left alone.
    async fn close_open_ends_leftover_items_at_their_last_detection(pool: Pool) {
        let repo = SqlxReviewRepo::new(pool);
        let (cam, other) = (CameraId::new(), CameraId::new());
        let base = now();
        let with_detection = item(cam, base, ReviewSeverity::Alert);
        let bare = item(cam, base, ReviewSeverity::Detection);
        let kept = item(cam, base, ReviewSeverity::Alert);
        let closed = ReviewItemRow {
            ended_at: Some(base + SignedDuration::from_secs(5)),
            ..item(cam, base, ReviewSeverity::Alert)
        };
        let elsewhere = item(other, base, ReviewSeverity::Alert);
        for row in [&with_detection, &bare, &kept, &closed, &elsewhere] {
            repo.upsert(row).await.unwrap();
        }
        let last_seen = base + SignedDuration::from_secs(12);
        for at in [base + SignedDuration::from_secs(3), last_seen] {
            on_pool!(repo.pool, |p| sqlx::query(
                "INSERT INTO detection_events
                 (id, camera_id, occurred_at, label, confidence,
                  bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax, review_item_id)
                 VALUES ($1, $2, $3, 'person', 0.9, 0, 0, 1, 1, $4)",
            )
            .bind(falcon_core::EventId::new().to_string())
            .bind(cam.to_string())
            .bind(SqlTimestamp(at))
            .bind(with_detection.id.to_string())
            .execute(p)
            .await
            .unwrap()
            .rows_affected());
        }

        let n = repo.close_open(Some(cam), Some(kept.id)).await.unwrap();
        assert_eq!(n, 2);
        let ended = |id| {
            let repo = repo.clone();
            async move { repo.get(id).await.unwrap().unwrap().ended_at }
        };
        assert_eq!(ended(with_detection.id).await, Some(last_seen));
        assert_eq!(ended(bare.id).await, Some(base));
        assert_eq!(ended(kept.id).await, None);
        assert_eq!(ended(closed.id).await, closed.ended_at);
        assert_eq!(ended(elsewhere.id).await, None);

        // At boot every camera's leftovers close.
        assert_eq!(repo.close_open(None, None).await.unwrap(), 2);
        assert_eq!(ended(kept.id).await, Some(base));
        assert_eq!(ended(elsewhere.id).await, Some(base));
    }

    async fn marks_set_and_clear_independently(pool: Pool) {
        let repo = SqlxReviewRepo::new(pool);
        let row = item(CameraId::new(), now(), ReviewSeverity::Alert);
        repo.upsert(&row).await.unwrap();
        let at = now();
        repo.set_mark(row.id, ReviewMark::Bookmarked, Some(at))
            .await
            .unwrap();
        let got = repo.get(row.id).await.unwrap().unwrap();
        assert_eq!(
            (
                got.acknowledged_at,
                got.bookmarked_at,
                got.false_positive_at
            ),
            (None, Some(at), None)
        );
        repo.set_mark(row.id, ReviewMark::Bookmarked, None)
            .await
            .unwrap();
        assert_eq!(repo.get(row.id).await.unwrap().unwrap().bookmarked_at, None);
        assert!(matches!(
            repo.set_mark(ReviewItemId::new(), ReviewMark::Acknowledged, Some(at))
                .await
                .unwrap_err(),
            DbError::NotFound { .. }
        ));
    }

    async fn list_filters_and_orders_newest_first(pool: Pool) {
        let repo = SqlxReviewRepo::new(pool);
        let (a, b) = (CameraId::new(), CameraId::new());
        let base = now();
        let old = item(
            a,
            base - SignedDuration::from_hours(2),
            ReviewSeverity::Alert,
        );
        let mid = item(
            b,
            base - SignedDuration::from_hours(1),
            ReviewSeverity::Detection,
        );
        let new = item(a, base, ReviewSeverity::Detection);
        for row in [&old, &mid, &new] {
            repo.upsert(row).await.unwrap();
        }
        repo.set_mark(mid.id, ReviewMark::Acknowledged, Some(base))
            .await
            .unwrap();
        repo.set_mark(new.id, ReviewMark::FalsePositive, Some(base))
            .await
            .unwrap();

        let ids = |rows: Vec<ReviewItemRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
        let all = repo.list(&ReviewFilter::default(), 10, 0).await.unwrap();
        assert_eq!(ids(all), vec![new.id, mid.id, old.id]);
        let list = |filter: ReviewFilter| {
            let repo = repo.clone();
            async move { ids(repo.list(&filter, 10, 0).await.unwrap()) }
        };
        assert_eq!(
            list(ReviewFilter {
                camera_id: Some(a),
                ..Default::default()
            })
            .await,
            vec![new.id, old.id]
        );
        assert_eq!(
            list(ReviewFilter {
                cameras: Some(vec![a]),
                ..Default::default()
            })
            .await,
            vec![new.id, old.id]
        );
        assert_eq!(
            list(ReviewFilter {
                cameras: Some(vec![]),
                ..Default::default()
            })
            .await,
            Vec::<ReviewItemId>::new()
        );
        assert_eq!(
            list(ReviewFilter {
                severity: Some(ReviewSeverity::Alert),
                ..Default::default()
            })
            .await,
            vec![old.id]
        );
        assert_eq!(
            list(ReviewFilter {
                acknowledged: Some(false),
                false_positive: Some(false),
                ..Default::default()
            })
            .await,
            vec![old.id]
        );
        assert_eq!(
            list(ReviewFilter {
                acknowledged: Some(true),
                ..Default::default()
            })
            .await,
            vec![mid.id]
        );
        assert_eq!(
            list(ReviewFilter {
                since: Some(base - SignedDuration::from_mins(90)),
                until: Some(base),
                ..Default::default()
            })
            .await,
            vec![mid.id]
        );
        assert_eq!(
            ids(repo.list(&ReviewFilter::default(), 1, 1).await.unwrap()),
            vec![mid.id]
        );
    }
}
