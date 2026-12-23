#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use jiff::SignedDuration;
use proptest::prelude::*;

use super::*;

const GAP: Duration = Duration::from_secs(30);

fn t0() -> Timestamp {
    Timestamp::from_second(1_800_000_000).unwrap()
}

fn at(secs: i64) -> Timestamp {
    t0() + SignedDuration::from_secs(secs)
}

fn seen(label: &str, zones: &[&str]) -> SeenObject {
    SeenObject {
        label: label.into(),
        zones: zones.iter().map(|z| (*z).to_string()).collect(),
    }
}

fn grouper(has_zones: bool) -> ReviewGrouper {
    ReviewGrouper::new(CameraId::new(), GAP, has_zones)
}

#[test]
fn nothing_seen_opens_nothing() {
    let mut g = grouper(true);
    assert!(g.observe(at(0), &[], ReviewFootage::default()).is_empty());
    assert!(g.current().is_none());
}

/// Objects seen within the gap of each other are one item; the item ends
/// when its last object was last seen.
#[test]
fn objects_within_the_gap_are_one_item() {
    let mut g = grouper(true);
    let footage = ReviewFootage {
        recording_id: Some(RecordingId::new()),
        segment_id: None,
    };
    let opened = g.observe(at(0), &[seen("person", &[])], footage);
    assert_eq!(opened.len(), 1);
    let id = opened[0].id;
    assert_eq!(opened[0].started_at, at(0));
    assert_eq!(opened[0].ended_at, None);
    assert_eq!(opened[0].recording_id, footage.recording_id);

    let grew = g.observe(at(20), &[seen("car", &[])], ReviewFootage::default());
    assert_eq!(grew.len(), 1);
    assert_eq!(grew[0].id, id);
    assert_eq!(
        grew[0].labels,
        vec!["car".to_string(), "person".to_string()]
    );
    assert_eq!(grew[0].recording_id, footage.recording_id, "kept from open");

    // The same labels again change nothing worth writing.
    assert!(
        g.observe(at(40), &[seen("car", &[])], ReviewFootage::default())
            .is_empty()
    );
    assert!(g.tick(at(69)).is_empty(), "29 s quiet: still open");
    let closed = g.tick(at(70));
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].id, id);
    assert_eq!(closed[0].ended_at, Some(at(40)));
    assert!(g.current().is_none());
}

/// An object seen after the gap starts a new item, closing the old one
/// even if no tick came in between.
#[test]
fn an_object_after_the_gap_starts_a_new_item() {
    let mut g = grouper(true);
    let first = g.observe(at(0), &[seen("person", &[])], ReviewFootage::default())[0].id;
    let rows = g.observe(at(31), &[seen("person", &[])], ReviewFootage::default());
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, first);
    assert_eq!(rows[0].ended_at, Some(at(0)));
    assert_ne!(rows[1].id, first);
    assert_eq!(rows[1].started_at, at(31));
    assert_eq!(g.current(), Some(rows[1].id));
}

/// With zones, an item is a detection until an object counts in one, then
/// an alert for good.
#[test]
fn an_item_becomes_an_alert_once_and_stays_one() {
    let mut g = grouper(true);
    let rows = g.observe(at(0), &[seen("car", &[])], ReviewFootage::default());
    assert_eq!(rows[0].severity, ReviewSeverity::Detection);
    let rows = g.observe(
        at(1),
        &[seen("person", &["porch"])],
        ReviewFootage::default(),
    );
    assert_eq!(rows[0].severity, ReviewSeverity::Alert);
    assert_eq!(rows[0].zones, vec!["porch".to_string()]);
    assert!(
        g.observe(at(2), &[seen("person", &[])], ReviewFootage::default())
            .is_empty()
    );
    let closed = g.close();
    assert_eq!(closed[0].severity, ReviewSeverity::Alert);
    assert_eq!(closed[0].zones, vec!["porch".to_string()]);
}

/// Without zones every confirmed object is alert-worthy.
#[test]
fn a_camera_without_zones_raises_alerts() {
    let mut g = grouper(false);
    let rows = g.observe(at(0), &[seen("cat", &[])], ReviewFootage::default());
    assert_eq!(rows[0].severity, ReviewSeverity::Alert);
}

#[test]
fn close_ends_the_open_item_and_nothing_else() {
    let mut g = grouper(true);
    assert!(g.close().is_empty());
    let _ = g.observe(at(0), &[seen("person", &[])], ReviewFootage::default());
    let _ = g.observe(at(5), &[seen("person", &[])], ReviewFootage::default());
    let closed = g.close();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].ended_at, Some(at(5)));
    assert!(g.close().is_empty());
}

proptest! {
    /// Over any sequence of sightings, items never overlap in time, every
    /// item ends no earlier than it starts, a sighting within the gap of
    /// the previous one never starts a new item, and one past it always
    /// does.
    #[test]
    fn items_partition_sightings_by_the_gap(
        steps in proptest::collection::vec(0i64..60, 1..40),
    ) {
        let mut g = grouper(true);
        let mut now = 0i64;
        let mut last = None::<i64>;
        let mut closed: Vec<ReviewItemRow> = Vec::new();
        for step in steps {
            now += step;
            let before = g.current();
            let rows = g.observe(at(now), &[seen("person", &[])], ReviewFootage::default());
            closed.extend(rows.into_iter().filter(|r| r.ended_at.is_some()));
            let after = g.current();
            if let Some(prev) = last {
                let new_item = before != after;
                prop_assert_eq!(new_item, now - prev >= 30);
            }
            last = Some(now);
        }
        closed.extend(g.close());
        for pair in closed.windows(2) {
            prop_assert!(pair[0].ended_at.unwrap() < pair[1].started_at);
        }
        for row in &closed {
            prop_assert!(row.ended_at.unwrap() >= row.started_at);
        }
    }
}
