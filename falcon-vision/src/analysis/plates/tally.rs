//! What the reads of one vehicle's plate add up to (adr/0080).

use std::collections::HashMap;

/// Reads that may be spent on one vehicle, as a multiple of those that
/// settle it.
const PATIENCE: u32 = 8;

/// What is known of the plate's text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Finding {
    /// More reads could settle it.
    Open,
    /// The text just counted is the plate's. Holds the highest confidence
    /// it was read with.
    Agreed(f32),
    /// The reads keep contradicting each other.
    GaveUp,
}

/// One vehicle's reads, one at a time.
#[derive(Debug)]
pub(super) struct Tally {
    needed: u32,
    total: u32,
    /// How often each text was read, and its highest confidence.
    texts: HashMap<String, (u32, f32)>,
}

impl Tally {
    /// A tally that `needed` reads of one text settle.
    pub(super) fn new(needed: u32) -> Self {
        Self {
            needed: needed.max(1),
            total: 0,
            texts: HashMap::new(),
        }
    }

    /// Count one read. A text is agreed on once it was read often enough and
    /// more often than all others together, so at most one ever is.
    pub(super) fn count(&mut self, text: &str, confidence: f32) -> Finding {
        self.total = self.total.saturating_add(1);
        let (reads, best) = self.texts.entry(text.to_owned()).or_insert((0, 0.0));
        *reads = reads.saturating_add(1);
        *best = best.max(confidence);
        if *reads >= self.needed && *reads > self.total - *reads {
            Finding::Agreed(*best)
        } else if self.total >= self.needed.saturating_mul(PATIENCE) {
            Finding::GaveUp
        } else {
            Finding::Open
        }
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// A text is agreed on exactly when it was read `needed` times and
        /// outnumbers all others, and nothing stays open for ever.
        #[test]
        fn only_a_majority_that_was_read_often_enough_settles_it(
            reads in prop::collection::vec((0usize..3, 0.5f32..1.0), 1..200),
            needed in 1u32..6,
        ) {
            let texts = ["AB12CDE", "A812CDE", "AB12CD"];
            let mut tally = Tally::new(needed);
            for (i, (text, confidence)) in reads.iter().enumerate() {
                let so_far = &reads[..=i];
                let same: Vec<f32> = so_far
                    .iter()
                    .filter(|(t, _)| t == text)
                    .map(|(_, c)| *c)
                    .collect();
                let agreed = same.len() >= needed as usize && same.len() * 2 > so_far.len();
                match tally.count(texts[*text], *confidence) {
                    Finding::Agreed(best) => {
                        prop_assert!(agreed);
                        prop_assert_eq!(best, same.iter().copied().fold(0.0, f32::max));
                        break;
                    }
                    Finding::GaveUp => {
                        prop_assert!(!agreed && so_far.len() == (needed * PATIENCE) as usize);
                        break;
                    }
                    Finding::Open => {
                        prop_assert!(!agreed && so_far.len() < (needed * PATIENCE) as usize);
                    }
                }
            }
        }
    }
}
