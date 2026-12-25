//! Events searched in words (adr/0081).

use kynos::prelude::*;
use serde::{Deserialize, Serialize};

use super::Still;
use crate::context::EventMatch;

/// A thumbnail, and how well it matches what was searched for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct SearchMatch {
    /// The similarity of the picture and the text, from -1 to 1. It only
    /// ranks one search's matches: a good match is often no higher than 0.3,
    /// and the best one is returned even when nothing fits the text.
    pub score: f32,
    /// The thumbnail, whose `review_item_id` names its event.
    pub still: Still,
}

impl From<EventMatch> for SearchMatch {
    fn from(m: EventMatch) -> Self {
        Self {
            score: m.score,
            still: m.still.into(),
        }
    }
}
