//! ByteTrack-lite: associate detections across frames so a stationary or
//! lingering object is one event, not one per frame (adr/0011).
//!
//! Association is ByteTrack's two stages without its Kalman filter:
//! high-confidence detections match tracks by IoU first, then
//! low-confidence ones may keep an already matched-before track alive but
//! never start one. A track is confirmed only once the median of its latest
//! scores reaches the high threshold (adr/0059), so neither one strong frame
//! nor a run of weak ones reports an object.
//!
//! What this tracker adds for region-gated inference is **coverage**:
//! inference only runs on regions, so a track is only counted as missed when
//! a region that was inferred covers it. The tracker also says where to look
//! ([`Tracker::looks`]): at every object still moving, and now and then at one
//! that has settled, confirmed or not. A parked car stays one live
//! track, neither inferred on every frame nor lost and re-detected as a new
//! event the next time something moves near it.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use super::frame::PixelRect;
use super::regions::{overlaps, rect_of};
use crate::detector::{BoundingBox, Detection};

/// Tuning for [`Tracker`].
#[derive(Debug, Clone)]
pub struct TrackerConfig {
    /// Detections at or above this confidence may start or match a track,
    /// and a track's median score must reach it to be confirmed.
    pub high_confidence: f32,
    /// Detections at or above this (and below `high_confidence`) may only
    /// match an existing track.
    pub low_confidence: f32,
    /// Minimum IoU between a track's box and a detection to associate them.
    pub match_iou: f32,
    /// Matches a new track needs before it can be confirmed and reported.
    /// Below 2 counts as 2: one frame is never enough.
    pub min_hits: u32,
    /// How many of a track's latest scores its median is taken over.
    pub score_window: usize,
    /// Covered frames a confirmed track may go unmatched before it is lost.
    pub max_misses: u32,
    /// A track not matched for this long is dropped even if never covered
    /// again: the object left without moving past a region, or the scene
    /// changed while the camera was down.
    pub max_age: Duration,
    /// IoU with where it settled at which a track has not moved.
    pub stationary_iou: f32,
    /// Matches in a row without moving after which a track is stationary,
    /// confirmed or not.
    pub stationary_hits: u32,
    /// Frames a stationary track goes unobserved before it is re-checked.
    pub recheck_frames: u32,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        Self {
            high_confidence: 0.5,
            low_confidence: 0.2,
            match_iou: 0.3,
            min_hits: 2,
            score_window: 10,
            max_misses: 5,
            max_age: Duration::from_secs(600),
            stationary_iou: 0.5,
            stationary_hits: 10,
            recheck_frames: 50,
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
    /// A track has the hits and the median score of a real object: a new
    /// object is present.
    Confirmed(Track),
    /// A confirmed track was lost or aged out.
    Lost(Track),
}

/// Where inference should look for tracked objects in one frame.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Looks {
    /// Objects to look for now.
    pub(crate) now: Vec<PixelRect>,
    /// Stationary objects due a re-check, most urgent first; one not looked
    /// at stays due.
    pub(crate) rechecks: Vec<PixelRect>,
}

/// What the tracker remembers of a live track beyond [`Track`].
#[derive(Debug)]
struct History {
    /// The latest scores, oldest first.
    scores: VecDeque<f32>,
    /// Where the object was when it last moved.
    settled: BoundingBox,
    /// Matches in a row since then.
    still_hits: u32,
    /// Frames since a region that was inferred covered it.
    unobserved: u32,
    /// The frame that confirmed the track.
    confirmed_at: Option<Duration>,
}

impl History {
    fn new(det: &Detection) -> Self {
        Self {
            scores: VecDeque::from([det.confidence]),
            settled: det.bbox,
            still_hits: 0,
            unobserved: 0,
            confirmed_at: None,
        }
    }

    fn matched(&mut self, det: &Detection, config: &TrackerConfig) {
        self.scores.push_back(det.confidence);
        while self.scores.len() > config.score_window.max(1) {
            self.scores.pop_front();
        }
        if self.settled.iou(&det.bbox) >= config.stationary_iou {
            self.still_hits = self.still_hits.saturating_add(1);
        } else {
            self.settled = det.bbox;
            self.still_hits = 0;
        }
    }

    /// The lower median of the latest scores: at least half of them reach
    /// it, so of two, both do.
    fn median_score(&self) -> f32 {
        let mut scores: Vec<f32> = self.scores.iter().copied().collect();
        scores.sort_by(f32::total_cmp);
        let middle = scores.len().saturating_sub(1) / 2;
        scores.get(middle).copied().unwrap_or(0.0)
    }
}

/// Multi-object tracker for one camera.
#[derive(Debug)]
pub struct Tracker {
    config: TrackerConfig,
    tracks: Vec<Track>,
    /// By track id, one per live track.
    histories: HashMap<u64, History>,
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
            histories: HashMap::new(),
            next_id: 1,
        }
    }

    /// Live tracks, confirmed or not.
    #[must_use]
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// How confident the detection that last matched `track` was. The
    /// track's own confidence is its highest ever.
    pub(crate) fn last_score(&self, track: &Track) -> f32 {
        self.histories
            .get(&track.id)
            .and_then(|h| h.scores.back())
            .copied()
            .unwrap_or(0.0)
    }

    /// Whether a track has stopped moving. One not confirmed can too, or a
    /// still object that never scores well enough would be looked for on
    /// every frame.
    fn is_stationary(&self, track: &Track) -> bool {
        self.histories
            .get(&track.id)
            .is_some_and(|h| h.still_hits >= self.config.stationary_hits)
    }

    /// Where to look for the tracked objects in the next frame, given where
    /// it has `motion`. Call it once per frame that could be inferred: a
    /// stationary object's re-check counts these calls.
    pub(crate) fn looks(&mut self, motion: &[PixelRect]) -> Looks {
        for history in self.histories.values_mut() {
            history.unobserved = history.unobserved.saturating_add(1);
        }
        let mut looks = Looks::default();
        let mut due = Vec::new();
        for track in &self.tracks {
            let rect = rect_of(&track.bbox);
            if !self.is_stationary(track) || motion.iter().any(|m| overlaps(m, &rect)) {
                looks.now.push(rect);
                continue;
            }
            let unobserved = self.histories.get(&track.id).map_or(0, |h| h.unobserved);
            if track.misses > 0 || unobserved >= self.config.recheck_frames {
                due.push((track.misses > 0, unobserved, rect));
            }
        }
        due.sort_by_key(|(missed, unobserved, _)| std::cmp::Reverse((*missed, *unobserved)));
        looks.rechecks = due.into_iter().map(|(.., rect)| rect).collect();
        looks
    }

    /// The confirmed tracks matched at `pts`, each with whether it shows
    /// activity, given where that frame had `motion`. A stationary object
    /// that nothing moved over was only re-checked, which is no activity,
    /// except in the frame that confirms it (adr/0059).
    pub(crate) fn sightings<'a>(
        &'a self,
        pts: Duration,
        motion: &'a [PixelRect],
    ) -> impl Iterator<Item = (&'a Track, bool)> {
        self.tracks
            .iter()
            .filter(move |t| t.confirmed && t.last_seen == pts)
            .map(move |t| {
                let confirmed_at = self.histories.get(&t.id).and_then(|h| h.confirmed_at);
                let active = confirmed_at == Some(pts)
                    || !self.is_stationary(t)
                    || motion.iter().any(|m| overlaps(m, &rect_of(&t.bbox)));
                (t, active)
            })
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
        let unmatched_high = self.associate(&high, &mut matched, pts, &mut events);
        // Stage two: weak detections may only extend tracks seen before.
        let _ = self.associate(&low, &mut matched, pts, &mut events);

        // Misses: only tracks a covered region could have observed.
        let mut kept = Vec::with_capacity(self.tracks.len());
        for (track, was_matched) in self.tracks.drain(..).zip(matched) {
            let mut track = track;
            let observed = centre_in(&track.bbox, covered);
            if (was_matched || observed)
                && let Some(history) = self.histories.get_mut(&track.id)
            {
                history.unobserved = 0;
            }
            if !was_matched && observed {
                track.misses += 1;
                let lost = if track.confirmed {
                    track.misses > self.config.max_misses
                } else {
                    // An unconfirmed track that misses was a false start.
                    true
                };
                if lost {
                    self.histories.remove(&track.id);
                    if track.confirmed {
                        events.push(TrackEvent::Lost(track));
                    }
                    continue;
                }
            }
            if pts.saturating_sub(track.last_seen) > self.config.max_age {
                self.histories.remove(&track.id);
                if track.confirmed {
                    events.push(TrackEvent::Lost(track));
                }
                continue;
            }
            kept.push(track);
        }
        self.tracks = kept;

        for det in unmatched_high {
            self.histories.insert(self.next_id, History::new(det));
            self.tracks.push(Track {
                id: self.next_id,
                label: det.label.clone(),
                bbox: det.bbox,
                confidence: det.confidence,
                hits: 1,
                misses: 0,
                confirmed: false,
                first_seen: pts,
                last_seen: pts,
            });
            self.next_id += 1;
        }
        events
    }

    /// Greedily match `detections` to unmatched tracks of the same label by
    /// descending IoU. Returns the detections left unmatched.
    fn associate<'d>(
        &mut self,
        detections: &[&'d Detection],
        matched: &mut [bool],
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
            let Some(history) = self.histories.get_mut(&track.id) else {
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
            history.matched(det, &self.config);
            if !track.confirmed
                && track.hits >= self.config.min_hits.max(2)
                && history.median_score() >= self.config.high_confidence
            {
                track.confirmed = true;
                history.confirmed_at = Some(pts);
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
