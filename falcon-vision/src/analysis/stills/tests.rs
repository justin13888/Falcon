#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{PortError, ReviewSeverity, StillRow};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use parking_lot::Mutex;
use proptest::prelude::*;
use tokio::sync::Notify;

use super::*;
use crate::analysis::test_stream::moving_square_stream;
use crate::detector::BoundingBox;

/// Records rows, after failing the first `failing` puts.
#[derive(Default)]
struct Rows {
    kept: Mutex<Vec<StillRow>>,
    failing: Mutex<u32>,
}

#[async_trait]
impl StillStore for Rows {
    async fn put(&self, still: &StillRow, _jpeg: Bytes) -> Result<(), PortError> {
        let mut failing = self.failing.lock();
        if *failing > 0 {
            *failing -= 1;
            return Err(PortError::new(std::io::Error::other("disk gone")));
        }
        self.kept.lock().push(still.clone());
        Ok(())
    }
    async fn open(&self, _still: &StillRow) -> Result<Option<Bytes>, PortError> {
        Ok(None)
    }
}

fn frame(width: u32, height: u32) -> YuvFrame {
    YuvFrame::solid(width, height, 100, Duration::ZERO)
}

/// Seconds after a fixed instant.
fn at(seconds: i64) -> Timestamp {
    Timestamp::from_second(1_800_000_000 + seconds).unwrap()
}

fn track(label: &str, side: f32) -> Track {
    Track {
        id: 1,
        label: label.into(),
        bbox: BoundingBox {
            xmin: 10.0,
            ymin: 10.0,
            xmax: 10.0 + side,
            ymax: 10.0 + side,
        },
        confidence: 0.99,
        confirmed: true,
        first_seen: Duration::ZERO,
        last_seen: Duration::ZERO,
        hits: 3,
        misses: 0,
    }
}

fn row(id: ReviewItemId, camera_id: CameraId, ended_at: Option<Timestamp>) -> ReviewItemRow {
    ReviewItemRow {
        id,
        camera_id,
        severity: ReviewSeverity::Alert,
        started_at: at(0),
        ended_at,
        labels: Vec::new(),
        label_scores: std::collections::BTreeMap::new(),
        zones: Vec::new(),
        recording_id: None,
        segment_id: None,
        acknowledged_at: None,
        bookmarked_at: None,
        false_positive_at: None,
    }
}

/// The previews made of `tiles`, each a time and a frame size, through the
/// writer itself so no tile is dropped.
async fn previews(tiles: Vec<(Timestamp, (u32, u32))>) -> Vec<StillRow> {
    let store = Arc::new(Rows::default());
    let (tx, rx) = mpsc::channel(QUEUE);
    let writer = tokio::spawn(Writer::new(CameraId::new(), store.clone()).run(rx));
    for (at, (w, h)) in tiles {
        let what = What::Tile;
        assert!(
            tx.send(Job {
                frame: frame(w, h),
                at,
                what
            })
            .await
            .is_ok(),
            "the writer runs"
        );
    }
    drop(tx);
    writer.await.unwrap();
    store.kept.lock().clone()
}

#[tokio::test]
async fn a_sheet_holds_thirty_tiles_six_across() {
    let rows = previews((0..31).map(|i| (at(i * 9), (64, 36))).collect()).await;
    assert_eq!(rows.len(), 2);
    let full = rows[0].tiles.clone().unwrap();
    assert_eq!((rows[0].width, rows[0].height), (960, 450));
    assert_eq!((full.columns, full.width, full.height), (6, 160, 90));
    assert_eq!(full.offsets_ms.len(), 30);
    assert_eq!(full.offsets_ms[29], 29 * 9_000);
    assert_eq!((rows[0].started_at, rows[0].ended_at), (at(0), at(29 * 9)));
    assert_eq!(rows[1].tiles.clone().unwrap().offsets_ms, [0]);
}

#[tokio::test]
async fn a_new_size_an_earlier_clock_or_a_long_gap_starts_a_new_sheet() {
    let rows = previews(vec![
        (at(0), (64, 36)),
        (at(10), (64, 48)),
        (at(5), (64, 48)),
        (at(305), (64, 48)),
    ])
    .await;
    let starts: Vec<_> = rows.iter().map(|r| r.started_at).collect();
    assert_eq!(starts, [at(0), at(10), at(5), at(305)]);
}

proptest! {
    // Each case encodes its sheets.
    #![proptest_config(ProptestConfig::with_cases(48))]
    /// Whatever times tiles come at, every one is in exactly one sheet, and
    /// a sheet's tile times rise, start at its start and end at its end.
    #[test]
    fn every_tile_is_placed_once_and_in_order(times in proptest::collection::vec(0i64..2_000, 1..60)) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let tiles = times.iter().map(|t| (at(*t), (16, 9))).collect();
        let rows = runtime.block_on(previews(tiles));
        let mut placed = Vec::new();
        for row in &rows {
            let tiles = row.tiles.clone().unwrap();
            prop_assert!(tiles.offsets_ms.is_sorted());
            prop_assert!(tiles.offsets_ms.len() <= 30);
            prop_assert_eq!(tiles.offsets_ms[0], 0);
            let ms = |offset: u32| row.started_at + SignedDuration::from_millis(i64::from(offset));
            prop_assert_eq!(ms(*tiles.offsets_ms.last().unwrap()), row.ended_at);
            placed.extend(tiles.offsets_ms.iter().map(|o| ms(*o)));
        }
        let expected: Vec<_> = times.iter().map(|t| at(*t)).collect();
        prop_assert_eq!(placed, expected);
    }
}

/// A sheet that gets no more tiles is stored all the same: a camera gated
/// on motion may decode nothing for hours.
#[tokio::test(start_paused = true)]
async fn a_quiet_camera_still_stores_its_sheet() {
    let store = Arc::new(Rows::default());
    let mut capture = StillCapture::start(CameraId::new(), Some(store.clone()));
    capture.frame(&frame(64, 36), at(0));
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(store.kept.lock().len(), 1);
}

#[tokio::test]
async fn a_tile_is_taken_every_ten_seconds() {
    let store = Arc::new(Rows::default());
    let mut capture = StillCapture::start(CameraId::new(), Some(store.clone()));
    for second in 0..25 {
        capture.frame(&frame(64, 36), at(second));
        tokio::task::yield_now().await;
    }
    capture.finish(&[]).await;
    let tiles = store.kept.lock()[0].tiles.clone().unwrap();
    assert_eq!(tiles.offsets_ms, [0, 10_000, 20_000]);
}

/// The thumbnail shows the best view of the item, not the last, and prefers
/// an object doing something.
#[tokio::test]
async fn the_thumbnail_is_the_best_active_sighting() {
    let store = Arc::new(Rows::default());
    let camera = CameraId::new();
    let mut capture = StillCapture::start(camera, Some(store.clone()));
    let item = ReviewItemId::new();
    let frame = frame(400, 300);
    for (second, track, score, active) in [
        (0, track("person", 40.0), 0.6, true),
        (1, track("person", 80.0), 0.9, true),
        // As large, but the detector is unsure of it.
        (2, track("cat", 80.0), 0.3, true),
        (3, track("car", 200.0), 0.99, false),
        (4, track("dog", 30.0), 0.9, true),
    ] {
        let sighting = Sighting {
            track: &track,
            active,
            score,
        };
        capture.observe(
            &[],
            Some(item),
            (&frame, at(second)),
            std::iter::once(sighting),
        );
    }
    capture.closed(&[row(item, camera, Some(at(4)))]);
    capture.finish(&[]).await;

    let kept = store.kept.lock();
    let thumbnail = kept
        .iter()
        .find(|r| r.kind == StillKind::Thumbnail)
        .unwrap();
    assert_eq!(thumbnail.label.as_deref(), Some("person"));
    assert_eq!(thumbnail.started_at, at(1));
    let snapshots: Vec<_> = kept
        .iter()
        .filter(|r| r.kind == StillKind::Snapshot)
        .map(|r| r.started_at)
        .collect();
    assert_eq!(snapshots, [at(0)], "one per item, of its first frame");
}

/// A row that only grew the item does not end its thumbnail.
#[tokio::test]
async fn an_open_item_keeps_looking_for_a_better_view() {
    let store = Arc::new(Rows::default());
    let camera = CameraId::new();
    let mut capture = StillCapture::start(camera, Some(store.clone()));
    let item = ReviewItemId::new();
    let person = track("person", 40.0);
    let sighting = Sighting {
        track: &person,
        active: true,
        score: 0.9,
    };
    capture.observe(
        &[row(item, camera, None)],
        Some(item),
        (&frame(400, 300), at(0)),
        std::iter::once(sighting),
    );
    capture.closed(&[row(item, camera, None)]);
    assert!(capture.open.is_some());
    capture.finish(&[row(item, camera, Some(at(1)))]).await;
    assert_eq!(store.kept.lock().len(), 2, "a snapshot and a thumbnail");
}

#[tokio::test]
async fn a_failed_store_loses_only_that_still() {
    let store = Arc::new(Rows::default());
    *store.failing.lock() = 1;
    let mut capture = StillCapture::start(CameraId::new(), Some(store.clone()));
    let item = ReviewItemId::new();
    capture.observe(&[], Some(item), (&frame(64, 36), at(0)), std::iter::empty());
    capture.frame(&frame(64, 36), at(0));
    capture.finish(&[]).await;
    let kinds: Vec<_> = store.kept.lock().iter().map(|r| r.kind).collect();
    assert_eq!(kinds, [StillKind::Preview]);
}

/// Says when it was first asked to store, and never finishes.
#[derive(Default)]
struct Stuck(Notify);

#[async_trait]
impl StillStore for Stuck {
    async fn put(&self, _still: &StillRow, _jpeg: Bytes) -> Result<(), PortError> {
        self.0.notify_one();
        std::future::pending().await
    }
    async fn open(&self, _still: &StillRow) -> Result<Option<Bytes>, PortError> {
        Ok(None)
    }
}

/// With the store stuck, the queue fills and every still past it is dropped
/// and counted at once, never waited for (adr/0065).
#[tokio::test]
async fn stills_past_a_full_queue_are_dropped_and_counted() {
    const EXTRA: usize = 3;
    let store = Arc::new(Stuck::default());
    let mut capture = StillCapture::start(CameraId::new(), Some(store.clone()));
    let frame = frame(64, 36);
    let item = ReviewItemId::new();
    capture.observe(&[], Some(item), (&frame, at(0)), std::iter::empty());
    // The writer has taken the snapshot and will take nothing more.
    store.0.notified().await;

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let dropped = || {
        let drops = snapshotter.snapshot().into_vec().into_iter();
        drops
            .filter(|(key, ..)| key.key().name() == "falcon_vision_stills_dropped_total")
            .map(|(key, _, _, value)| {
                let kind = key.key().labels().find(|l| l.key() == "kind").unwrap();
                (kind.value().to_owned(), value)
            })
            .collect::<Vec<_>>()
    };
    metrics::with_local_recorder(&recorder, || {
        let mut tiles = (0i64..).map(|i| at(i * 10));
        for at in tiles.by_ref().take(QUEUE) {
            capture.frame(&frame, at);
        }
        assert_eq!(dropped(), [], "the queue holds {QUEUE}");
        for at in tiles.take(EXTRA) {
            capture.frame(&frame, at);
        }
    });
    let expected = DebugValue::Counter(EXTRA as u64);
    assert_eq!(dropped(), [("preview".to_owned(), expected)]);
    let (queue, _) = capture.queue.as_ref().unwrap();
    assert_eq!(queue.capacity(), 0, "the queued stills stay queued");
}

#[test]
fn a_keyframe_becomes_a_masked_jpeg_of_its_own_size() {
    let stream = moving_square_stream(320, 192, 1, 64, |_| Some((16, 16)));
    let white = |masks: &[MaskConfig]| {
        let jpeg = keyframe_jpeg(&stream[0], masks).unwrap();
        let image = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        assert_eq!(image.dimensions(), (320, 192));
        image.pixels().any(|p| p.0.iter().all(|c| *c > 200))
    };
    assert!(white(&[]));
    assert!(!white(&[MaskConfig {
        name: "left".into(),
        polygon: vec![[0.0, 0.0], [0.5, 0.0], [0.5, 1.0], [0.0, 1.0]],
    }]));
}

#[test]
fn an_undecodable_keyframe_is_an_error() {
    assert!(keyframe_jpeg(&[0, 0, 0, 1, 0x65, 1, 2, 3], &[]).is_err());
    assert!(keyframe_jpeg(&[], &[]).is_err());
}
