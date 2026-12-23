//! The motion-activity series (adr/0070): how much of the frame moved, and
//! which objects were active, in each 10 s bucket this camera was analysed
//! in.
//!
//! Buckets are gathered here and written once over. One whose write fails is
//! kept for the next attempt rather than handed to the queue detections
//! share, which the steady stream of rows would crowd in a long outage.

use std::collections::{BTreeMap, BTreeSet};

use falcon_core::{ActivityBucketRow, CameraId};
use jiff::Timestamp;

/// Buckets kept while writes fail: 5 minutes of them.
const MAX_KEPT: usize = 30;

/// What was seen in one bucket so far.
#[derive(Debug, Default)]
struct Seen {
    motion_area: f32,
    labels: BTreeSet<String>,
}

/// One camera's buckets not yet written.
#[derive(Debug)]
pub(super) struct ActivitySeries {
    camera_id: CameraId,
    /// By [`ActivityBucketRow::index`].
    buckets: BTreeMap<i64, Seen>,
}

impl ActivitySeries {
    pub(super) fn new(camera_id: CameraId) -> Self {
        Self {
            camera_id,
            buckets: BTreeMap::new(),
        }
    }

    /// A frame received `at` was analysed, and this share of it moved.
    pub(super) fn frame(&mut self, at: Timestamp, motion_area: f32) {
        let seen = self.bucket(at);
        seen.motion_area = seen.motion_area.max(motion_area);
    }

    /// An object was active in the frame received `at`.
    pub(super) fn object(&mut self, at: Timestamp, label: &str) {
        let seen = self.bucket(at);
        if !seen.labels.contains(label) {
            seen.labels.insert(label.to_owned());
        }
    }

    /// The oldest bucket that ended by `before`, until it is [`Self::written`].
    pub(super) fn finished(&self, before: Timestamp) -> Option<ActivityBucketRow> {
        let (&index, seen) = self.buckets.first_key_value()?;
        (index < ActivityBucketRow::index(before)).then(|| ActivityBucketRow {
            camera_id: self.camera_id,
            started_at: ActivityBucketRow::start(index),
            motion_area: seen.motion_area,
            labels: seen.labels.iter().cloned().collect(),
        })
    }

    /// `row` is stored. Anything seen in its bucket from now on is a second
    /// row, which the store merges into the first.
    pub(super) fn written(&mut self, row: &ActivityBucketRow) {
        self.buckets
            .remove(&ActivityBucketRow::index(row.started_at));
    }

    /// Drop the oldest buckets past the bound, returning how many.
    pub(super) fn trim(&mut self) -> usize {
        let excess = self.buckets.len().saturating_sub(MAX_KEPT);
        for _ in 0..excess {
            self.buckets.pop_first();
        }
        excess
    }

    fn bucket(&mut self, at: Timestamp) -> &mut Seen {
        self.buckets
            .entry(ActivityBucketRow::index(at))
            .or_default()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use jiff::SignedDuration;

    use super::*;

    /// `seconds` after a bucket starts.
    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + seconds).unwrap()
    }

    #[test]
    fn a_bucket_holds_its_largest_area_and_every_label() {
        let mut series = ActivitySeries::new(CameraId::new());
        series.frame(at(0), 0.0);
        series.frame(at(4), 0.4);
        series.frame(at(9), 0.1);
        series.object(at(3), "person");
        series.object(at(8), "car");
        series.object(at(9), "person");
        assert_eq!(series.finished(at(9)), None, "still being filled");
        let row = series.finished(at(10)).unwrap();
        assert_eq!(row.started_at, at(0));
        assert!((row.motion_area - 0.4).abs() < f32::EPSILON);
        assert_eq!(row.labels, ["car", "person"]);
    }

    /// A quiet bucket is a row too: nothing moved, which is not the same as
    /// nothing being analysed.
    #[test]
    fn a_quiet_bucket_is_kept_and_an_unanalysed_one_is_not() {
        let mut series = ActivitySeries::new(CameraId::new());
        series.frame(at(5), 0.0);
        series.frame(at(35), 0.0);
        let mut starts = Vec::new();
        while let Some(row) = series.finished(at(60)) {
            assert!(row.motion_area.abs() < f32::EPSILON);
            starts.push(row.started_at);
            series.written(&row);
        }
        assert_eq!(starts, [at(0), at(30)]);
    }

    #[test]
    fn unwritten_buckets_are_bounded_and_the_oldest_go_first() {
        let mut series = ActivitySeries::new(CameraId::new());
        for i in 0..MAX_KEPT as i64 {
            series.frame(at(i * 10), 0.5);
        }
        assert_eq!(series.trim(), 0);
        series.frame(at(0) + SignedDuration::from_mins(60), 0.5);
        assert_eq!(series.trim(), 1);
        let oldest = series.finished(Timestamp::MAX).unwrap();
        assert_eq!(oldest.started_at, at(10));
    }
}
