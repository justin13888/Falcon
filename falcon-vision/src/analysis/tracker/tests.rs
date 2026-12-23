#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::HashSet;
use std::time::Duration;

use proptest::prelude::*;

use super::*;

fn bbox(x: f32, y: f32, side: f32) -> BoundingBox {
    BoundingBox {
        xmin: x,
        ymin: y,
        xmax: x + side,
        ymax: y + side,
    }
}

fn det(label: &str, confidence: f32, b: BoundingBox) -> Detection {
    Detection {
        label: label.to_string(),
        confidence,
        bbox: b,
    }
}

fn whole_frame() -> Vec<BoundingBox> {
    vec![bbox(0.0, 0.0, 10_000.0)]
}

fn at(frame: u64) -> Duration {
    Duration::from_millis(frame * 200)
}

fn confirmed(events: &[TrackEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, TrackEvent::Confirmed(_)))
        .count()
}

#[test]
fn a_steady_object_is_confirmed_once() {
    let mut t = Tracker::new(TrackerConfig::default());
    let mut total = 0;
    for f in 0..50 {
        let events = t.update(
            at(f),
            &whole_frame(),
            &[det("person", 0.8, bbox(100.0 + f as f32, 50.0, 80.0))],
        );
        total += confirmed(&events);
    }
    assert_eq!(total, 1);
    assert_eq!(t.tracks().len(), 1);
}

#[test]
fn confirmation_waits_for_min_hits() {
    let mut t = Tracker::new(TrackerConfig::default());
    let d = det("car", 0.9, bbox(10.0, 10.0, 50.0));
    assert_eq!(
        confirmed(&t.update(at(0), &whole_frame(), std::slice::from_ref(&d))),
        0
    );
    assert_eq!(confirmed(&t.update(at(1), &whole_frame(), &[d])), 1);
}

#[test]
fn a_one_frame_false_positive_never_confirms() {
    let mut t = Tracker::new(TrackerConfig::default());
    t.update(
        at(0),
        &whole_frame(),
        &[det("dog", 0.9, bbox(10.0, 10.0, 50.0))],
    );
    let events = t.update(at(1), &whole_frame(), &[]);
    assert!(events.is_empty());
    assert!(t.tracks().is_empty());
}

/// Not even a configuration asking for one hit confirms on one frame.
#[test]
fn one_hit_is_never_enough() {
    let mut t = Tracker::new(TrackerConfig {
        min_hits: 1,
        ..TrackerConfig::default()
    });
    let d = det("dog", 0.99, bbox(10.0, 10.0, 50.0));
    assert!(
        t.update(at(0), &whole_frame(), std::slice::from_ref(&d))
            .is_empty()
    );
    assert_eq!(confirmed(&t.update(at(1), &whole_frame(), &[d])), 1);
}

/// Feed one still object with these scores; the frame it is confirmed in.
fn confirmed_at(config: TrackerConfig, scores: &[f32]) -> Option<usize> {
    let mut t = Tracker::new(config);
    scores.iter().enumerate().position(|(f, score)| {
        let d = det("person", *score, bbox(10.0, 10.0, 50.0));
        confirmed(&t.update(at(f as u64), &whole_frame(), &[d])) > 0
    })
}

/// One strong frame among weak ones has the hits but not the median, so it
/// waits until at least half the scores in the window are strong.
#[test]
fn confirmation_waits_for_the_median_score() {
    let default = TrackerConfig::default;
    assert_eq!(confirmed_at(default(), &[0.6, 0.6]), Some(1));
    assert_eq!(confirmed_at(default(), &[0.9, 0.3, 0.3, 0.3, 0.3]), None);
    assert_eq!(confirmed_at(default(), &[0.9, 0.3, 0.9]), Some(2));
    assert_eq!(
        confirmed_at(default(), &[0.9, 0.3, 0.3, 0.3, 0.9, 0.9, 0.9]),
        Some(6)
    );
    // A shorter window forgets the weak start sooner.
    let short = TrackerConfig {
        score_window: 3,
        ..default()
    };
    assert_eq!(
        confirmed_at(short, &[0.9, 0.3, 0.3, 0.3, 0.9, 0.9, 0.9]),
        Some(5)
    );
}

/// How many confirmed tracks show activity in the frame at `pts`.
fn active(t: &Tracker, pts: Duration, motion: &[PixelRect]) -> usize {
    t.sightings(pts, motion).filter(|(_, a)| *a).count()
}

/// A tracker holding one confirmed, stationary car, after frame `at(11)`.
fn parked(config: TrackerConfig) -> (Tracker, Detection) {
    let mut t = Tracker::new(config);
    let car = det("car", 0.9, bbox(100.0, 100.0, 50.0));
    for f in 0..=11 {
        t.looks(&[]);
        t.update(at(f), &whole_frame(), std::slice::from_ref(&car));
    }
    assert!(t.tracks()[0].confirmed);
    (t, car)
}

const CAR: PixelRect = PixelRect {
    x: 100,
    y: 100,
    width: 50,
    height: 50,
};
const NEAR_CAR: PixelRect = PixelRect {
    x: 140,
    y: 140,
    width: 32,
    height: 32,
};
const AWAY: PixelRect = PixelRect {
    x: 400,
    y: 100,
    width: 32,
    height: 32,
};

/// A new detection is looked for again at once, and so is an object still
/// moving, with or without motion.
#[test]
fn unsettled_objects_are_looked_for_on_every_frame() {
    let mut t = Tracker::new(TrackerConfig::default());
    for f in 0..40 {
        let x = 100.0 + f as f32 * 10.0;
        t.update(
            at(f),
            &whole_frame(),
            &[det("person", 0.9, bbox(x, 50.0, 50.0))],
        );
        let looks = t.looks(&[]);
        assert_eq!(looks.now, vec![PixelRect::new(x as u32, 50, 50, 50)]);
        assert!(looks.rechecks.is_empty());
    }
}

/// A stationary object is re-checked every `recheck_frames` frames, and
/// stays due until a region covers it.
#[test]
fn a_stationary_object_is_rechecked_every_k_frames() {
    let config = TrackerConfig {
        recheck_frames: 5,
        ..TrackerConfig::default()
    };
    let (mut t, car) = parked(config);
    for round in 0..3u64 {
        for _ in 0..4 {
            assert_eq!(t.looks(&[AWAY]), Looks::default());
        }
        let due = Looks {
            now: Vec::new(),
            rechecks: vec![CAR],
        };
        assert_eq!(t.looks(&[AWAY]), due);
        assert_eq!(t.looks(&[]), due, "not looked at yet, so still due");
        t.update(at(20 + round), &whole_frame(), std::slice::from_ref(&car));
    }
}

/// A re-check that finds nothing is repeated on the next frame, so an
/// object that left is dropped soon.
#[test]
fn a_missed_recheck_is_repeated_at_once() {
    let (mut t, _) = parked(TrackerConfig::default());
    t.update(at(20), &whole_frame(), &[]);
    assert_eq!(t.looks(&[]).rechecks, vec![CAR]);
}

#[test]
fn motion_over_a_stationary_object_looks_at_it_now() {
    let (mut t, _) = parked(TrackerConfig::default());
    assert_eq!(t.looks(&[AWAY]), Looks::default());
    assert_eq!(t.looks(&[AWAY, NEAR_CAR]).now, vec![CAR]);
}

/// adr/0059: a re-check that finds a stationary object is no activity;
/// motion over it, or the object moving off, is.
#[test]
fn a_rechecked_object_is_not_active() {
    let (mut t, car) = parked(TrackerConfig::default());
    t.update(at(20), &whole_frame(), &[car]);
    assert_eq!(active(&t, at(20), &[]), 0);
    assert_eq!(active(&t, at(20), &[AWAY]), 0);
    assert_eq!(t.sightings(at(20), &[]).count(), 1, "matched all the same");
    assert_eq!(active(&t, at(20), &[NEAR_CAR]), 1);
    assert_eq!(
        active(&t, at(19), &[NEAR_CAR]),
        0,
        "matched in another frame"
    );
    let moved = det("car", 0.9, bbox(122.0, 100.0, 50.0));
    t.update(at(21), &whole_frame(), &[moved]);
    assert_eq!(active(&t, at(21), &[]), 1);
}

/// adr/0047: an item opens with a confirmed object. One that stayed still
/// while its median rose is stationary in the frame that confirms it, and is
/// active there without motion; a later re-check of it is not.
#[test]
fn an_object_is_active_in_the_frame_that_confirms_it() {
    let mut t = Tracker::new(TrackerConfig::default());
    let mut frames = Vec::new();
    for f in 0..14 {
        let score = if (1..=6).contains(&f) { 0.3 } else { 0.9 };
        let events = t.update(
            at(f),
            &whole_frame(),
            &[det("person", score, bbox(10.0, 10.0, 50.0))],
        );
        frames.push((confirmed(&events), active(&t, at(f), &[])));
    }
    let mut expected = vec![(0, 0); 14];
    expected[12] = (1, 1);
    assert_eq!(frames, expected);
}

/// A still object whose scores never confirm it settles like any other, so
/// it costs a re-check now and then rather than a look at every frame.
#[test]
fn a_still_unconfirmed_object_is_only_rechecked() {
    let mut t = Tracker::new(TrackerConfig::default());
    let mut looked = 0;
    for f in 0..1000 {
        let looks = t.looks(&[]);
        let found = !looks.now.is_empty() || !looks.rechecks.is_empty();
        if f > 0 && !found {
            continue;
        }
        looked += 1;
        let score = if f == 0 { 0.9 } else { 0.3 };
        let events = t.update(
            at(f),
            &whole_frame(),
            &[det("person", score, bbox(10.0, 10.0, 50.0))],
        );
        assert!(events.is_empty());
    }
    // Eleven frames to settle, then one look in every fifty.
    assert_eq!(looked, 11 + 19);
    assert_eq!(t.tracks().len(), 1, "still followed, so it may yet confirm");
}

/// Inference that does not cover a track cannot miss it: a stationary
/// object outside every motion region stays tracked.
#[test]
fn an_uncovered_track_is_not_missed() {
    let mut t = Tracker::new(TrackerConfig::default());
    let parked = det("car", 0.9, bbox(10.0, 10.0, 50.0));
    t.update(at(0), &whole_frame(), std::slice::from_ref(&parked));
    t.update(at(1), &whole_frame(), &[parked]);
    // Motion elsewhere for 100 frames.
    let elsewhere = vec![bbox(500.0, 500.0, 320.0)];
    for f in 2..102 {
        assert!(t.update(at(f), &elsewhere, &[]).is_empty());
    }
    assert_eq!(t.tracks().len(), 1);
}

#[test]
fn a_covered_track_is_lost_after_max_misses() {
    let config = TrackerConfig::default();
    let max_misses = config.max_misses;
    let mut t = Tracker::new(config);
    let d = det("person", 0.9, bbox(10.0, 10.0, 50.0));
    t.update(at(0), &whole_frame(), std::slice::from_ref(&d));
    t.update(at(1), &whole_frame(), &[d]);
    for f in 0..max_misses {
        assert!(
            t.update(at(2 + u64::from(f)), &whole_frame(), &[])
                .is_empty()
        );
    }
    let events = t.update(at(100), &whole_frame(), &[]);
    assert!(matches!(&events[..], [TrackEvent::Lost(track)] if track.label == "person"));
}

#[test]
fn low_confidence_extends_but_never_starts_a_track() {
    let mut t = Tracker::new(TrackerConfig::default());
    assert!(
        t.update(
            at(0),
            &whole_frame(),
            &[det("cat", 0.3, bbox(0.0, 0.0, 40.0))]
        )
        .is_empty()
    );
    assert!(t.tracks().is_empty());

    let strong = det("cat", 0.9, bbox(0.0, 0.0, 40.0));
    t.update(at(1), &whole_frame(), std::slice::from_ref(&strong));
    t.update(at(2), &whole_frame(), &[strong]);
    for f in 3..30 {
        // Weak detections keep the confirmed track from missing.
        t.update(
            at(f),
            &whole_frame(),
            &[det("cat", 0.3, bbox(1.0, 0.0, 40.0))],
        );
    }
    assert_eq!(t.tracks().len(), 1);
    assert_eq!(t.tracks()[0].misses, 0);
}

#[test]
fn labels_never_cross_match() {
    let mut t = Tracker::new(TrackerConfig::default());
    let b = bbox(0.0, 0.0, 40.0);
    t.update(at(0), &whole_frame(), &[det("cat", 0.9, b)]);
    let events = t.update(at(1), &whole_frame(), &[det("dog", 0.9, b)]);
    assert_eq!(confirmed(&events), 0);
    assert_eq!(t.tracks().len(), 1);
    assert_eq!(t.tracks()[0].label, "dog");
}

#[test]
fn tracks_age_out_without_coverage() {
    let config = TrackerConfig {
        max_age: Duration::from_secs(10),
        ..TrackerConfig::default()
    };
    let mut t = Tracker::new(config);
    let d = det("car", 0.9, bbox(10.0, 10.0, 50.0));
    t.update(at(0), &whole_frame(), std::slice::from_ref(&d));
    t.update(at(1), &whole_frame(), &[d]);
    let events = t.update(Duration::from_secs(60), &[], &[]);
    assert!(matches!(&events[..], [TrackEvent::Lost(_)]));
}

proptest! {
    /// Over arbitrary detection sequences: track ids are unique, each is
    /// confirmed at most once, and only confirmed tracks are reported lost.
    #[test]
    fn events_are_consistent(
        frames in prop::collection::vec(
            prop::collection::vec((0u8..3, 0.0f32..1.0, 0u16..400, 0u16..400), 0..5),
            1..40,
        ),
    ) {
        let labels = ["person", "car", "dog"];
        let mut t = Tracker::new(TrackerConfig::default());
        let mut confirmed_ids = HashSet::new();
        for (f, dets) in frames.iter().enumerate() {
            let dets: Vec<Detection> = dets
                .iter()
                .map(|&(l, c, x, y)| det(labels[l as usize], c, bbox(f32::from(x), f32::from(y), 60.0)))
                .collect();
            for event in t.update(at(f as u64), &whole_frame(), &dets) {
                match event {
                    TrackEvent::Confirmed(track) => {
                        prop_assert!(confirmed_ids.insert(track.id), "{} confirmed twice", track.id);
                    }
                    TrackEvent::Lost(track) => {
                        prop_assert!(confirmed_ids.contains(&track.id));
                    }
                }
            }
            prop_assert_eq!(t.histories.len(), t.tracks().len());
            let ids: HashSet<u64> = t.tracks().iter().map(|tr| tr.id).collect();
            prop_assert_eq!(ids.len(), t.tracks().len());
        }
    }
}
