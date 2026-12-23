//! Review items (adr/0038): one camera's tracked objects grouped into one
//! event.
//!
//! An item opens with the first confirmed object, takes every confirmed
//! object seen while it is open, and closes once none has been seen for the
//! review gap. It is an alert once any of its objects counts in a zone, or
//! from the start on a camera without zones, and never goes back to a
//! detection. An object that stands still with nothing moving over it is not
//! seen, or it would hold the item open for as long as it stays, unless it
//! counts in a zone it has not counted in since it was last active
//! (adr/0059). This module only decides; the analyzer persists every row it
//! hands back.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use falcon_core::{CameraId, RecordingId, ReviewItemId, ReviewItemRow, ReviewSeverity, SegmentId};
use jiff::Timestamp;

/// One confirmed object matched in the frame just analysed.
#[derive(Debug, Clone, PartialEq)]
pub struct SeenObject {
    /// The object's [`Track::id`](super::Track::id).
    pub track_id: u64,
    pub label: String,
    /// The track's best confidence so far.
    pub score: f32,
    /// The zones it counts in now.
    pub zones: Vec<String>,
    /// Whether it moved, had motion over it or was just confirmed, rather
    /// than only being re-checked where it stands.
    pub active: bool,
}

/// The footage being recorded, linked from a newly opened item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReviewFootage {
    pub recording_id: Option<RecordingId>,
    pub segment_id: Option<SegmentId>,
}

/// How far a label's best score must rise above the one last written for the
/// item to be written again. Every write is also an event, so this bounds
/// what a slowly approaching object costs; the closing row has the exact
/// score.
const SCORE_STEP: f32 = 0.1;

/// The open item of one camera.
#[derive(Debug)]
struct Open {
    /// The item as last handed back.
    row: ReviewItemRow,
    /// Each label's best score so far.
    scores: BTreeMap<String, f32>,
    zones: BTreeSet<String>,
    last_seen: Timestamp,
}

/// Groups one camera's objects into review items.
#[derive(Debug)]
pub struct ReviewGrouper {
    camera_id: CameraId,
    gap: Duration,
    /// Every confirmed object is an alert: the camera has no zones.
    alert_on_sight: bool,
    open: Option<Open>,
    /// The zones each object has counted in since it was last active, by
    /// track id.
    counted: HashMap<u64, BTreeSet<String>>,
}

impl ReviewGrouper {
    #[must_use]
    pub fn new(camera_id: CameraId, gap: Duration, has_zones: bool) -> Self {
        Self {
            camera_id,
            gap,
            alert_on_sight: !has_zones,
            open: None,
            counted: HashMap::new(),
        }
    }

    /// Whether `object` is seen, for the item: it is active, or it counts in
    /// a zone it has not counted in since it was. Each zone passes once, so
    /// a still object at a zone's edge cannot hold the item open.
    fn is_seen(&mut self, object: &SeenObject) -> bool {
        let counted = self.counted.entry(object.track_id).or_default();
        if object.active {
            counted.clear();
        }
        let before = counted.len();
        counted.extend(object.zones.iter().cloned());
        object.active || counted.len() > before
    }

    /// Drop what is known about a track that was lost.
    pub fn forget(&mut self, track_id: u64) {
        self.counted.remove(&track_id);
    }

    /// The open item's id.
    #[must_use]
    pub fn current(&self) -> Option<ReviewItemId> {
        self.open.as_ref().map(|o| o.row.id)
    }

    /// Fold the objects matched at `now` into the open item, passing over
    /// those only re-checked, and opening one when none is open (or the open
    /// one has gone quiet past the gap, which closes it first). Returns every
    /// row whose state changed, oldest first: a closed item, then the open
    /// one when it is new or grew.
    pub fn observe(
        &mut self,
        now: Timestamp,
        seen: &[SeenObject],
        footage: ReviewFootage,
    ) -> Vec<ReviewItemRow> {
        let mut changed = self.tick(now);
        let seen: Vec<&SeenObject> = seen.iter().filter(|o| self.is_seen(o)).collect();
        if seen.is_empty() {
            return changed;
        }
        let mut grew = false;
        let open = self.open.get_or_insert_with(|| {
            grew = true;
            Open {
                row: ReviewItemRow {
                    id: ReviewItemId::new(),
                    camera_id: self.camera_id,
                    severity: ReviewSeverity::Detection,
                    started_at: now,
                    ended_at: None,
                    labels: Vec::new(),
                    label_scores: BTreeMap::new(),
                    zones: Vec::new(),
                    recording_id: footage.recording_id,
                    segment_id: footage.segment_id,
                    acknowledged_at: None,
                    bookmarked_at: None,
                    false_positive_at: None,
                },
                scores: BTreeMap::new(),
                zones: BTreeSet::new(),
                last_seen: now,
            }
        });
        open.last_seen = now;
        for object in seen {
            let best = open.scores.entry(object.label.clone()).or_insert(0.0);
            *best = best.max(object.score);
            grew |= open
                .row
                .label_scores
                .get(&object.label)
                .is_none_or(|written| *best >= written + SCORE_STEP);
            for zone in &object.zones {
                grew |= open.zones.insert(zone.clone());
            }
        }
        let alert = self.alert_on_sight || !open.zones.is_empty();
        if alert && open.row.severity != ReviewSeverity::Alert {
            open.row.severity = ReviewSeverity::Alert;
            grew = true;
        }
        if grew {
            open.row.labels = open.scores.keys().cloned().collect();
            open.row.label_scores = open.scores.clone();
            open.row.zones = open.zones.iter().cloned().collect();
            changed.push(open.row.clone());
        }
        changed
    }

    /// Close the open item if nothing has been seen for the gap by `now`.
    pub fn tick(&mut self, now: Timestamp) -> Vec<ReviewItemRow> {
        let quiet = self.open.as_ref().is_some_and(|o| {
            now.duration_since(o.last_seen).as_secs_f64().max(0.0) >= self.gap.as_secs_f64()
        });
        if quiet { self.close() } else { Vec::new() }
    }

    /// Close the open item now: analysis is stopping.
    pub fn close(&mut self) -> Vec<ReviewItemRow> {
        self.open
            .take()
            .map(|open| {
                let mut row = open.row;
                row.ended_at = Some(open.last_seen);
                row.label_scores = open.scores;
                row
            })
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests;
