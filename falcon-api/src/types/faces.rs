//! Enrolled faces and the matches against them.

use falcon_core::{EventId, FaceMatchEvent, FaceSeenEvent};
use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A person faces are matched against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct FaceIdentity {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl From<falcon_db::FaceIdentity> for FaceIdentity {
    fn from(f: falcon_db::FaceIdentity) -> Self {
        Self {
            id: f.id.as_uuid(),
            name: f.name,
            description: f.description,
            created_at: f.created_at,
            updated_at: f.updated_at,
        }
    }
}

/// A face seen on a camera that matched an enrolled identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct FaceMatch {
    pub id: Uuid,
    pub camera_id: Uuid,
    /// The footage it came from: a hint to resolve, never a guarantee the
    /// segment still exists, since retention may have deleted it.
    pub recording_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
    pub identity_id: Uuid,
    /// The enrollment that matched. It may since have been deleted; the
    /// match is kept as history.
    pub enrollment_id: Uuid,
    pub identity_name: String,
    pub similarity: f32,
    pub occurred_at: Timestamp,
    /// `[x_min, y_min, x_max, y_max]` in source-frame pixels.
    pub bbox: [f32; 4],
}

impl From<falcon_db::FaceMatchWithIdentity> for FaceMatch {
    fn from(m: falcon_db::FaceMatchWithIdentity) -> Self {
        let r = m.r#match;
        Self {
            id: r.id.as_uuid(),
            camera_id: r.camera_id.as_uuid(),
            recording_id: r.recording_id.map(|id| id.as_uuid()),
            segment_id: r.segment_id.map(|id| id.as_uuid()),
            identity_id: r.identity_id.as_uuid(),
            enrollment_id: r.enrollment_id.as_uuid(),
            identity_name: m.identity_name,
            similarity: r.similarity,
            occurred_at: r.occurred_at,
            bbox: r.bbox,
        }
    }
}

impl FaceMatch {
    /// Present a bus event; its envelope carries the persisted row's id.
    #[must_use]
    pub fn from_event(id: EventId, occurred_at: Timestamp, m: FaceMatchEvent) -> Self {
        Self {
            id: id.as_uuid(),
            camera_id: m.camera_id.as_uuid(),
            recording_id: m.recording_id.map(|r| r.as_uuid()),
            segment_id: m.segment_id.map(|s| s.as_uuid()),
            identity_id: m.identity_id.as_uuid(),
            enrollment_id: m.enrollment_id.as_uuid(),
            identity_name: m.identity_name,
            similarity: m.similarity,
            occurred_at,
            bbox: m.bbox,
        }
    }
}

/// What is known about whose face was seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema, kynos::ParamValue)]
#[serde(rename_all = "snake_case")]
pub enum FaceLabel {
    /// An enrolled person's: several frames agree and none says otherwise.
    Known,
    /// Nobody enrolled, by as many frames.
    Unknown,
    /// Too poor a view, too few frames, or frames that disagree.
    CantTell,
}

impl From<falcon_core::FaceLabel> for FaceLabel {
    fn from(label: falcon_core::FaceLabel) -> Self {
        match label {
            falcon_core::FaceLabel::Known => Self::Known,
            falcon_core::FaceLabel::Unknown => Self::Unknown,
            falcon_core::FaceLabel::CantTell => Self::CantTell,
        }
    }
}

impl From<FaceLabel> for falcon_core::FaceLabel {
    fn from(label: FaceLabel) -> Self {
        match label {
            FaceLabel::Known => Self::Known,
            FaceLabel::Unknown => Self::Unknown,
            FaceLabel::CantTell => Self::CantTell,
        }
    }
}

/// A person whose face was seen, recognised or not. Recorded when the face
/// is first seen, as `cant_tell`; the label is settled at most once.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct FaceSighting {
    pub id: Uuid,
    pub camera_id: Uuid,
    /// The footage it came from: a hint to resolve, never a guarantee the
    /// segment still exists, since retention may have deleted it.
    pub recording_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
    /// The review item open when the face was first seen. Later ones the
    /// person stayed in view for are found by filtering on them.
    pub review_item_id: Option<Uuid>,
    pub label: FaceLabel,
    /// Whose face it is, when `label` is `known`.
    pub identity_id: Option<Uuid>,
    pub identity_name: Option<String>,
    /// How sure the detector was that it is a face, 0 to 1.
    pub confidence: f32,
    /// When the face was first seen.
    pub occurred_at: Timestamp,
    /// `[x_min, y_min, x_max, y_max]` in source-frame pixels.
    pub bbox: [f32; 4],
}

impl From<FaceSeenEvent> for FaceSighting {
    fn from(seen: FaceSeenEvent) -> Self {
        Self::new(seen.sighting, seen.identity_name)
    }
}

impl From<falcon_db::FaceSightingWithIdentity> for FaceSighting {
    fn from(stored: falcon_db::FaceSightingWithIdentity) -> Self {
        Self::new(stored.sighting, stored.identity_name)
    }
}

impl FaceSighting {
    fn new(s: falcon_core::FaceSightingRow, identity_name: Option<String>) -> Self {
        Self {
            id: s.id.as_uuid(),
            camera_id: s.camera_id.as_uuid(),
            recording_id: s.recording_id.map(|id| id.as_uuid()),
            segment_id: s.segment_id.map(|id| id.as_uuid()),
            review_item_id: s.review_item_id.map(|id| id.as_uuid()),
            label: s.label.into(),
            identity_id: s.identity_id.map(|id| id.as_uuid()),
            identity_name,
            confidence: s.confidence,
            occurred_at: s.occurred_at,
            bbox: s.bbox,
        }
    }
}

/// A face kept because nobody was recognised by it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct UnassignedFace {
    pub id: Uuid,
    /// The sighting it is the best view of.
    pub sighting_id: Uuid,
    pub camera_id: Uuid,
    pub seen_at: Timestamp,
}

impl From<falcon_core::UnassignedFace> for UnassignedFace {
    fn from(face: falcon_core::UnassignedFace) -> Self {
        Self {
            id: face.id.as_uuid(),
            sighting_id: face.sighting_id.as_uuid(),
            camera_id: face.camera_id.as_uuid(),
            seen_at: face.seen_at,
        }
    }
}

/// Kept faces that look alike, and may be one person's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct UnassignedFaceGroup {
    /// Newest first; at least one.
    pub faces: Vec<UnassignedFace>,
}

/// Kept faces of one person to enroll, into an existing identity or a new
/// one.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct AssignFaces {
    /// The identity to add the faces to. Absent creates a new identity named
    /// `name`.
    pub identity_id: Option<Uuid>,
    /// The new identity's name; ignored with `identity_id`.
    pub name: Option<String>,
    /// 1 to 10 kept faces.
    pub face_ids: Vec<Uuid>,
}

/// Photos of one person to enroll, for an existing identity or a new one.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct EnrollFace {
    /// The identity to add the photos to. Absent creates a new identity
    /// named `name`.
    pub identity_id: Option<Uuid>,
    /// The new identity's name; ignored with `identity_id`.
    pub name: String,
    /// 1 to 10 JPEG or PNG files, each as standard base64 with padding, each
    /// showing the person's face and no other.
    pub photos: Vec<String>,
}

/// A face identity's new name, and its description in full: absent clears
/// it.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct RenameFaceIdentity {
    pub name: String,
    pub description: Option<String>,
}
