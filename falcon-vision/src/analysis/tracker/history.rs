//! What a track remembers of its matches and looks.

use std::collections::VecDeque;
use std::time::Duration;

use super::TrackerConfig;
use crate::analysis::frame::PixelRect;
use crate::detector::{BoundingBox, Detection};

/// Where inference should look for tracked objects in one frame.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Looks {
    /// Objects to look for now.
    pub(crate) now: Vec<PixelRect>,
    /// Stationary objects due a re-check, most urgent first; one not looked
    /// at stays due.
    pub(crate) rechecks: Vec<PixelRect>,
}

/// What the tracker remembers of a live track beyond [`Track`](super::Track).
#[derive(Debug)]
pub(super) struct History {
    /// The latest scores, oldest first.
    pub(super) scores: VecDeque<f32>,
    /// Where the object was when it last moved.
    settled: BoundingBox,
    /// Matches in a row since then.
    pub(super) still_hits: u32,
    /// Frames since a region that was inferred covered it.
    pub(super) unobserved: u32,
    /// The frame that confirmed the track.
    pub(super) confirmed_at: Option<Duration>,
}

impl History {
    pub(super) fn new(det: &Detection) -> Self {
        Self {
            scores: VecDeque::from([det.confidence]),
            settled: det.bbox,
            still_hits: 0,
            unobserved: 0,
            confirmed_at: None,
        }
    }

    pub(super) fn matched(&mut self, det: &Detection, config: &TrackerConfig) {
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
    pub(super) fn median_score(&self) -> f32 {
        let mut scores: Vec<f32> = self.scores.iter().copied().collect();
        scores.sort_by(f32::total_cmp);
        let middle = scores.len().saturating_sub(1) / 2;
        scores.get(middle).copied().unwrap_or(0.0)
    }
}
