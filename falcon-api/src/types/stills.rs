//! Still frames (adr/0065): the pictures analysis keeps of review items and
//! of the timeline.

use falcon_core::StillRow;
use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// What a still frame shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema, kynos::ParamValue)]
#[serde(rename_all = "snake_case")]
pub enum StillKind {
    /// The whole frame a review item opened on.
    Snapshot,
    /// The best view of an object a review item tracked, stored when the
    /// item closes.
    Thumbnail,
    /// A sheet of small frames for scrubbing the timeline.
    Preview,
}

impl From<falcon_core::StillKind> for StillKind {
    fn from(k: falcon_core::StillKind) -> Self {
        match k {
            falcon_core::StillKind::Snapshot => Self::Snapshot,
            falcon_core::StillKind::Thumbnail => Self::Thumbnail,
            falcon_core::StillKind::Preview => Self::Preview,
        }
    }
}

impl From<StillKind> for falcon_core::StillKind {
    fn from(k: StillKind) -> Self {
        match k {
            StillKind::Snapshot => Self::Snapshot,
            StillKind::Thumbnail => Self::Thumbnail,
            StillKind::Preview => Self::Preview,
        }
    }
}

/// How a preview's image is cut up: tiles of one size, row by row from the
/// top left. Tiles may come irregularly, so place each by its offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct PreviewTiles {
    /// Tiles in a full row.
    pub columns: u32,
    /// One tile's width in pixels.
    pub width: u32,
    /// One tile's height in pixels.
    pub height: u32,
    /// Each tile's time in milliseconds after the still's `started_at`.
    pub offsets_ms: Vec<u32>,
}

/// One stored still frame. Its JPEG is at `/api/stills/{id}/image`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct Still {
    pub id: Uuid,
    pub camera_id: Uuid,
    pub kind: StillKind,
    /// The review item it shows; absent for a preview.
    pub review_item_id: Option<Uuid>,
    /// The label of a thumbnail's object; absent for the other kinds.
    pub label: Option<String>,
    /// When its frame was received, or a preview's first.
    pub started_at: Timestamp,
    /// When a preview's last frame was received; `started_at` otherwise.
    pub ended_at: Timestamp,
    /// The image's width in pixels.
    pub width: u32,
    /// The image's height in pixels.
    pub height: u32,
    pub size_bytes: u64,
    /// Present for a preview.
    pub tiles: Option<PreviewTiles>,
}

impl From<StillRow> for Still {
    fn from(r: StillRow) -> Self {
        Self {
            id: r.id.as_uuid(),
            camera_id: r.camera_id.as_uuid(),
            kind: r.kind.into(),
            review_item_id: r.review_item_id.map(|id| id.as_uuid()),
            label: r.label,
            started_at: r.started_at,
            ended_at: r.ended_at,
            width: r.width,
            height: r.height,
            size_bytes: r.size_bytes,
            tiles: r.tiles.map(|t| PreviewTiles {
                columns: t.columns,
                width: t.width,
                height: t.height,
                offsets_ms: t.offsets_ms,
            }),
        }
    }
}
