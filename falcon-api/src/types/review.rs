//! Review items (adr/0038): a camera's tracked objects grouped into one
//! event, with a reviewer's marks.

use falcon_core::ReviewItemRow;
use jiff::Timestamp;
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
    /// Every zone an object of it counted in, sorted.
    pub zones: Vec<String>,
    /// The footage being recorded when it opened, if any.
    pub recording_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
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
            zones: r.zones,
            recording_id: r.recording_id.map(|id| id.as_uuid()),
            segment_id: r.segment_id.map(|id| id.as_uuid()),
            acknowledged_at: r.acknowledged_at,
            bookmarked_at: r.bookmarked_at,
            false_positive_at: r.false_positive_at,
        }
    }
}
