//! Which review items a query is about (adr/0069), as SQL both databases
//! read alike, but for the day an item started on.

use falcon_core::{CameraId, FaceIdentityId, FaceLabel, ReviewSeverity, UserId};
use jiff::Timestamp;
use sqlx::encode::Encode;
use sqlx::types::Type;
use sqlx::{Database, QueryBuilder};

use super::ReviewMark;
use crate::pool::Backend;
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
    /// Only items that tracked any of these labels; empty is any item.
    pub labels: Vec<String>,
    /// Only items a label of `labels`, or any label when that is empty,
    /// scored at least this in. A label without a score never does.
    pub min_score: Option<f32>,
    /// Only items an object of which counted in any of these zones; empty
    /// is any item.
    pub zones: Vec<String>,
    /// Only items a face of any of these identities matched during; empty
    /// is any item.
    pub identities: Vec<FaceIdentityId>,
    /// Only items during which somebody whose face has any of these labels
    /// was in view (adr/0074); empty is any item.
    pub faces: Vec<FaceLabel>,
    /// `Some(true)` only items `viewer` reviewed, `Some(false)` only the
    /// rest.
    pub reviewed: Option<bool>,
    /// Whose reviewed marks `reviewed` and [`ReviewRepo::search`](super::ReviewRepo::search) read;
    /// `None` is a caller without an account, who has none.
    pub viewer: Option<UserId>,
    /// Only these cameras' rows: the cameras a caller is granted
    /// (adr/0005). `None` is every camera; an empty set matches nothing.
    pub cameras: Option<Vec<CameraId>>,
}

/// Append this filter's conditions to a query over `review_items`.
pub(super) fn push_filter<DB>(q: &mut QueryBuilder<DB>, filter: &ReviewFilter)
where
    DB: Database,
    String: for<'t> Encode<'t, DB> + Type<DB>,
    f32: for<'t> Encode<'t, DB> + Type<DB>,
    SqlTimestamp: for<'t> Encode<'t, DB> + Type<DB>,
{
    if let Some(cid) = filter.camera_id {
        q.push(" AND camera_id = ").push_bind(cid.to_string());
    }
    if let Some(cameras) = &filter.cameras {
        crate::repositories::push_camera_set(q, cameras);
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
    if !filter.labels.is_empty() || filter.min_score.is_some() {
        q.push(
            " AND EXISTS (SELECT 1 FROM review_item_labels
             WHERE review_item_id = review_items.id",
        );
        if !filter.labels.is_empty() {
            push_any_of(q, "label", filter.labels.iter().cloned());
        }
        if let Some(min) = filter.min_score {
            q.push(" AND score >= ").push_bind(min);
        }
        q.push(")");
    }
    if !filter.zones.is_empty() {
        q.push(
            " AND EXISTS (SELECT 1 FROM review_item_zones
             WHERE review_item_id = review_items.id",
        );
        push_any_of(q, "zone", filter.zones.iter().cloned());
        q.push(")");
    }
    if !filter.identities.is_empty() {
        q.push(
            " AND EXISTS (SELECT 1 FROM face_matches
             WHERE review_item_id = review_items.id",
        );
        push_any_of(
            q,
            "identity_id",
            filter.identities.iter().map(ToString::to_string),
        );
        q.push(")");
    }
    if !filter.faces.is_empty() {
        q.push(
            " AND EXISTS (SELECT 1 FROM face_sighting_items l
             JOIN face_sightings s ON s.id = l.sighting_id
             WHERE l.review_item_id = review_items.id",
        );
        push_any_of(
            q,
            "label",
            filter.faces.iter().map(|l| l.as_str().to_owned()),
        );
        q.push(")");
    }
    if let Some(wanted) = filter.reviewed {
        q.push(if wanted {
            " AND EXISTS ("
        } else {
            " AND NOT EXISTS ("
        })
        .push(
            "SELECT 1 FROM user_reviews
             WHERE review_item_id = review_items.id AND user_id = ",
        )
        .push_bind(viewer_text(filter.viewer))
        .push(")");
    }
}

/// Append ` AND column IN (...)` for `values`, which must not be empty.
pub(in crate::repositories) fn push_any_of<DB>(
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

/// The day `started_at` falls on at `offset` minutes from UTC, as SQL. It
/// reads whole seconds, so that neither database rounds the fraction of a
/// day's last second into the next.
pub(super) fn day_sql(backend: Backend, offset: i32) -> String {
    match backend {
        Backend::Sqlite => format!("date(substr(started_at, 1, 19), '{offset:+} minutes')"),
        Backend::Postgres => format!(
            "to_char(substr(started_at, 1, 19)::timestamp + interval '{offset} minutes', \
             'YYYY-MM-DD')"
        ),
    }
}

/// The bound form of a viewer: no account's id is empty.
pub(super) fn viewer_text(viewer: Option<UserId>) -> String {
    viewer.map(|id| id.to_string()).unwrap_or_default()
}
