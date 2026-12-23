//! ByteTrack-lite: associate detections across frames so a stationary or
//! lingering object is one event, not one per frame (adr/0011).
//!
//! Association is ByteTrack's two stages without its Kalman filter:
//! high-confidence detections match tracks by IoU first, then
//! low-confidence ones may keep an already matched-before track alive but
//! never start one. What this tracker adds for motion-gated inference is
//! **coverage**: inference only runs on motion regions, so a track is only
//! counted as missed when a region that was inferred covers it. A parked car
//! that stops moving produces no motion, no inference and therefore no
//! misses; it stays one live track instead of being lost and re-detected as
//! a new event the next time something moves near it.

use std::time::Duration;

use crate::detector::{BoundingBox, Detection};

/// Tuning for [`Tracker`].
#[derive(Debug, Clone)]
pub struct TrackerConfig {
    /// Detections at or above this confidence may start or match a track.
    pub high_confidence: f32,
    /// Detections at or above this (and below `high_confidence`) may only
    /// match an existing track.
    pub low_confidence: f32,
    /// Minimum IoU between a track's box and a detection to associate them.
    pub match_iou: f32,
    /// Matches a new track needs before it is confirmed and reported.
    pub min_hits: u32,
    /// Covered frames a confirmed track may go unmatched before it is lost.
    pub max_misses: u32,
    /// A track not matched for this long is dropped even if never covered
    /// again: the object left without moving past a region, or the scene
    /// changed while the camera was down.
    pub max_age: Duration,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        Self {
            high_confidence: 0.5,
            low_confidence: 0.2,
            match_iou: 0.3,
            min_hits: 2,
            max_misses: 5,
            max_age: Duration::from_secs(600),
        }
    }
}

/// One object followed across frames.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    /// Unique within the tracker's lifetime.
    pub id: u64,
    pub label: String,
    /// The latest matched box.
    pub bbox: BoundingBox,
    /// The highest confidence any match had.
    pub confidence: f32,
    pub hits: u32,
    pub misses: u32,
    pub confirmed: bool,
    pub first_seen: Duration,
    pub last_seen: Duration,
}

/// What an update changed.
#[derive(Debug, Clone, PartialEq)]
pub enum TrackEvent {
    /// A track reached `min_hits`: a new object is present.
    Confirmed(Track),
    /// A confirmed track was lost or aged out.
    Lost(Track),
}

/// Multi-object tracker for one camera.
#[derive(Debug)]
pub struct Tracker {
    config: TrackerConfig,
    tracks: Vec<Track>,
    next_id: u64,
}

fn centre_in(bbox: &BoundingBox, regions: &[BoundingBox]) -> bool {
    let (cx, cy) = ((bbox.xmin + bbox.xmax) / 2.0, (bbox.ymin + bbox.ymax) / 2.0);
    regions
        .iter()
        .any(|r| cx >= r.xmin && cx <= r.xmax && cy >= r.ymin && cy <= r.ymax)
}

impl Tracker {
    #[must_use]
    pub fn new(config: TrackerConfig) -> Self {
        Self {
            config,
            tracks: Vec::new(),
            next_id: 1,
        }
    }

    /// Live tracks, confirmed or not.
    #[must_use]
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Fold one inference result into the tracks. `covered` are the regions
    /// inference ran on, in the same coordinates as the detections; only
    /// tracks whose centre lies in one can be missed.
    pub fn update(
        &mut self,
        pts: Duration,
        covered: &[BoundingBox],
        detections: &[Detection],
    ) -> Vec<TrackEvent> {
        let mut events = Vec::new();
        let high: Vec<&Detection> = detections
            .iter()
            .filter(|d| d.confidence >= self.config.high_confidence)
            .collect();
        let low: Vec<&Detection> = detections
            .iter()
            .filter(|d| {
                d.confidence >= self.config.low_confidence
                    && d.confidence < self.config.high_confidence
            })
            .collect();

        let mut matched = vec![false; self.tracks.len()];
        let unmatched_high = self.associate(&high, &mut matched, true, pts, &mut events);
        // Stage two: weak detections may only extend tracks seen before.
        let _ = self.associate(&low, &mut matched, false, pts, &mut events);

        // Misses: only tracks a covered region could have observed.
        let mut kept = Vec::with_capacity(self.tracks.len());
        for (track, was_matched) in self.tracks.drain(..).zip(matched) {
            let mut track = track;
            if !was_matched && centre_in(&track.bbox, covered) {
                track.misses += 1;
                let lost = if track.confirmed {
                    track.misses > self.config.max_misses
                } else {
                    // An unconfirmed track that misses was a false start.
                    true
                };
                if lost {
                    if track.confirmed {
                        events.push(TrackEvent::Lost(track));
                    }
                    continue;
                }
            }
            if pts.saturating_sub(track.last_seen) > self.config.max_age {
                if track.confirmed {
                    events.push(TrackEvent::Lost(track));
                }
                continue;
            }
            kept.push(track);
        }
        self.tracks = kept;

        for det in unmatched_high {
            let mut track = Track {
                id: self.next_id,
                label: det.label.clone(),
                bbox: det.bbox,
                confidence: det.confidence,
                hits: 1,
                misses: 0,
                confirmed: false,
                first_seen: pts,
                last_seen: pts,
            };
            self.next_id += 1;
            if self.config.min_hits <= 1 {
                track.confirmed = true;
                events.push(TrackEvent::Confirmed(track.clone()));
            }
            self.tracks.push(track);
        }
        events
    }

    /// Greedily match `detections` to unmatched tracks of the same label by
    /// descending IoU. Returns the detections left unmatched.
    fn associate<'d>(
        &mut self,
        detections: &[&'d Detection],
        matched: &mut [bool],
        confirm: bool,
        pts: Duration,
        events: &mut Vec<TrackEvent>,
    ) -> Vec<&'d Detection> {
        let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
        for (ti, track) in self.tracks.iter().enumerate() {
            if matched.get(ti).copied().unwrap_or(true) {
                continue;
            }
            for (di, det) in detections.iter().enumerate() {
                if det.label != track.label {
                    continue;
                }
                let iou = track.bbox.iou(&det.bbox);
                if iou >= self.config.match_iou {
                    pairs.push((iou, ti, di));
                }
            }
        }
        pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut used = vec![false; detections.len()];
        for (_, ti, di) in pairs {
            if matched.get(ti).copied().unwrap_or(true) || used.get(di).copied().unwrap_or(true) {
                continue;
            }
            let (Some(track), Some(det)) = (self.tracks.get_mut(ti), detections.get(di)) else {
                continue;
            };
            if let Some(m) = matched.get_mut(ti) {
                *m = true;
            }
            if let Some(u) = used.get_mut(di) {
                *u = true;
            }
            track.bbox = det.bbox;
            track.confidence = track.confidence.max(det.confidence);
            track.hits += 1;
            track.misses = 0;
            track.last_seen = pts;
            if confirm && !track.confirmed && track.hits >= self.config.min_hits {
                track.confirmed = true;
                events.push(TrackEvent::Confirmed(track.clone()));
            }
        }
        detections
            .iter()
            .zip(used)
            .filter(|(_, u)| !u)
            .map(|(d, _)| *d)
            .collect()
    }
}

#[cfg(test)]
mod tests;
