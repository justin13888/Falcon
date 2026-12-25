//! Review items (adr/0038): a camera's tracked objects grouped into one
//! event, with a reviewer's marks.

use std::collections::BTreeMap;

use falcon_core::ReviewItemRow;
use jiff::Timestamp;
use jiff::civil::Date;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// How much attention a review item asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema, kynos::ParamValue)]
#[serde(rename_all = "snake_case")]
pub enum ReviewSeverity {
    /// An object counted in one of the camera's zones, or the camera has
    /// no zones.
    Alert,
    /// Objects were tracked, but none counted in a zone.
    Detection,
}

impl From<falcon_core::ReviewSeverity> for ReviewSeverity {
    fn from(s: falcon_core::ReviewSeverity) -> Self {
        match s {
            falcon_core::ReviewSeverity::Alert => Self::Alert,
            falcon_core::ReviewSeverity::Detection => Self::Detection,
        }
    }
}

impl From<ReviewSeverity> for falcon_core::ReviewSeverity {
    fn from(s: ReviewSeverity) -> Self {
        match s {
            ReviewSeverity::Alert => Self::Alert,
            ReviewSeverity::Detection => Self::Detection,
        }
    }
}

/// One camera's tracked objects grouped into one event to review.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct ReviewItem {
    pub id: Uuid,
    pub camera_id: Uuid,
    pub severity: ReviewSeverity,
    /// When its first object was confirmed.
    pub started_at: Timestamp,
    /// When its last object was last seen; absent while it is still open.
    pub ended_at: Option<Timestamp>,
    /// Every label tracked in it, sorted.
    pub labels: Vec<String>,
    /// How confident the best sighting of each label was, 0 to 1. A label
    /// recorded before scores were kept may be missing.
    #[serde(default)]
    pub label_scores: BTreeMap<String, f32>,
    /// Every zone an object of it counted in, sorted.
    pub zones: Vec<String>,
    /// The footage being recorded when it opened, if any.
    pub recording_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
    /// What its thumbnail shows, in an English sentence a model wrote. It is
    /// a guess that may be wrong. Null until it is written, which may be long
    /// after the item ended and happens only while descriptions are on.
    /// Turning them off keeps those there are. Always null on an event of
    /// the stream.
    #[serde(default)]
    pub description: Option<String>,
    pub acknowledged_at: Option<Timestamp>,
    pub bookmarked_at: Option<Timestamp>,
    /// When a reviewer marked it a false positive.
    pub false_positive_at: Option<Timestamp>,
}

impl From<ReviewItemRow> for ReviewItem {
    fn from(r: ReviewItemRow) -> Self {
        Self {
            id: r.id.as_uuid(),
            camera_id: r.camera_id.as_uuid(),
            severity: r.severity.into(),
            started_at: r.started_at,
            ended_at: r.ended_at,
            labels: r.labels,
            label_scores: r.label_scores,
            zones: r.zones,
            recording_id: r.recording_id.map(|id| id.as_uuid()),
            segment_id: r.segment_id.map(|id| id.as_uuid()),
            description: None,
            acknowledged_at: r.acknowledged_at,
            bookmarked_at: r.bookmarked_at,
            false_positive_at: r.false_positive_at,
        }
    }
}

/// A review item with the caller's own reviewed mark.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct ReviewedItem {
    pub item: ReviewItem,
    /// When the caller marked it reviewed; absent if they have not. Unlike
    /// the item's own marks, no other user's shows here.
    pub reviewed_at: Option<Timestamp>,
}

impl From<falcon_db::ReviewedItem> for ReviewedItem {
    fn from(r: falcon_db::ReviewedItem) -> Self {
        Self {
            item: r.item.into(),
            reviewed_at: r.reviewed_at,
        }
    }
}

/// One page of a review search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct ReviewPage {
    /// Newest first.
    pub items: Vec<ReviewedItem>,
    /// Send as `cursor` for the next page; absent on the last.
    pub next_cursor: Option<String>,
}

/// The review items that started on one day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct ReviewDay {
    /// The day, at the offset from UTC the request named.
    pub day: Date,
    pub alerts: u64,
    pub detections: u64,
}

impl From<falcon_db::ReviewDay> for ReviewDay {
    fn from(d: falcon_db::ReviewDay) -> Self {
        Self {
            day: d.day,
            alerts: d.alerts,
            detections: d.detections,
        }
    }
}
