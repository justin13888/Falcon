#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use falcon_core::{CameraState, RecordingId};
use jiff::SignedDuration;
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::strategy::ValueTree as _;
use proptest::test_runner::TestRunner;

use super::*;
use crate::repositories::{
    CameraRepo, ChunkRepo, RecordingRepo, SqlxCameraRepo, SqlxChunkRepo, SqlxRecordingRepo,
};
use crate::testing::contract_tests;
use crate::types::{Camera, Chunk, ChunkTier};

contract_tests!(
    a_second_write_of_a_bucket_merges_into_it,
    a_coarser_series_keeps_the_most_activity_of_every_bucket,
    a_series_is_one_cameras_and_aligned_to_the_epoch,
    settling_keeps_only_rows_with_footage,
    deleting_a_chunk_deletes_the_rows_only_it_covered,
    rows_kept_for_an_open_chunk_are_judged_again_when_it_seals,
    settling_and_deleting_leave_exactly_the_covered_rows,
    a_deleted_camera_leaves_no_rows,
);

/// Bucket 0 of these tests: a multiple of every width under 20, so buckets
/// of any of them line up with it.
const BASE: i64 = 232_792_560;

/// `seconds` after bucket 0 starts.
fn at(seconds: i64) -> Timestamp {
    ActivityBucketRow::start(BASE) + SignedDuration::from_secs(seconds)
}

fn row(camera_id: CameraId, bucket: i64, motion_area: f32, labels: &[&str]) -> ActivityBucketRow {
    ActivityBucketRow {
        camera_id,
        started_at: at(bucket * 10),
        motion_area,
        labels: labels.iter().map(|l| (*l).to_owned()).collect(),
    }
}

/// The offsets of the camera's stored buckets.
async fn buckets(repo: &SqlxActivityRepo, camera: CameraId) -> Vec<i64> {
    repo.series(camera, at(-100_000), at(1_000_000), 1)
        .await
        .unwrap()
        .into_iter()
        .map(|r| ActivityBucketRow::index(r.started_at) - BASE)
        .collect()
}

/// A camera with chunks, for what follows footage.
struct Footed {
    pool: Pool,
    repo: SqlxActivityRepo,
    chunks: SqlxChunkRepo,
    camera: CameraId,
    recording: RecordingId,
}

impl Footed {
    async fn new(pool: Pool) -> Self {
        let camera = CameraId::new();
        SqlxCameraRepo::new(pool.clone())
            .create(&Camera {
                id: camera,
                name: camera.to_string(),
                url: "rtsp://cam/stream".into(),
                transport: "tcp".into(),
                state: CameraState::Healthy,
                state_detail: None,
                created_at: at(0),
                updated_at: at(0),
            })
            .await
            .unwrap();
        let recording = SqlxRecordingRepo::new(pool.clone())
            .start(camera, at(0))
            .await
            .unwrap()
            .id;
        Self {
            repo: SqlxActivityRepo::new(pool.clone()),
            chunks: SqlxChunkRepo::new(pool.clone()),
            pool,
            camera,
            recording,
        }
    }

    /// Open a chunk at `from` seconds, and seal it when it has an end.
    async fn chunk(&self, from: i64, to: Option<i64>) -> String {
        let key = format!("cameras/{}/{from}.chunk", self.camera);
        self.chunks
            .open(&Chunk {
                storage_key: key.clone(),
                recording_id: self.recording,
                camera_id: self.camera,
                started_at: at(from),
                ended_at: at(from),
                size_bytes: 0,
                state: ChunkState::Open,
                motion: false,
                tier: ChunkTier::Pending,
            })
            .await
            .unwrap();
        if let Some(to) = to {
            self.chunks.seal(&key, at(to), 1, true).await.unwrap();
        }
        key
    }

    async fn fill(&self, buckets: impl Iterator<Item = i64>) {
        for bucket in buckets {
            self.repo
                .upsert(&row(self.camera, bucket, 0.5, &[]))
                .await
                .unwrap();
        }
    }
}

/// An analyzer restarted within a bucket, or a retry of a write that had
/// landed, adds to the row instead of losing it or failing.
async fn a_second_write_of_a_bucket_merges_into_it(pool: Pool) {
    let repo = SqlxActivityRepo::new(pool);
    let camera = CameraId::new();
    for (area, labels) in [
        (0.25, vec!["person"]),
        (0.75, vec!["car", "dog"]),
        (0.5, vec!["person"]),
        (0.0, vec![]),
    ] {
        repo.upsert(&row(camera, 3, area, &labels)).await.unwrap();
    }
    let merged = repo.series(camera, at(0), at(100), 1).await.unwrap();
    assert_eq!(merged, [row(camera, 3, 0.75, &["car", "dog", "person"])]);
}

/// The property a heat strip rests on: however coarse the series, no
/// activity in it is weaker than the strongest it stands for, none is
/// invented, and no label is lost.
async fn a_coarser_series_keeps_the_most_activity_of_every_bucket(pool: Pool) {
    const LABELS: [&str; 3] = ["car", "dog", "person"];
    let repo = SqlxActivityRepo::new(pool);
    let stored = vec((0i64..60, 0u8..=100, 0u8..8), 0..25);
    let query = (0i64..600, 1i64..600, 1u32..20);
    let mut runner = TestRunner::default();
    for _ in 0..48 {
        let (stored, (from, span, width)) = (stored.clone(), query.clone())
            .new_tree(&mut runner)
            .unwrap()
            .current();
        let camera = CameraId::new();
        let mut expected: BTreeMap<i64, (f32, BTreeSet<String>)> = BTreeMap::new();
        let step = i64::from(width);
        // The whole buckets a client asking for `[from, from + span)` sees.
        let shown = from.div_euclid(10 * step)..=(from + span - 1).div_euclid(10 * step);
        for (bucket, percent, set) in &stored {
            let area = f32::from(*percent) / 100.0;
            let labels: Vec<&str> = (0..3)
                .filter(|i| set & (1 << i) != 0)
                .map(|i| LABELS[i])
                .collect();
            repo.upsert(&row(camera, *bucket, area, &labels))
                .await
                .unwrap();
            if shown.contains(&bucket.div_euclid(step)) {
                let slot = expected.entry(bucket.div_euclid(step) * step).or_default();
                slot.0 = slot.0.max(area);
                slot.1.extend(labels.into_iter().map(str::to_owned));
            }
        }
        let series = repo
            .series(camera, at(from), at(from + span), width)
            .await
            .unwrap();
        let expected: Vec<ActivityBucketRow> = expected
            .into_iter()
            .map(|(bucket, (area, labels))| ActivityBucketRow {
                labels: labels.into_iter().collect(),
                ..row(camera, bucket, area, &[])
            })
            .collect();
        assert_eq!(
            series, expected,
            "{stored:?}, {span} s from {from}, width {width}"
        );
    }
}

async fn a_series_is_one_cameras_and_aligned_to_the_epoch(pool: Pool) {
    let repo = SqlxActivityRepo::new(pool);
    let (camera, other) = (CameraId::new(), CameraId::new());
    for bucket in 0..12 {
        repo.upsert(&row(camera, bucket, bucket as f32 / 16.0, &[]))
            .await
            .unwrap();
    }
    repo.upsert(&row(other, 1, 1.0, &["person"])).await.unwrap();

    // Panning within a bucket changes nothing it holds.
    let whole = [row(camera, 0, 0.3125, &[]), row(camera, 6, 0.6875, &[])];
    for (from, to) in [(0, 120), (59, 61), (31, 119)] {
        let series = repo.series(camera, at(from), at(to), 6).await.unwrap();
        assert_eq!(series, whole, "{from}..{to}");
    }
    // The end is exclusive.
    let first = repo.series(camera, at(0), at(60), 6).await.unwrap();
    assert_eq!(first, whole[..1]);
    assert!(
        repo.series(camera, at(60), at(60), 6)
            .await
            .unwrap()
            .is_empty()
    );
    // A width of 0 reads the stored buckets.
    let stored = repo.series(camera, at(0), at(120), 0).await.unwrap();
    assert_eq!(stored.len(), 12);
}

/// Rows no footage covers go, rows an open chunk may cover wait, and rows
/// too recent to judge are left alone.
async fn settling_keeps_only_rows_with_footage(pool: Pool) {
    let f = Footed::new(pool).await;
    // Footage of buckets 2..=5, then an open chunk from bucket 10.
    f.chunk(25, Some(55)).await;
    let open = f.chunk(100, None).await;
    f.fill(0..15).await;

    assert_eq!(f.repo.settle(at(80)).await.unwrap(), 4, "0, 1, 6 and 7");
    assert_eq!(
        buckets(&f.repo, f.camera).await,
        [2, 3, 4, 5, 8, 9, 10, 11, 12, 13, 14]
    );
    assert_eq!(f.repo.settle(at(1000)).await.unwrap(), 2, "8 and 9");
    assert_eq!(f.repo.settle(at(1000)).await.unwrap(), 0, "nothing new");

    // Sealed short of the rows that waited for it.
    f.chunks.seal(&open, at(125), 1, true).await.unwrap();
    assert_eq!(f.repo.settle(at(1000)).await.unwrap(), 2, "13 and 14");
    assert_eq!(buckets(&f.repo, f.camera).await, [2, 3, 4, 5, 10, 11, 12]);
}

/// A bucket two chunks share goes with the later of them, and another
/// camera's row of the same time stays.
async fn deleting_a_chunk_deletes_the_rows_only_it_covered(pool: Pool) {
    let f = Footed::new(pool.clone()).await;
    let other = Footed::new(pool).await;
    other.chunk(0, Some(65)).await;
    other.fill(0..7).await;
    let first = f.chunk(0, Some(35)).await;
    let second = f.chunk(35, Some(65)).await;
    f.fill(0..7).await;
    f.repo.settle(at(1000)).await.unwrap();

    f.chunks.delete(&first, None).await.unwrap();
    assert_eq!(buckets(&f.repo, f.camera).await, [3, 4, 5, 6]);
    f.chunks.delete(&first, None).await.unwrap();
    assert_eq!(buckets(&f.repo, f.camera).await, [3, 4, 5, 6]);
    f.chunks.delete(&second, None).await.unwrap();
    assert!(buckets(&f.repo, f.camera).await.is_empty());
    assert_eq!(buckets(&f.repo, other.camera).await.len(), 7);
}

/// A chunk whose seal failed stays open while later ones are recorded,
/// swept and deleted. Their rows wait for it, and go once it seals short of
/// them.
async fn rows_kept_for_an_open_chunk_are_judged_again_when_it_seals(pool: Pool) {
    let f = Footed::new(pool).await;
    let stuck = f.chunk(0, None).await;
    let later = f.chunk(35, Some(65)).await;
    f.fill(0..7).await;
    f.repo.settle(at(1000)).await.unwrap();

    f.chunks.delete(&later, None).await.unwrap();
    assert_eq!(f.repo.settle(at(1000)).await.unwrap(), 0, "all may be its");
    assert_eq!(buckets(&f.repo, f.camera).await, [0, 1, 2, 3, 4, 5, 6]);

    f.chunks.seal(&stuck, at(35), 1, true).await.unwrap();
    assert_eq!(f.repo.settle(at(1000)).await.unwrap(), 3, "4, 5 and 6");
    assert_eq!(buckets(&f.repo, f.camera).await, [0, 1, 2, 3]);
}

/// Whatever chunks are deleted, however late others seal and whenever the
/// sweep runs, the rows left once all are sealed and it has run are those
/// the remaining footage covers.
async fn settling_and_deleting_leave_exactly_the_covered_rows(pool: Pool) {
    let plan = (
        vec((0i64..40, 1i64..60, any::<bool>()), 1..8),
        vec((any::<bool>(), any::<bool>(), 0..4), 8),
    );
    let mut runner = TestRunner::default();
    for _ in 0..32 {
        let (chunks, steps) = plan.new_tree(&mut runner).unwrap().current();
        let f = Footed::new(pool.clone()).await;
        // Sealed chunks, and those still open with the end they will get.
        let mut kept: Vec<(String, i64, i64)> = Vec::new();
        let mut open: Vec<(String, i64, i64)> = Vec::new();
        let mut from = 0;
        for (gap, length, sealed) in &chunks {
            from += gap;
            let to = from + length;
            let key = f.chunk(from, sealed.then_some(to)).await;
            let list = if *sealed { &mut kept } else { &mut open };
            list.push((key, from, to));
            from = to;
        }
        f.fill(0..80).await;
        for (delete, settle, seal) in &steps {
            if *settle {
                f.repo.settle(at(10_000)).await.unwrap();
            }
            if *delete && !kept.is_empty() {
                let (key, ..) = kept.remove(0);
                f.chunks.delete(&key, None).await.unwrap();
            }
            if *seal == 0 && !open.is_empty() {
                let chunk = open.remove(0);
                f.chunks.seal(&chunk.0, at(chunk.2), 1, true).await.unwrap();
                kept.push(chunk);
            }
        }
        for chunk in open {
            f.chunks.seal(&chunk.0, at(chunk.2), 1, true).await.unwrap();
            kept.push(chunk);
        }
        f.repo.settle(at(10_000)).await.unwrap();
        let covered: Vec<i64> = (0..80)
            .filter(|b| kept.iter().any(|(_, s, e)| s / 10 <= *b && *b <= e / 10))
            .collect();
        assert_eq!(
            buckets(&f.repo, f.camera).await,
            covered,
            "{chunks:?} {steps:?}"
        );
    }
}

/// The camera's chunks go by cascade, past the chunk repository, so its rows
/// go with it; one written afterwards goes at the next sweep.
async fn a_deleted_camera_leaves_no_rows(pool: Pool) {
    let f = Footed::new(pool).await;
    f.chunk(0, Some(60)).await;
    f.fill(0..6).await;
    f.repo.settle(at(1000)).await.unwrap();
    SqlxCameraRepo::new(f.pool.clone())
        .delete(f.camera)
        .await
        .unwrap();
    assert!(buckets(&f.repo, f.camera).await.is_empty());

    f.fill(6..7).await;
    assert_eq!(f.repo.settle(at(1000)).await.unwrap(), 1);
    assert!(buckets(&f.repo, f.camera).await.is_empty());
}

#[test]
fn runs_join_consecutive_buckets() {
    assert!(runs(std::iter::empty()).is_empty());
    assert_eq!(
        runs([1, 2, 3, 7, 9, 10].into_iter()),
        [(1, 3), (7, 7), (9, 10)]
    );
}
