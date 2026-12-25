//! Analysis records: the detections, sound events and face matches the
//! vision subsystem produces, and the face gallery it matches against.
//!
//! They live here rather than in `falcon-db` because they cross a subsystem
//! boundary: `falcon-vision` writes them through the [`crate::DetectionSink`]
//! port and reads the gallery through [`crate::FaceGallery`], and
//! `falcon-db` persists them (adr/0029-crate-topology.pkl). Each mirrors one
//! table row in shape and uses the typed IDs so a caller cannot, e.g., pass a
//! `RecordingId` where a `SegmentId` is expected.
//!
//! Review items (adr/0038) cross the same boundary through
//! [`crate::ReviewSink`].

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    CameraId, EventId, FaceEnrollmentId, FaceIdentityId, FaceSightingId, RecordingId, ReviewItemId,
    SegmentId, StillId, UnassignedFaceId,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectionEventRow {
    pub id: EventId,
    pub camera_id: CameraId,
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    pub occurred_at: Timestamp,
    pub label: String,
    pub confidence: f32,
    pub bbox: [f32; 4],
    pub acknowledged_at: Option<Timestamp>,
    /// The review item this detection was reported under (adr/0038), or
    /// `None` for detections from a pipeline that groups none.
    pub review_item_id: Option<ReviewItemId>,
    /// The text of a licence plate (adr/0080), on a
    /// [`Self::LICENSE_PLATE`] row and no other. A row that has it is
    /// deleted with the footage it was read from.
    pub plate: Option<String>,
}

impl DetectionEventRow {
    /// The label of a plate that was read.
    pub const LICENSE_PLATE: &str = "license_plate";
}

/// How much attention a review item asks for (adr/0038).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewSeverity {
    /// At least one of its objects counted in a zone, or the camera has no
    /// zones.
    Alert,
    /// Objects were tracked, but none counted in a zone.
    Detection,
}

impl ReviewSeverity {
    /// The stored and wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Alert => "alert",
            Self::Detection => "detection",
        }
    }

    /// The inverse of [`Self::as_str`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "alert" => Some(Self::Alert),
            "detection" => Some(Self::Detection),
            _ => None,
        }
    }
}

/// One review item: the tracked objects of one camera grouped into one
/// event (adr/0038). Analysis writes everything up to `zones`; the three
/// marks are a reviewer's, written only through the API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewItemRow {
    pub id: ReviewItemId,
    pub camera_id: CameraId,
    pub severity: ReviewSeverity,
    /// When its first object was confirmed.
    pub started_at: Timestamp,
    /// When its last object was last seen; `None` while it is open.
    pub ended_at: Option<Timestamp>,
    /// Every label tracked in it, sorted and unique.
    pub labels: Vec<String>,
    /// The best confidence a track of each of `labels` had. A label absent
    /// here has none on record, as in events journaled before scores were.
    #[serde(default)]
    pub label_scores: BTreeMap<String, f32>,
    /// Every zone an object of it counted in, sorted and unique.
    pub zones: Vec<String>,
    /// The footage being recorded when it opened, as a hint like a
    /// detection's.
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    pub acknowledged_at: Option<Timestamp>,
    pub bookmarked_at: Option<Timestamp>,
    pub false_positive_at: Option<Timestamp>,
}

/// What analysis saw of one camera in one bucket of time (adr/0070).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActivityBucketRow {
    pub camera_id: CameraId,
    /// When the bucket starts: a multiple of [`Self::SECONDS`] since the
    /// Unix epoch.
    pub started_at: Timestamp,
    /// The largest share of the unmasked frame that moved in any one frame,
    /// 0 to 1.
    pub motion_area: f32,
    /// The labels of the objects active in it, sorted and unique.
    pub labels: Vec<String>,
}

impl ActivityBucketRow {
    /// How long a stored bucket is.
    pub const SECONDS: u32 = 10;

    /// The bucket `at` falls in, counted from the Unix epoch.
    #[must_use]
    pub fn index(at: Timestamp) -> i64 {
        let bucket = i128::from(Self::SECONDS) * 1_000_000_000;
        // A timestamp's seconds fit an `i64`, so a tenth of them do.
        i64::try_from(at.as_nanosecond().div_euclid(bucket)).unwrap_or(i64::MAX)
    }

    /// The last bucket that starts before `end`: the one an exclusive end
    /// closes.
    #[must_use]
    pub fn last_index(end: Timestamp) -> i64 {
        let index = Self::index(end);
        if Self::start(index) < end {
            index
        } else {
            index - 1
        }
    }

    /// When bucket `index` starts, held to the range of a timestamp.
    #[must_use]
    pub fn start(index: i64) -> Timestamp {
        let second = index.saturating_mul(i64::from(Self::SECONDS));
        Timestamp::from_second(second).unwrap_or(if index < 0 {
            Timestamp::MIN
        } else {
            Timestamp::MAX
        })
    }
}

/// What a still frame shows (adr/0065).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StillKind {
    /// The whole frame a review item opened on.
    Snapshot,
    /// The best view of an object a review item tracked.
    Thumbnail,
    /// A sheet of small frames for scrubbing the timeline.
    Preview,
}

impl StillKind {
    /// The stored and wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::Thumbnail => "thumbnail",
            Self::Preview => "preview",
        }
    }

    /// The inverse of [`Self::as_str`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "snapshot" => Some(Self::Snapshot),
            "thumbnail" => Some(Self::Thumbnail),
            "preview" => Some(Self::Preview),
            _ => None,
        }
    }
}

/// How a preview sheet is cut up: tiles of one size, row by row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewTiles {
    pub columns: u32,
    /// One tile's size in pixels.
    pub width: u32,
    pub height: u32,
    /// Each tile's time in milliseconds after the sheet's `started_at`,
    /// rising; as many entries as there are tiles.
    pub offsets_ms: Vec<u32>,
}

/// One stored JPEG still (adr/0065), cut from a frame analysis decoded with
/// the camera's masks applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StillRow {
    pub id: StillId,
    pub camera_id: CameraId,
    pub kind: StillKind,
    /// The item it shows; `None` for a preview.
    pub review_item_id: Option<ReviewItemId>,
    /// The thumbnail's object; `None` for the other kinds.
    pub label: Option<String>,
    /// When its frame was received, or a preview's first.
    pub started_at: Timestamp,
    /// When a preview's last frame was received; `started_at` otherwise.
    pub ended_at: Timestamp,
    /// The JPEG's size in pixels.
    pub width: u32,
    pub height: u32,
    /// `Some` for a preview.
    pub tiles: Option<PreviewTiles>,
    pub storage_key: String,
    /// The JPEG's length, before it is sealed.
    pub size_bytes: u64,
}

impl StillRow {
    /// Where a camera's still is stored. Outside `cameras/`, which holds
    /// footage only: the orphan sweep deletes what it does not know there.
    #[must_use]
    pub fn key(camera_id: CameraId, id: StillId) -> String {
        format!("stills/{camera_id}/{id}.jpg")
    }
}

/// One classified sound event (db/schema.md migration 0005). Mirrors the
/// `audio_events` table 1:1 — `detection_events`' structural twin without
/// the bbox columns. `label` holds an [`crate::AudioClass`] snake_case
/// name; validity is enforced by the writer, not `CHECK` (D5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioEventRow {
    pub id: EventId,
    pub camera_id: CameraId,
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    pub occurred_at: Timestamp,
    pub label: String,
    pub confidence: f32,
    pub acknowledged_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceIdentity {
    pub id: FaceIdentityId,
    pub name: String,
    pub description: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceEnrollment {
    pub id: FaceEnrollmentId,
    pub identity_id: FaceIdentityId,
    /// Length 512 (f32 little-endian on disk, owned `Vec<f32>` in memory).
    pub embedding: Vec<f32>,
    pub source_storage_key: Option<String>,
    pub created_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceMatchRow {
    pub id: EventId,
    pub camera_id: CameraId,
    /// The recording and segment being written when this face was matched,
    /// or `None` when the camera was not recording (or the analyzer had no
    /// cursor). A hint to resolve, not a guarantee the row still exists —
    /// retention deletes segments while their events remain.
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    /// The camera's review item open when the face matched, if any: what
    /// makes the item findable by who was in it (adr/0069).
    pub review_item_id: Option<ReviewItemId>,
    pub identity_id: FaceIdentityId,
    pub enrollment_id: FaceEnrollmentId,
    pub occurred_at: Timestamp,
    pub similarity: f32,
    pub bbox: [f32; 4],
    pub acknowledged_at: Option<Timestamp>,
}

/// What is known about whose face was seen (adr/0074).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaceLabel {
    /// An enrolled person's, by several frames and none against.
    Known,
    /// Nobody enrolled, by as many.
    Unknown,
    /// Neither: too poor a view, too few frames or frames that disagree.
    CantTell,
}

impl FaceLabel {
    /// The stored and wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Known => "known",
            Self::Unknown => "unknown",
            Self::CantTell => "cant_tell",
        }
    }

    /// The inverse of [`Self::as_str`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "known" => Some(Self::Known),
            "unknown" => Some(Self::Unknown),
            "cant_tell" => Some(Self::CantTell),
            _ => None,
        }
    }
}

/// One tracked person's face having been seen (adr/0074), recognised or
/// not. It holds nothing the face could be recognised by.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceSightingRow {
    pub id: FaceSightingId,
    pub camera_id: CameraId,
    /// The footage being recorded when the face was first seen, as a hint
    /// like a detection's.
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
    /// The camera's review item open when the face was first seen, if any.
    pub review_item_id: Option<ReviewItemId>,
    /// When the face was first seen.
    pub occurred_at: Timestamp,
    pub label: FaceLabel,
    /// Whose it is; `Some` exactly when `label` is [`FaceLabel::Known`].
    pub identity_id: Option<FaceIdentityId>,
    /// The detector's, that it is a face.
    pub confidence: f32,
    pub bbox: [f32; 4],
}

/// A face kept so that somebody may be enrolled from it later (adr/0074).
#[derive(Debug, Clone, PartialEq)]
pub struct UnassignedFace {
    pub id: UnassignedFaceId,
    /// The sighting it is the best view of.
    pub sighting_id: FaceSightingId,
    pub camera_id: CameraId,
    pub seen_at: Timestamp,
    pub embedding: Vec<f32>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// Buckets tile time: an instant is in the one it indexes and in no
        /// other, on either side of the epoch.
        #[test]
        fn a_bucket_holds_the_instants_it_indexes(
            second in -10_000_000_000i64..10_000_000_000,
            nanosecond in 0i32..1_000_000_000,
        ) {
            let at = Timestamp::from_second(second).unwrap()
                + jiff::SignedDuration::new(0, nanosecond);
            let index = ActivityBucketRow::index(at);
            prop_assert!(ActivityBucketRow::start(index) <= at);
            prop_assert!(at < ActivityBucketRow::start(index + 1));
        }

        /// An exclusive end belongs to the bucket before it when it is on a
        /// boundary, and to its own otherwise.
        #[test]
        fn an_exclusive_end_closes_the_bucket_before_it(index in -1_000_000i64..1_000_000) {
            let start = ActivityBucketRow::start(index);
            prop_assert_eq!(ActivityBucketRow::last_index(start), index - 1);
            let inside = start + jiff::SignedDuration::from_nanos(1);
            prop_assert_eq!(ActivityBucketRow::last_index(inside), index);
        }
    }

    #[test]
    fn the_ends_of_time_have_a_bucket() {
        for at in [Timestamp::MIN, Timestamp::MAX] {
            let index = ActivityBucketRow::index(at);
            assert!(ActivityBucketRow::start(index) <= at);
            assert!(at <= ActivityBucketRow::start(index + 1));
        }
    }
}
