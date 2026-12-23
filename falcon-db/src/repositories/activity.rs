//! The motion-activity series (adr/0070): one row per camera and
//! [`ActivityBucketRow::SECONDS`] of analysis, kept as long as the camera has
//! footage from it.
//!
//! A row starts out unchecked. [`ActivityRepo::settle`] marks it once a
//! sealed chunk covers it, or deletes it when none will; from then on
//! [`super::ChunkRepo::delete`] deletes it with the last such chunk, or
//! unmarks it when a chunk still open may cover it. So each row is looked at
//! once, however long its footage is kept, unless it waits for an open chunk.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use falcon_core::{ActivityBucketRow, CameraId};
use jiff::Timestamp;
use tracing::instrument;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::ChunkState;

const E: &str = "activity_bucket";

/// Rows [`ActivityRepo::settle`] reads at a time.
const SETTLE_PAGE: u32 = 1000;

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait ActivityRepo: Send + Sync + 'static {
    /// Insert the bucket `row` falls in, or merge into it: the larger motion
    /// area, and every label of both.
    async fn upsert(&self, row: &ActivityBucketRow) -> Result<(), DbError>;
    /// The camera's activity in `[from, to)`, oldest first, in buckets of
    /// `width` stored ones aligned to the Unix epoch. Each holds the largest
    /// motion area and every label of the stored rows in it, those before
    /// `from` or after `to` included; one without a row is left out.
    async fn series(
        &self,
        camera_id: CameraId,
        from: Timestamp,
        to: Timestamp,
        width: u32,
    ) -> Result<Vec<ActivityBucketRow>, DbError>;
    /// Judge the rows not yet checked that ended by `before`: keep those a
    /// sealed chunk of their camera covers, delete those no chunk covers,
    /// and leave those only an open one does for later. Returns how many it
    /// deleted.
    async fn settle(&self, before: Timestamp) -> Result<u64, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxActivityRepo {
    pool: Pool,
}

impl SqlxActivityRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl ActivityRepo for SqlxActivityRepo {
    #[instrument(skip(self, row), fields(camera_id = %row.camera_id))]
    async fn upsert(&self, row: &ActivityBucketRow) -> Result<(), DbError> {
        let camera = row.camera_id.to_string();
        let bucket = ActivityBucketRow::index(row.started_at);
        let ours: BTreeSet<String> = row.labels.iter().cloned().collect();
        on_pool!(self.pool, |p| {
            // The write comes first, so the row is locked while the labels,
            // which SQL cannot merge on both backends, are merged here.
            let mut tx = p.begin().await?;
            let stored: String = sqlx::query_scalar(
                "INSERT INTO activity_buckets (camera_id, bucket, motion_area, labels_json)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (camera_id, bucket) DO UPDATE SET motion_area =
                   CASE WHEN excluded.motion_area > activity_buckets.motion_area
                        THEN excluded.motion_area ELSE activity_buckets.motion_area END
                 RETURNING labels_json",
            )
            .bind(&camera)
            .bind(bucket)
            .bind(row.motion_area)
            .bind(labels_json(&ours)?)
            .fetch_one(&mut *tx)
            .await?;
            let theirs = parse_labels(&stored)?;
            if !ours.is_subset(&theirs) {
                let both: BTreeSet<String> = theirs.union(&ours).cloned().collect();
                sqlx::query(
                    "UPDATE activity_buckets SET labels_json = $1
                     WHERE camera_id = $2 AND bucket = $3",
                )
                .bind(labels_json(&both)?)
                .bind(&camera)
                .bind(bucket)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip(self), fields(camera_id = %camera_id))]
    async fn series(
        &self,
        camera_id: CameraId,
        from: Timestamp,
        to: Timestamp,
        width: u32,
    ) -> Result<Vec<ActivityBucketRow>, DbError> {
        if from >= to {
            return Ok(Vec::new());
        }
        let width = i64::from(width.max(1));
        let first = ActivityBucketRow::index(from).div_euclid(width) * width;
        // The end is exclusive, so the last bucket holds the instant before.
        let last = ActivityBucketRow::last_index(to);
        let end = (last.div_euclid(width) + 1) * width;
        // One row per distinct label set a bucket saw, so what is read grows
        // with the buckets asked for, not with the rows behind them.
        let rows: Vec<(i64, f32, String)> = on_pool!(self.pool, |p| sqlx::query(
            "SELECT (bucket - $1) / $2 AS slot, MAX(motion_area) AS motion_area, labels_json
             FROM activity_buckets
             WHERE camera_id = $3 AND bucket >= $1 AND bucket < $4
             GROUP BY slot, labels_json",
        )
        .bind(first)
        .bind(width)
        .bind(camera_id.to_string())
        .bind(end)
        .fetch_all(p)
        .await?
        .iter()
        .map(|row| Ok((
            row.column("slot")?,
            row.column("motion_area")?,
            row.column("labels_json")?,
        )))
        .collect::<Result<_, sqlx::Error>>()?);
        let mut slots: BTreeMap<i64, (f32, BTreeSet<String>)> = BTreeMap::new();
        for (slot, area, labels) in rows {
            let (most, seen) = slots.entry(slot).or_default();
            *most = most.max(area);
            seen.append(&mut parse_labels(&labels)?);
        }
        Ok(slots
            .into_iter()
            .map(|(slot, (motion_area, labels))| ActivityBucketRow {
                camera_id,
                started_at: ActivityBucketRow::start(first + slot * width),
                motion_area,
                labels: labels.into_iter().collect(),
            })
            .collect())
    }

    #[instrument(skip(self))]
    async fn settle(&self, before: Timestamp) -> Result<u64, DbError> {
        let end = ActivityBucketRow::index(before);
        let cameras: Vec<String> = on_pool!(self.pool, |p| {
            sqlx::query_scalar(
            "SELECT DISTINCT camera_id FROM activity_buckets WHERE NOT has_footage AND bucket < $1"
        )
        .bind(end)
        .fetch_all(p)
        .await?
        });
        let mut deleted = 0;
        for camera in cameras {
            let mut after = i64::MIN;
            loop {
                let page: Vec<i64> = on_pool!(self.pool, |p| sqlx::query_scalar(
                    "SELECT bucket FROM activity_buckets
                     WHERE NOT has_footage AND camera_id = $1 AND bucket > $2 AND bucket < $3
                     ORDER BY bucket LIMIT $4"
                )
                .bind(&camera)
                .bind(after)
                .bind(end)
                .bind(i64::from(SETTLE_PAGE))
                .fetch_all(p)
                .await?);
                let (Some(&first), Some(&last)) = (page.first(), page.last()) else {
                    break;
                };
                deleted += self.settle_page(&camera, &page, first, last).await?;
                after = last;
            }
        }
        Ok(deleted)
    }
}

impl SqlxActivityRepo {
    /// Judge the camera's unchecked rows `page`, which span `first..=last`.
    async fn settle_page(
        &self,
        camera: &str,
        page: &[i64],
        first: i64,
        last: i64,
    ) -> Result<u64, DbError> {
        let footage = on_pool!(self.pool, |p| Footage::from_rows(
            &sqlx::query(FOOTAGE_SQL)
                .bind(camera)
                .bind(SqlTimestamp(ActivityBucketRow::start(first)))
                .bind(SqlTimestamp(ActivityBucketRow::start(last + 1)))
                .fetch_all(p)
                .await?
        )?);
        let covered = page.iter().copied().filter(|b| footage.sealed(*b));
        let bare = page.iter().copied().filter(|b| !footage.any(*b));
        let mut deleted = 0;
        on_pool!(self.pool, |p| {
            for (from, to) in runs(covered) {
                sqlx::query(
                    "UPDATE activity_buckets SET has_footage = TRUE
                     WHERE camera_id = $1 AND bucket BETWEEN $2 AND $3",
                )
                .bind(camera)
                .bind(from)
                .bind(to)
                .execute(p)
                .await?;
            }
            for (from, to) in runs(bare) {
                deleted += sqlx::query(DELETE_RUN_SQL)
                    .bind(camera)
                    .bind(from)
                    .bind(to)
                    .execute(p)
                    .await?
                    .rows_affected();
            }
        });
        Ok(deleted)
    }
}

/// Delete camera `$1`'s rows from bucket `$2` to `$3`, both included.
pub(super) const DELETE_RUN_SQL: &str =
    "DELETE FROM activity_buckets WHERE camera_id = $1 AND bucket BETWEEN $2 AND $3";

/// Camera `$1`'s chunks that may cover part of `[$2, $3)`, for
/// [`Footage::from_rows`]. A camera's chunks follow one another, so of those
/// that end after `$3` only the first can reach back into it: a few index
/// steps, however much footage came later.
pub(super) const FOOTAGE_SQL: &str = "SELECT started_at, ended_at, state FROM chunks
     WHERE camera_id = $1 AND state = 'sealed' AND ended_at >= $2 AND ended_at < $3
     UNION ALL
     SELECT started_at, ended_at, state FROM (
       SELECT started_at, ended_at, state FROM chunks
       WHERE camera_id = $1 AND state = 'sealed' AND ended_at >= $3
       ORDER BY ended_at LIMIT 1) AS next_chunk
     UNION ALL
     SELECT started_at, ended_at, state FROM chunks
     WHERE state = 'open' AND camera_id = $1 AND started_at < $3";

/// The buckets some chunks cover.
#[derive(Debug, Default)]
pub(super) struct Footage {
    /// The first and last bucket of each sealed chunk.
    spans: Vec<(i64, i64)>,
    /// The bucket the oldest open chunk starts in. It has no end yet, so it
    /// may cover any later one.
    open_from: Option<i64>,
}

impl Footage {
    pub(super) fn from_rows<R: DbRow>(rows: &[R]) -> Result<Self, DbError> {
        let mut footage = Self::default();
        for row in rows {
            let started_at = row.column::<SqlTimestamp>("started_at")?.0;
            let ended_at = row.column::<SqlTimestamp>("ended_at")?.0;
            let first = ActivityBucketRow::index(started_at);
            if ChunkState::parse(&row.column::<String>("state")?) == Some(ChunkState::Open) {
                footage.open_from = Some(footage.open_from.map_or(first, |from| from.min(first)));
            } else {
                let last = ActivityBucketRow::index(ended_at);
                footage.spans.push((first, last));
            }
        }
        Ok(footage)
    }

    /// Whether a sealed chunk covers part of `bucket`.
    fn sealed(&self, bucket: i64) -> bool {
        self.spans
            .iter()
            .any(|(first, last)| (*first..=*last).contains(&bucket))
    }

    /// Whether any chunk does, or may.
    pub(super) fn any(&self, bucket: i64) -> bool {
        self.open_from.is_some_and(|from| from <= bucket) || self.sealed(bucket)
    }

    /// Whether an open chunk may cover `bucket` and no sealed one does.
    pub(super) fn only_open(&self, bucket: i64) -> bool {
        self.any(bucket) && !self.sealed(bucket)
    }
}

/// The runs of consecutive numbers in rising `buckets`, as (first, last).
pub(super) fn runs(buckets: impl Iterator<Item = i64>) -> Vec<(i64, i64)> {
    let mut runs: Vec<(i64, i64)> = Vec::new();
    for bucket in buckets {
        match runs.last_mut() {
            Some((_, last)) if *last + 1 == bucket => *last = bucket,
            _ => runs.push((bucket, bucket)),
        }
    }
    runs
}

fn labels_json(labels: &BTreeSet<String>) -> Result<String, DbError> {
    serde_json::to_string(labels).map_err(invalid_labels)
}

fn parse_labels(json: &str) -> Result<BTreeSet<String>, DbError> {
    serde_json::from_str(json).map_err(invalid_labels)
}

fn invalid_labels(e: serde_json::Error) -> DbError {
    DbError::InvalidRow {
        entity: E,
        source: format!("invalid labels_json: {e}").into(),
    }
}

#[cfg(test)]
mod tests;
