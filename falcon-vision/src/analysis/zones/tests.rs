#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use proptest::prelude::*;

use super::*;
use crate::detector::BoundingBox;

const W: u32 = 320;
const H: u32 = 180;

/// The bottom half of the frame.
fn lower_half(name: &str) -> ZoneConfig {
    ZoneConfig {
        name: name.into(),
        polygon: vec![[0.0, 0.5], [1.0, 0.5], [1.0, 1.0], [0.0, 1.0]],
        ..ZoneConfig::default()
    }
}

fn track(id: u64, label: &str, bbox: [f32; 4]) -> Track {
    Track {
        id,
        label: label.into(),
        bbox: BoundingBox {
            xmin: bbox[0],
            ymin: bbox[1],
            xmax: bbox[2],
            ymax: bbox[3],
        },
        confidence: 0.9,
        hits: 3,
        misses: 0,
        confirmed: true,
        first_seen: Duration::ZERO,
        last_seen: Duration::ZERO,
    }
}

fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

/// A person standing in the lower half: feet at y 150.
const STANDING_IN: [f32; 4] = [100.0, 100.0, 120.0, 150.0];
/// A person standing in the upper half whose box reaches into the lower.
const REACHING_IN: [f32; 4] = [100.0, 20.0, 120.0, 85.0];

#[test]
fn a_camera_without_zones_counts_nothing_by_zone() {
    let mut zones = ZoneEvaluator::new(&[]);
    assert!(!zones.has_zones());
    assert!(
        zones
            .evaluate(&track(1, "person", STANDING_IN), W, H, secs(0))
            .is_empty()
    );
}

/// Membership is where an object stands, not where its box reaches.
#[test]
fn membership_is_the_bottom_centre_of_the_box() {
    let mut zones = ZoneEvaluator::new(&[lower_half("yard")]);
    assert!(zones.has_zones());
    assert_eq!(
        zones.evaluate(&track(1, "person", STANDING_IN), W, H, secs(0)),
        vec!["yard".to_string()]
    );
    // A box from y 20 to 95 overlaps the lower half (y >= 90) but stands
    // above it only when its foot is above y 90.
    let tall = [100.0, 20.0, 120.0, 95.0];
    assert_eq!(
        zones.evaluate(&track(2, "person", tall), W, H, secs(0)),
        vec!["yard".to_string()],
        "feet at y 94.5 are inside"
    );
    assert!(
        zones
            .evaluate(&track(3, "person", REACHING_IN), W, H, secs(0))
            .is_empty()
    );
}

#[test]
fn only_the_zones_labels_count() {
    let porch = ZoneConfig {
        objects: vec!["person".into()],
        ..lower_half("porch")
    };
    let mut zones = ZoneEvaluator::new(&[porch, lower_half("any")]);
    assert_eq!(
        zones.evaluate(&track(1, "person", STANDING_IN), W, H, secs(0)),
        vec!["porch".to_string(), "any".to_string()]
    );
    assert_eq!(
        zones.evaluate(&track(2, "car", STANDING_IN), W, H, secs(0)),
        vec!["any".to_string()]
    );
}

#[test]
fn objects_smaller_than_min_area_do_not_count() {
    // 20 x 50 = 1000 px of 57 600: about 1.7 % of the frame.
    let strict = ZoneConfig {
        min_area: 0.02,
        ..lower_half("strict")
    };
    let loose = ZoneConfig {
        min_area: 0.015,
        ..lower_half("loose")
    };
    let mut zones = ZoneEvaluator::new(&[strict, loose]);
    assert_eq!(
        zones.evaluate(&track(1, "person", STANDING_IN), W, H, secs(0)),
        vec!["loose".to_string()]
    );
}

/// An object counts only after it has stayed `loitering_seconds`, and
/// leaving restarts the wait.
#[test]
fn loitering_counts_only_after_the_wait_and_leaving_restarts_it() {
    let gate = ZoneConfig {
        loitering_seconds: 5.0,
        ..lower_half("gate")
    };
    let mut zones = ZoneEvaluator::new(&[gate]);
    let inside = track(1, "person", STANDING_IN);
    let outside = track(1, "person", REACHING_IN);
    assert!(
        zones.evaluate(&inside, W, H, secs(10)).is_empty(),
        "entered"
    );
    assert!(zones.evaluate(&inside, W, H, secs(14)).is_empty(), "4 s in");
    assert_eq!(
        zones.evaluate(&inside, W, H, secs(15)),
        vec!["gate".to_string()]
    );
    assert!(zones.evaluate(&outside, W, H, secs(16)).is_empty(), "left");
    assert!(
        zones.evaluate(&inside, W, H, secs(17)).is_empty(),
        "back in: the wait restarts"
    );
    assert_eq!(
        zones.evaluate(&inside, W, H, secs(22)),
        vec!["gate".to_string()]
    );
}

/// Each track waits on its own clock, and a lost track's wait is dropped.
#[test]
fn loitering_is_per_track_and_forgotten_when_lost() {
    let gate = ZoneConfig {
        loitering_seconds: 5.0,
        ..lower_half("gate")
    };
    let mut zones = ZoneEvaluator::new(&[gate]);
    let first = track(1, "person", STANDING_IN);
    let second = track(2, "person", STANDING_IN);
    assert!(zones.evaluate(&first, W, H, secs(0)).is_empty());
    assert!(zones.evaluate(&second, W, H, secs(4)).is_empty());
    assert_eq!(zones.evaluate(&first, W, H, secs(5)).len(), 1);
    assert!(zones.evaluate(&second, W, H, secs(5)).is_empty());
    zones.forget(1);
    assert!(
        zones.evaluate(&first, W, H, secs(6)).is_empty(),
        "a forgotten track starts over"
    );
}

/// The same normalized zone holds at any frame size.
#[test]
fn a_new_frame_size_is_rerasterized() {
    let mut zones = ZoneEvaluator::new(&[lower_half("yard")]);
    assert_eq!(
        zones
            .evaluate(&track(1, "person", STANDING_IN), W, H, secs(0))
            .len(),
        1
    );
    // At 640 x 360 the same box stands in the upper half.
    assert!(
        zones
            .evaluate(&track(2, "person", STANDING_IN), 640, 360, secs(0))
            .is_empty()
    );
}

proptest! {
    /// A whole-frame zone with no filters counts every object at once,
    /// wherever it is.
    #[test]
    fn an_unfiltered_whole_frame_zone_counts_everything(
        x0 in 0.0f32..300.0, y0 in 0.0f32..170.0, w in 1.0f32..100.0, h in 1.0f32..100.0,
        label in "[a-z]{1,8}",
    ) {
        let all = ZoneConfig {
            name: "all".into(),
            polygon: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            ..ZoneConfig::default()
        };
        let mut zones = ZoneEvaluator::new(&[all]);
        let t = track(1, &label, [x0, y0, x0 + w, y0 + h]);
        prop_assert_eq!(zones.evaluate(&t, W, H, secs(0)), vec!["all".to_string()]);
    }

    /// Loitering never counts an object before its wait is up.
    #[test]
    fn loitering_never_counts_early(wait in 1u64..100, step in 0u64..100) {
        let gate = ZoneConfig {
            loitering_seconds: wait as f64,
            ..lower_half("gate")
        };
        let mut zones = ZoneEvaluator::new(&[gate]);
        let t = track(1, "person", STANDING_IN);
        let _ = zones.evaluate(&t, W, H, secs(0));
        let counted = !zones.evaluate(&t, W, H, secs(step)).is_empty();
        prop_assert_eq!(counted, step >= wait);
    }
}
