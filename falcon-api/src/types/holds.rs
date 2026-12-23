//! Retention holds (adr/0064).

use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The footage a hold on a time range keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CreateHold {
    /// Start of the range.
    pub from: Timestamp,
    /// End of the range, after `from`. It may be in the future: footage
    /// recorded until then is held too.
    pub to: Timestamp,
}

/// Footage kept until the hold is deleted, whatever the camera's retention,
/// its quota or the free disk space. Stored footage is held in whole pieces
/// of about a minute, so a little either side is kept with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct Hold {
    pub id: Uuid,
    pub camera_id: Uuid,
    /// The review item held; null for a hold on a range.
    pub review_item_id: Option<Uuid>,
    /// Start of the held footage; a review item's own.
    pub from: Timestamp,
    /// End of the held footage; a review item's own, null while it is still
    /// open.
    pub to: Option<Timestamp>,
    /// `user:<id>` of whoever created it.
    pub created_by: String,
    pub created_at: Timestamp,
}

impl From<falcon_db::Hold> for Hold {
    fn from(h: falcon_db::Hold) -> Self {
        Self {
            id: h.id.as_uuid(),
            camera_id: h.camera_id.as_uuid(),
            review_item_id: h.review_item_id.map(|id| id.as_uuid()),
            from: h.from,
            to: h.to,
            created_by: h.created_by,
            created_at: h.created_at,
        }
    }
}
