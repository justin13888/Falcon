//! Decoding review items from either backend's rows.

use std::collections::BTreeMap;

use falcon_core::{CameraId, RecordingId, ReviewItemId, ReviewItemRow, ReviewSeverity, SegmentId};
use jiff::Timestamp;
use jiff::civil::Date;
use uuid::Uuid;

use super::ReviewedItem;
use crate::error::DbError;
use crate::row::DbRow;
use crate::time::SqlTimestamp;

pub(super) fn row_to_reviewed(row: &impl DbRow) -> Result<ReviewedItem, DbError> {
    Ok(ReviewedItem {
        item: row_to_item(row)?,
        reviewed_at: row
            .column::<Option<SqlTimestamp>>("reviewed_at")?
            .map(|t| t.0),
    })
}

pub(super) fn row_to_day_count(row: &impl DbRow) -> Result<(Date, ReviewSeverity, u64), DbError> {
    let day: String = row.column("on_day")?;
    let severity: String = row.column("severity")?;
    let items: i64 = row.column("items")?;
    Ok((
        day.parse().map_err(|e| invalid("started_at", e))?,
        ReviewSeverity::parse(&severity).ok_or_else(|| invalid("severity", &severity))?,
        u64::try_from(items).unwrap_or(0),
    ))
}

pub(super) fn invalid(what: &str, e: impl std::fmt::Display) -> DbError {
    DbError::InvalidRow {
        entity: "review_item",
        source: format!("invalid {what}: {e}").into(),
    }
}

pub(super) fn parse_uuid(what: &str, s: &str) -> Result<Uuid, DbError> {
    Uuid::parse_str(s).map_err(|e| invalid(what, e))
}

pub(super) fn row_to_item(row: &impl DbRow) -> Result<ReviewItemRow, DbError> {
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
