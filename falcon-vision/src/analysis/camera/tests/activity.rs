//! The motion-activity series an analyzer writes (adr/0069).

use super::*;

/// `stream`'s access units, each received a bucket after the last, all of
/// them long ago.
fn a_bucket_apart(stream: Vec<Vec<u8>>) -> (Vec<AnalysisAccessUnit>, Vec<Timestamp>) {
    let starts: Vec<Timestamp> = (0..stream.len() as i64)
        .map(|i| ActivityBucketRow::start(170_000_000 + i))
        .collect();
    let mut units = units(stream);
    for (unit, start) in units.iter_mut().zip(&starts) {
        unit.received_at = *start + jiff::SignedDuration::from_secs(3);
    }
    (units, starts)
}

fn starts(rows: &[ActivityBucketRow]) -> Vec<Timestamp> {
    rows.iter().map(|r| r.started_at).collect()
}

/// Each bucket says how much of the frame moved and who was active, in the
/// bucket their frame was received in, however late inference answers.
#[tokio::test]
async fn each_bucket_has_its_motion_area_and_active_objects() {
    let camera = CameraId::new();
    let (units, expected) = a_bucket_apart(moving_square_stream(320, 192, 12, 24, |i| {
        (i > 3).then(|| (20 + i * 3, 80))
    }));
    let rig = analyse_full(
        units,
        Setup {
            camera,
            ..Setup::default()
        },
    )
    .await;
    let rows = rig.sink.activity.lock().clone();
    assert_eq!(starts(&rows), expected, "one row a bucket, oldest first");
    assert!(rows.iter().all(|r| r.camera_id == camera));
    for quiet in &rows[..4] {
        assert!(quiet.motion_area.abs() < f32::EPSILON, "{quiet:?}");
        assert!(quiet.labels.is_empty(), "{quiet:?}");
    }
    // A 24-pixel square is about 1% of the frame.
    let square = 24.0 * 24.0 / (320.0 * 192.0);
    for walking in &rows[5..] {
        let times = walking.motion_area / square;
        assert!((0.5..6.0).contains(&times), "{times} times the square");
    }
    let last = rows.last().unwrap();
    assert_eq!(last.labels, ["person"], "confirmed by now: {rows:?}");
}

/// A device's motion has no place, so it counts as the whole frame's; while
/// the device is quiet nothing is analysed, and there is no bucket.
#[tokio::test]
async fn device_motion_is_the_whole_frame() {
    let device = device_after(&[true], None);
    let rig = analyse_with(standing_person(), false, AnalysisMotion::Onvif(device)).await;
    let rows = rig.sink.activity.lock().clone();
    assert!(!rows.is_empty());
    for row in &rows {
        assert!((row.motion_area - 1.0).abs() < f32::EPSILON, "{row:?}");
    }

    let device = device_after(&[true, false], None);
    let rig = analyse_with(moving_person(), false, AnalysisMotion::Onvif(device)).await;
    assert!(rig.sink.activity.lock().is_empty());
}

/// Someone who has settled is still looked at now and then, but is no
/// activity (adr/0059): a parked car must not fill the strip.
#[tokio::test]
async fn a_stationary_person_stops_being_activity() {
    let (units, _) = a_bucket_apart(moving_square_stream(320, 192, 60, 24, |i| {
        (i > 0).then(|| (20 + i.min(8) * 8, 80))
    }));
    let rig = analyse_full(
        units,
        Setup {
            regions: absorbing_soon(),
            tracker: TrackerConfig {
                stationary_hits: 3,
                recheck_frames: 4,
                ..TrackerConfig::default()
            },
            ..Setup::default()
        },
    )
    .await;
    let rows = rig.sink.activity.lock().clone();
    assert_eq!(rows.len(), 60);
    assert!(rows[..15].iter().any(|r| r.labels == ["person"]));
    for settled in &rows[40..] {
        assert!(settled.labels.is_empty(), "{settled:?}");
        assert!(settled.motion_area.abs() < f32::EPSILON, "{settled:?}");
    }
}

/// A failed write is made again at the next tick, in order and with nothing
/// lost, while analysis goes on.
#[tokio::test]
async fn a_failed_activity_write_is_retried() {
    let sink = Arc::new(MemorySink::default());
    *sink.failing_activity_writes.lock() = 2;
    let (units, expected) = a_bucket_apart(moving_square_stream(320, 192, 6, 24, |_| None));
    let _ = analyse_full(
        units,
        Setup {
            sink: sink.clone(),
            // Long enough for both failing ticks.
            pause_after: Some((3, REVIEW_TICK * 5 / 2)),
            ..Setup::default()
        },
    )
    .await;
    assert_eq!(*sink.failing_activity_writes.lock(), 0);
    assert_eq!(starts(&sink.activity.lock()), expected);
}
