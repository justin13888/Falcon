//! What the frames of one tracked person add up to (adr/0074).

use crate::face::{FaceMatch, FaceVerdict};

/// Usable frames recognition may spend on one person, as a multiple of the
/// frames that settle it.
const PATIENCE: u32 = 3;

/// What is known about whose face it is.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Finding {
    /// More frames could settle it.
    Open,
    /// Enough frames name one person and none says otherwise. Holds the
    /// closest match.
    Known(FaceMatch),
    /// Enough frames are like nobody enrolled and none names anyone.
    Unknown,
    /// The frames contradict each other, or too many said nothing.
    GaveUp,
}

#[derive(Debug, Clone)]
enum Votes {
    None,
    /// The closest match to the one person named, and by how many frames.
    Person(FaceMatch, u32),
    Nobody(u32),
    Split,
}

/// One person's verdicts, a frame at a time.
#[derive(Debug, Clone)]
pub(super) struct Tally {
    needed: u32,
    frames: u32,
    votes: Votes,
}

impl Tally {
    /// A tally `needed` agreeing frames settle.
    pub(super) fn new(needed: u32) -> Self {
        Self {
            needed: needed.max(1),
            frames: 0,
            votes: Votes::None,
        }
    }

    /// Count one usable frame's verdict.
    pub(super) fn count(&mut self, verdict: FaceVerdict) -> Finding {
        self.frames = self.frames.saturating_add(1);
        self.votes = match (std::mem::replace(&mut self.votes, Votes::Split), verdict) {
            (votes, FaceVerdict::Unsure) => votes,
            (Votes::None, FaceVerdict::Match(found)) => Votes::Person(found, 1),
            (Votes::None, FaceVerdict::Stranger) => Votes::Nobody(1),
            (Votes::Person(best, n), FaceVerdict::Match(found))
                if best.identity_id == found.identity_id =>
            {
                let closer = if found.similarity > best.similarity {
                    found
                } else {
                    best
                };
                Votes::Person(closer, n + 1)
            }
            (Votes::Nobody(n), FaceVerdict::Stranger) => Votes::Nobody(n + 1),
            _ => Votes::Split,
        };
        match &self.votes {
            Votes::Person(best, n) if *n >= self.needed => Finding::Known(best.clone()),
            Votes::Nobody(n) if *n >= self.needed => Finding::Unknown,
            Votes::Split => Finding::GaveUp,
            _ if self.frames >= self.needed.saturating_mul(PATIENCE) => Finding::GaveUp,
            _ => Finding::Open,
        }
    }
}

#[cfg(test)]
mod tests {
    use falcon_core::{FaceEnrollmentId, FaceIdentityId};
    use proptest::prelude::*;

    use super::*;

    /// A frame that names person `n`, nobody, or cannot tell.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Frame {
        Person(usize, f32),
        Stranger,
        Unsure,
    }

    fn frame() -> impl Strategy<Value = Frame> {
        prop_oneof![
            4 => (0usize..2, 0.55f32..1.0).prop_map(|(n, s)| Frame::Person(n, s)),
            2 => Just(Frame::Stranger),
            2 => Just(Frame::Unsure),
        ]
    }

    proptest! {
        /// A name needs enough frames for that person and none against, a
        /// stranger as many for nobody and none for anyone, and nothing
        /// stays open for ever.
        #[test]
        fn only_undisputed_frames_settle_it(
            frames in prop::collection::vec(frame(), 1..40),
            needed in 1u32..6,
        ) {
            let people = [FaceIdentityId::new(), FaceIdentityId::new()];
            let mut tally = Tally::new(needed);
            for (i, frame) in frames.iter().enumerate() {
                let finding = tally.count(match frame {
                    Frame::Person(n, similarity) => FaceVerdict::Match(FaceMatch {
                        identity_id: people[*n],
                        enrollment_id: FaceEnrollmentId::new(),
                        similarity: *similarity,
                    }),
                    Frame::Stranger => FaceVerdict::Stranger,
                    Frame::Unsure => FaceVerdict::Unsure,
                });
                let so_far = &frames[..=i];
                let named = |who: usize| {
                    so_far
                        .iter()
                        .filter_map(move |f| match f {
                            Frame::Person(n, s) if *n == who => Some(*s),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                };
                let strangers = so_far.iter().filter(|f| **f == Frame::Stranger).count();
                let enough = |n: usize| n >= needed as usize;
                match &finding {
                    Finding::Known(found) => {
                        let who = people.iter().position(|p| *p == found.identity_id);
                        let who = who.expect("someone enrolled");
                        let own = named(who);
                        prop_assert!(enough(own.len()));
                        prop_assert!(strangers == 0 && named(1 - who).is_empty());
                        prop_assert_eq!(
                            found.similarity,
                            own.iter().copied().fold(0.0, f32::max)
                        );
                    }
                    Finding::Unknown => {
                        prop_assert!(enough(strangers));
                        prop_assert!(named(0).is_empty() && named(1).is_empty());
                    }
                    Finding::GaveUp => {
                        let sides = [strangers, named(0).len(), named(1).len()];
                        let split = sides.iter().filter(|n| **n > 0).count() > 1;
                        prop_assert!(split || so_far.len() >= (needed * PATIENCE) as usize);
                    }
                    Finding::Open => {
                        prop_assert!(so_far.len() < (needed * PATIENCE) as usize);
                        prop_assert!(!enough(strangers));
                    }
                }
                if finding != Finding::Open {
                    break;
                }
            }
        }
    }
}
