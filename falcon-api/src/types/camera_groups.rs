//! Camera groups (adr/0049): named, ordered sets of cameras for the live
//! grid, the review and event filters, alert rules and grants.

use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A named, ordered set of cameras. A camera may belong to several groups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CameraGroup {
    pub id: Uuid,
    pub name: String,
    /// Where the group sorts among groups, lowest first; ties sort by name.
    pub position: u32,
    /// The members, in the order the group shows them. Lists only cameras
    /// the caller may see.
    pub camera_ids: Vec<Uuid>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl CameraGroup {
    /// `g` as stored; narrowing its members to a caller's grants is the
    /// route's job (`routes::camera_groups::visible`).
    pub(crate) fn present(g: falcon_db::CameraGroup) -> Self {
        Self {
            id: g.id.as_uuid(),
            name: g.name,
            position: g.position,
            camera_ids: g.cameras.into_iter().map(|c| c.as_uuid()).collect(),
            created_at: g.created_at,
            updated_at: g.updated_at,
        }
    }
}

/// A group to create, or the whole of a group to replace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CameraGroupInput {
    /// 1 to 64 characters, unique among groups.
    pub name: String,
    /// Absent: after every other group on create (at 4294967295, the
    /// highest, once a group holds it, ties sorting by name), unchanged on
    /// replace.
    pub position: Option<u32>,
    /// The members, in order; at most 256. Each must be an existing
    /// camera; a repeated one is kept at its first place.
    pub camera_ids: Vec<Uuid>,
}

/// The camera groups an account is granted. It sees each group's members
/// as they are at every request, alongside its camera grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CameraGroupGrants {
    pub group_ids: Vec<Uuid>,
}
