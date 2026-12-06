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
            let ids: HashSet<u64> = t.tracks().iter().map(|tr| tr.id).collect();
            prop_assert_eq!(ids.len(), t.tracks().len());
        }
    }
}
