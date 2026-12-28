#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod activity;
mod plates;
mod stills;

use std::collections::HashMap;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{
    CameraId, ClipRange, ClockTime, ExportId, HoldId, RecordingId, RecordingMode,
    RecordingSchedule, ReviewItemId, ReviewItemRow, ReviewSeverity, ScheduleWindow, SegmentId,
    UtcOffset, Weekday,
};
use falcon_db::DeletionReason;
use falcon_db::{
    CameraRepo, ChunkState, DbError, Hold, HoldRepo, Pool, RecordingRepo, Segment, SegmentRepo,
    SqlxCameraRepo, SqlxChunkRepo, SqlxHoldRepo, SqlxRecordingRepo, SqlxReviewRepo,
    SqlxSegmentRepo,
};
use falcon_storage::{ContentType, OpendalStorage};

use super::eviction::EVICTION_BATCH;
use super::sweep::{after, requeue_promoted};
use super::*;
use crate::test_helpers::insert_camera;
use falcon_core::RecordingSettings;
use falcon_db::{Chunk, ChunkTier};
use falcon_storage::StorageKey;
use jiff::SignedDuration;
use std::collections::VecDeque;

mod eviction;

/// Monday 2026-12-07 12:00 UTC: every test sweeps as of this instant.
fn now() -> Timestamp {
    "2026-12-07T12:00:00Z".parse().unwrap()
}

fn mins(m: i64) -> SignedDuration {
    SignedDuration::from_mins(m)
}

fn days(d: i64) -> SignedDuration {
    SignedDuration::from_hours(24 * d)
}

/// A fixed list of cameras and the settings each is swept by.
struct StaticPolicies(Vec<(CameraId, RecordingSettings)>);

#[async_trait]
impl RecordingPolicies for StaticPolicies {
    async fn current(&self) -> Result<Vec<(CameraId, RecordingSettings)>, DbError> {
        Ok(self.0.clone())
    }
}

/// The repositories and backend one test seeds into.
struct Fixture {
    pool: Pool,
    chunks: Arc<dyn ChunkRepo>,
    segments: Arc<dyn SegmentRepo>,
    reviews: Arc<dyn ReviewRepo>,
    storage: Arc<dyn Storage>,
}

/// One seeded chunk and its one fragment.
type Seeded = (Chunk, Segment);

fn range_hold(camera_id: CameraId, from: Timestamp, to: Timestamp) -> Hold {
    Hold {
        id: HoldId::new(),
        camera_id,
        review_item_id: None,
        from,
        to: Some(to),
        created_by: "user:a".into(),
        created_at: now(),
    }
}

impl Fixture {
    async fn new() -> Self {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        Self {
            chunks: Arc::new(SqlxChunkRepo::new(pool.clone())),
            segments: Arc::new(SqlxSegmentRepo::new(pool.clone())),
            reviews: Arc::new(SqlxReviewRepo::new(pool.clone())),
            storage: Arc::new(OpendalStorage::memory().unwrap()),
            pool,
        }
    }

    async fn camera(&self) -> (CameraId, RecordingId) {
        let cam = CameraId::new();
        insert_camera(&SqlxCameraRepo::new(self.pool.clone()), cam).await;
        let rid = SqlxRecordingRepo::new(self.pool.clone())
            .start(cam, now() - days(400))
            .await
            .unwrap()
            .id;
        (cam, rid)
    }

    /// A one-minute chunk of one fragment that ended at `ended_at`: sealed
    /// and uploaded with `motion`, or open (no object yet).
    async fn chunk(
        &self,
        (camera_id, recording_id): (CameraId, RecordingId),
        seq: u64,
        ended_at: Timestamp,
        state: ChunkState,
        motion: bool,
    ) -> Seeded {
        let key = format!("c/{camera_id}/chunk-{seq:08}.chunk");
        let started_at = ended_at - mins(1);
        self.chunks
            .open(&Chunk {
                storage_key: key.clone(),
                recording_id,
                camera_id,
                started_at,
                ended_at: started_at,
                size_bytes: 0,
                state: ChunkState::Open,
                motion: false,
                tier: ChunkTier::Pending,
            })
            .await
            .unwrap();
        let seg = Segment {
            id: SegmentId::new(),
            recording_id,
            camera_id,
            sequence: seq,
            started_at,
            duration_seconds: 60.0,
            size_bytes: 1,
            storage_key: key.clone(),
            byte_offset: 0,
            content_type: "video/iso.segment".into(),
            is_keyframe_aligned: true,
        };
        self.segments.insert(&seg).await.unwrap();
        if state == ChunkState::Sealed {
            self.storage
                .put(
                    &StorageKey::new(key.clone()).unwrap(),
                    Bytes::from_static(b"x"),
                    ContentType::octet_stream(),
                )
                .await
                .unwrap();
            self.chunks.seal(&key, ended_at, 100, motion).await.unwrap();
        }
        (self.chunks.get(&key).await.unwrap().unwrap(), seg)
    }

    async fn sealed(&self, cam: (CameraId, RecordingId), seq: u64, ended_at: Timestamp) -> Seeded {
        self.chunk(cam, seq, ended_at, ChunkState::Sealed, false)
            .await
    }

    async fn review(&self, camera_id: CameraId, from: Timestamp, to: Option<Timestamp>) {
        self.reviews
            .upsert(&ReviewItemRow {
                id: ReviewItemId::new(),
                camera_id,
                severity: ReviewSeverity::Alert,
                started_at: from,
                ended_at: to,
                labels: vec!["person".into()],
                label_scores: std::collections::BTreeMap::new(),
                zones: Vec::new(),
                recording_id: None,
                segment_id: None,
                acknowledged_at: None,
                bookmarked_at: None,
                false_positive_at: None,
            })
            .await
            .unwrap();
    }

    fn holds(&self) -> SqlxHoldRepo {
        SqlxHoldRepo::new(self.pool.clone())
    }

    async fn hold(&self, camera_id: CameraId, from: Timestamp, to: Timestamp) -> HoldId {
        let hold = range_hold(camera_id, from, to);
        self.holds().create(&hold).await.unwrap();
        hold.id
    }

    /// Whether the chunk survives, asserting its row, fragment and object
    /// go together.
    async fn exists(&self, (chunk, seg): &Seeded) -> bool {
        let row = self.chunks.get(&chunk.storage_key).await.unwrap().is_some();
        let fragment = self.segments.get(seg.id).await.unwrap().is_some();
        let object = self
            .storage
            .head(&StorageKey::new(chunk.storage_key.clone()).unwrap())
            .await
            .unwrap()
            .is_some();
        assert_eq!(
            row, fragment,
            "a fragment row lives exactly as long as its chunk"
        );
        if chunk.state == ChunkState::Sealed {
            assert_eq!(row, object, "a sealed chunk's row and object go together");
        }
        row
    }

    async fn tier(&self, (chunk, _): &Seeded) -> ChunkTier {
        self.chunks
            .get(&chunk.storage_key)
            .await
            .unwrap()
            .unwrap()
            .tier
    }

    /// Why the camera's footage was deleted, and how many chunks for each.
    async fn deleted(&self, camera_id: CameraId) -> Vec<(DeletionReason, u64)> {
        let mut deleted = std::collections::BTreeMap::new();
        let (from, to) = (now() - days(400), now() + days(1));
        let of = self.chunks.deletions(camera_id, from, to, 1_000, 0);
        for d in of.await.unwrap() {
            let (_, chunks) = deleted.entry(d.reason.as_str()).or_insert((d.reason, 0));
            *chunks += d.chunks;
        }
        deleted.into_values().collect()
    }

    fn sweeper(&self, cameras: Vec<(CameraId, RecordingSettings)>) -> RetentionSweeper {
        self.sweeper_with(cameras, 1000)
    }

    fn sweeper_with(
        &self,
        cameras: Vec<(CameraId, RecordingSettings)>,
        budget: u32,
    ) -> RetentionSweeper {
        RetentionSweeper::new(
            RetentionConfig {
                min_per_sweep: budget,
                per_camera_per_sweep: 0,
                ..RetentionConfig::new(Duration::from_secs(60))
            },
            Arc::new(StaticPolicies(cameras)),
            self.storage.clone(),
            self.chunks.clone(),
            self.reviews.clone(),
        )
    }
}

fn settings(mode: RecordingMode, continuous_days: u32, event_days: u32) -> RecordingSettings {
    RecordingSettings {
        mode,
        continuous_days,
        event_days,
        ..RecordingSettings::default()
    }
}

#[test]
fn the_decision_delay_is_ten_minutes_or_two_chunks() {
    assert_eq!(
        RetentionConfig::new(Duration::from_secs(60)).decision_delay,
        Duration::from_secs(600)
    );
    assert_eq!(
        RetentionConfig::new(Duration::from_secs(400)).decision_delay,
        Duration::from_secs(800)
    );
    assert_eq!(
        RetentionConfig::new(Duration::from_secs(60)).sweep_interval,
        Duration::from_secs(300)
    );
}

proptest::proptest! {
    /// A sweep's budget covers, twice over, tiering and deleting every
    /// chunk the fleet seals between sweeps, whatever the chunk length and
    /// fleet size, and never falls below the 200-chunk floor.
    #[test]
    fn the_budget_outpaces_what_the_fleet_writes(
        chunk_secs in 2u64..=300,
        cameras in 0usize..64,
    ) {
        let config = RetentionConfig::new(Duration::from_secs(chunk_secs));
        let budget = u64::from(config.budget(cameras));
        let sealed = (cameras as u64)
            * config.sweep_interval.as_secs().div_ceil(chunk_secs);
        proptest::prop_assert!(budget >= 200);
        proptest::prop_assert!(budget >= 2 * 2 * sealed, "{budget} for {sealed} chunks");
    }
}

/// At the default one-minute chunk a fleet of up to ten cameras keeps the
/// 200-chunk budget adr/0044 set.
#[test]
fn a_small_fleet_of_minute_chunks_keeps_the_fixed_budget() {
    let config = RetentionConfig::new(Duration::from_secs(60));
    assert_eq!(config.budget(0), 200);
    assert_eq!(config.budget(10), 200);
    assert_eq!(config.budget(11), 220);
}

/// Continuous mode: a chunk is tiered only once it has waited out the
/// decision delay, kept `continuous_days`, then deleted whole; an open
/// chunk is never retention's.
#[tokio::test]
async fn continuous_footage_is_kept_its_window_then_deleted_whole() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let old = f.sealed(cam, 0, now() - days(8)).await;
    let kept = f.sealed(cam, 1, now() - days(6)).await;
    let fresh = f.sealed(cam, 2, now() - mins(5)).await;
    let open = f
        .chunk(cam, 3, now() - days(9), ChunkState::Open, false)
        .await;

    let sweeper = f.sweeper(vec![(cam.0, settings(RecordingMode::Continuous, 7, 30))]);
    let report = sweeper.sweep_at(now()).await.unwrap();
    assert_eq!((report.tiered, report.deleted), (2, 1));
    assert!(!f.exists(&old).await);
    assert!(f.exists(&kept).await);
    assert_eq!(f.tier(&kept).await, ChunkTier::Continuous);
    assert_eq!(
        f.tier(&fresh).await,
        ChunkTier::Pending,
        "inside the decision delay"
    );
    assert!(f.exists(&open).await);
    assert_eq!(f.deleted(cam.0).await, [(DeletionReason::Expired, 1)]);
}

/// Footage its mode does not keep is told apart from footage that expired.
#[tokio::test]
async fn footage_its_mode_does_not_keep_is_kept_note_of_as_discarded() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let chunk = f.sealed(cam, 0, now() - days(1)).await;
    let events = settings(RecordingMode::Events, 7, 30);
    let sweeper = f.sweeper(vec![(cam.0, events)]);
    sweeper.sweep_at(now()).await.unwrap();
    assert!(!f.exists(&chunk).await);
    assert_eq!(f.deleted(cam.0).await, [(DeletionReason::Discarded, 1)]);
}

/// Each camera is swept by its own windows; `0` keeps forever.
#[tokio::test]
async fn per_camera_windows_are_honoured() {
    let f = Fixture::new().await;
    let short = f.camera().await;
    let long = f.camera().await;
    let forever = f.camera().await;
    let a = f.sealed(short, 0, now() - days(5)).await;
    let b = f.sealed(long, 0, now() - days(5)).await;
    let c = f.sealed(forever, 0, now() - days(5)).await;
    let sweeper = f.sweeper(vec![
        (short.0, settings(RecordingMode::Continuous, 1, 1)),
        (long.0, settings(RecordingMode::Continuous, 30, 30)),
        (forever.0, settings(RecordingMode::Continuous, 0, 0)),
    ]);
    assert_eq!(sweeper.sweep_at(now()).await.unwrap().deleted, 1);
    assert!(!f.exists(&a).await);
    assert!(f.exists(&b).await);
    assert!(f.exists(&c).await);
}

/// Events mode keeps only footage a review item overlaps, widened by the
/// pre- and post-roll; a false positive keeps nothing.
#[tokio::test]
async fn events_mode_keeps_only_event_footage() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let base = now() - mins(120);
    // Chunks end at base+1 .. base+6, each one minute long.
    let mut c = Vec::new();
    for i in 0..6u64 {
        c.push(f.sealed(cam, i, base + mins(i as i64 + 1)).await);
    }
    // An item inside chunk 2 ([base+2, base+3]).
    f.review(
        cam.0,
        base + mins(2) + SignedDuration::from_secs(20),
        Some(base + mins(2) + SignedDuration::from_secs(40)),
    )
    .await;
    // An item 5 s after chunk 4 ends: chunk 4 is its pre-roll.
    f.review(
        cam.0,
        base + mins(5) + SignedDuration::from_secs(5),
        Some(base + mins(5) + SignedDuration::from_secs(8)),
    )
    .await;
    // A false positive over chunk 0.
    let fp = ReviewItemRow {
        id: ReviewItemId::new(),
        camera_id: cam.0,
        severity: ReviewSeverity::Alert,
        started_at: base + SignedDuration::from_secs(10),
        ended_at: Some(base + SignedDuration::from_secs(30)),
        labels: Vec::new(),
        label_scores: std::collections::BTreeMap::new(),
        zones: Vec::new(),
        recording_id: None,
        segment_id: None,
        acknowledged_at: None,
        bookmarked_at: None,
        false_positive_at: Some(now()),
    };
    f.reviews.upsert(&fp).await.unwrap();

    let sweeper = f.sweeper(vec![(cam.0, settings(RecordingMode::Events, 7, 30))]);
    let report = sweeper.sweep_at(now()).await.unwrap();
    assert_eq!(report.tiered, 6);
    let kept: Vec<bool> = futures::future::join_all(c.iter().map(|s| f.exists(s))).await;
    // Chunk 2 holds the item; chunk 4 is the second item's pre-roll; chunk
    // 5 ([base+5, base+6]) holds it too.
    assert_eq!(kept, [false, false, true, false, true, true]);
    assert_eq!(f.tier(&c[2]).await, ChunkTier::Event);
}

/// Motion mode keeps chunks with motion and their pre- and post-roll, and
/// discards still footage.
#[tokio::test]
async fn motion_mode_keeps_motion_and_its_rolls() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let base = now() - mins(120);
    let still_far = f.sealed(cam, 0, base + mins(1)).await;
    let before_motion = f.sealed(cam, 1, base + mins(2)).await;
    let motion = f
        .chunk(cam, 2, base + mins(3), ChunkState::Sealed, true)
        .await;
    let after_motion = f.sealed(cam, 3, base + mins(4)).await;
    let still_late = f.sealed(cam, 4, base + mins(5)).await;

    let sweeper = f.sweeper(vec![(cam.0, settings(RecordingMode::Motion, 7, 30))]);
    sweeper.sweep_at(now()).await.unwrap();
    assert!(!f.exists(&still_far).await);
    assert!(f.exists(&before_motion).await, "pre-roll of the motion");
    assert!(f.exists(&motion).await);
    assert!(f.exists(&after_motion).await, "post-roll of the motion");
    assert!(!f.exists(&still_late).await);
    assert_eq!(f.tier(&motion).await, ChunkTier::Continuous);
}

/// A schedule window switches the mode: continuous on Monday 08:00-10:00,
/// events otherwise.
#[tokio::test]
async fn a_schedule_window_switches_the_mode() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let in_window = f.sealed(cam, 0, now() - mins(180)).await; // 09:00
    let outside = f.sealed(cam, 1, now() - mins(60)).await; // 11:00
    let s = RecordingSettings {
        mode: RecordingMode::Events,
        schedule: RecordingSchedule {
            utc_offset: UtcOffset::default(),
            windows: vec![ScheduleWindow {
                days: vec![Weekday::Monday],
                start: ClockTime::from_minutes(8 * 60).unwrap(),
                end: ClockTime::from_minutes(10 * 60).unwrap(),
                mode: RecordingMode::Continuous,
            }],
        },
        ..RecordingSettings::default()
    };
    f.sweeper(vec![(cam.0, s)]).sweep_at(now()).await.unwrap();
    assert!(f.exists(&in_window).await);
    assert!(!f.exists(&outside).await);
}

/// Event-overlapping footage is kept the longer of the two windows, either
/// way round.
#[tokio::test]
async fn event_footage_is_kept_the_longer_window() {
    for (continuous_days, event_days) in [(2, 10), (10, 2)] {
        let f = Fixture::new().await;
        let cam = f.camera().await;
        let event_young = f.sealed(cam, 0, now() - days(9)).await;
        let event_old = f.sealed(cam, 1, now() - days(11)).await;
        let plain = f.sealed(cam, 2, now() - days(3)).await;
        for (chunk, _) in [&event_young, &event_old] {
            f.review(cam.0, chunk.started_at, Some(chunk.ended_at))
                .await;
        }
        let s = settings(RecordingMode::Continuous, continuous_days, event_days);
        f.sweeper(vec![(cam.0, s)]).sweep_at(now()).await.unwrap();
        assert!(
            f.exists(&event_young).await,
            "{continuous_days}/{event_days}"
        );
        assert!(
            !f.exists(&event_old).await,
            "{continuous_days}/{event_days}"
        );
        assert_eq!(
            f.exists(&plain).await,
            continuous_days > 3,
            "{continuous_days}/{event_days}"
        );
    }
}

/// A continuous chunk whose window has passed, but that an event reported
/// after its tiering overlaps, is promoted to event footage, not deleted.
#[tokio::test]
async fn a_late_event_promotes_expiring_footage() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let chunk = f.sealed(cam, 0, now() - days(3)).await;
    let s = settings(RecordingMode::Continuous, 7, 30);
    f.sweeper(vec![(cam.0, s.clone())])
        .sweep_at(now())
        .await
        .unwrap();
    assert_eq!(f.tier(&chunk).await, ChunkTier::Continuous);

    f.review(cam.0, chunk.0.started_at, Some(chunk.0.ended_at))
        .await;
    let report = f
        .sweeper(vec![(cam.0, s)])
        .sweep_at(now() + days(5))
        .await
        .unwrap();
    assert_eq!((report.promoted, report.deleted), (1, 0));
    assert_eq!(f.tier(&chunk).await, ChunkTier::Event);
    assert!(f.exists(&chunk).await);
}

/// Lowering a day window applies to footage already tiered.
#[tokio::test]
async fn a_shorter_window_applies_to_existing_footage() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let chunk = f.sealed(cam, 0, now() - days(5)).await;
    f.sweeper(vec![(cam.0, settings(RecordingMode::Continuous, 30, 30))])
        .sweep_at(now())
        .await
        .unwrap();
    assert!(f.exists(&chunk).await);
    f.sweeper(vec![(cam.0, settings(RecordingMode::Continuous, 2, 30))])
        .sweep_at(now())
        .await
        .unwrap();
    assert!(!f.exists(&chunk).await);
}

/// Over quota, the oldest non-event chunks go first, then events, and
/// deletion stops once the camera fits.
#[tokio::test]
async fn the_quota_evicts_non_event_footage_first() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    // Six 100-byte chunks, oldest first; 0 and 2 are event footage.
    let mut c = Vec::new();
    for i in 0..6u64 {
        c.push(f.sealed(cam, i, now() - days(1) + mins(i as i64 * 2)).await);
    }
    for i in [0, 2] {
        f.review(cam.0, c[i].0.started_at, Some(c[i].0.ended_at))
            .await;
    }
    let s = RecordingSettings {
        quota_bytes: 250,
        ..settings(RecordingMode::Continuous, 0, 0)
    };
    f.sweeper(vec![(cam.0, s.clone())])
        .sweep_at(now())
        .await
        .unwrap();
    let kept: Vec<bool> = futures::future::join_all(c.iter().map(|s| f.exists(s))).await;
    // 600 bytes to 200: the four non-event chunks go, both events stay.
    assert_eq!(kept, [true, false, true, false, false, false]);
    assert_eq!(f.chunks.tiered_bytes(cam.0).await.unwrap(), 200);

    let s = RecordingSettings {
        quota_bytes: 150,
        ..s
    };
    f.sweeper(vec![(cam.0, s)]).sweep_at(now()).await.unwrap();
    assert!(!f.exists(&c[0]).await, "then the oldest event");
    assert!(f.exists(&c[2]).await);
    assert_eq!(f.deleted(cam.0).await, [(DeletionReason::Quota, 5)]);
}

/// The quota neither counts nor evicts a chunk still awaiting its tier:
/// an events-mode camera at quota keeps its fresh footage, whose review
/// items may not be reported yet, and its old event footage alike.
#[tokio::test]
async fn the_quota_spares_chunks_awaiting_their_tier() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let s = RecordingSettings {
        quota_bytes: 250,
        ..settings(RecordingMode::Events, 0, 0)
    };
    // Two old 100-byte chunks an item overlaps: tiered event.
    let mut events = Vec::new();
    for i in 0..2u64 {
        let chunk = f.sealed(cam, i, now() - days(1) + mins(i as i64 * 2)).await;
        f.review(cam.0, chunk.0.started_at, Some(chunk.0.ended_at))
            .await;
        events.push(chunk);
    }
    f.sweeper(vec![(cam.0, s.clone())])
        .sweep_at(now())
        .await
        .unwrap();
    // Three fresh chunks inside the decision delay, the newest under an
    // item reported already: 500 sealed bytes against a 250-byte quota.
    let mut fresh = Vec::new();
    for i in 0..3u64 {
        fresh.push(f.sealed(cam, 10 + i, now() - mins(6 - i as i64 * 2)).await);
    }
    f.review(cam.0, fresh[2].0.started_at, Some(fresh[2].0.ended_at))
        .await;

    let report = f.sweeper(vec![(cam.0, s)]).sweep_at(now()).await.unwrap();
    assert_eq!(report.deleted, 0, "{report:?}");
    for chunk in events.iter().chain(&fresh) {
        assert!(f.exists(chunk).await, "{}", chunk.0.storage_key);
    }
    assert_eq!(f.tier(&fresh[2]).await, ChunkTier::Pending);
}

/// A non-event chunk a review item reported since its tiering overlaps is
/// promoted rather than evicted by the quota, which takes the next
/// non-event chunk before any event.
#[tokio::test]
async fn the_quota_promotes_a_late_event_rather_than_evict_it() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let mut c = Vec::new();
    for i in 0..3u64 {
        c.push(f.sealed(cam, i, now() - days(1) + mins(i as i64 * 2)).await);
    }
    f.review(cam.0, c[0].0.started_at, Some(c[0].0.ended_at))
        .await;
    let s = settings(RecordingMode::Continuous, 0, 0);
    f.sweeper(vec![(cam.0, s.clone())])
        .sweep_at(now())
        .await
        .unwrap();
    assert_eq!(f.tier(&c[0]).await, ChunkTier::Event);
    assert_eq!(f.tier(&c[1]).await, ChunkTier::Continuous);

    // Reported after chunk 1 was tiered continuous.
    f.review(cam.0, c[1].0.started_at, Some(c[1].0.ended_at))
        .await;
    let report = f
        .sweeper(vec![(
            cam.0,
            RecordingSettings {
                quota_bytes: 200,
                ..s
            },
        )])
        .sweep_at(now())
        .await
        .unwrap();
    assert_eq!((report.promoted, report.deleted), (1, 1), "{report:?}");
    assert!(f.exists(&c[0]).await, "the older event stays");
    assert!(f.exists(&c[1]).await, "the late event is kept");
    assert_eq!(f.tier(&c[1]).await, ChunkTier::Event);
    assert!(!f.exists(&c[2]).await, "the non-event chunk goes");
}

/// A chunk the quota promotes ranks with the other events by age: when the
/// quota still needs room, the older promoted chunk goes before a newer
/// event listed in the same batch (adr/0066).
#[tokio::test]
async fn the_quota_ranks_a_promoted_chunk_with_the_events_by_age() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let mut c = Vec::new();
    for i in 0..2u64 {
        c.push(f.sealed(cam, i, now() - days(1) + mins(i as i64 * 2)).await);
    }
    f.review(cam.0, c[1].0.started_at, Some(c[1].0.ended_at))
        .await;
    let s = settings(RecordingMode::Continuous, 0, 0);
    f.sweeper(vec![(cam.0, s.clone())])
        .sweep_at(now())
        .await
        .unwrap();
    assert_eq!(f.tier(&c[0]).await, ChunkTier::Continuous);
    assert_eq!(f.tier(&c[1]).await, ChunkTier::Event);

    // Reported after chunk 0 was tiered continuous; 200 bytes against 150.
    f.review(cam.0, c[0].0.started_at, Some(c[0].0.ended_at))
        .await;
    let report = f
        .sweeper(vec![(
            cam.0,
            RecordingSettings {
                quota_bytes: 150,
                ..s
            },
        )])
        .sweep_at(now())
        .await
        .unwrap();
    assert_eq!((report.promoted, report.deleted), (1, 1), "{report:?}");
    assert!(!f.exists(&c[0]).await, "the older, promoted event goes");
    assert!(f.exists(&c[1]).await, "the newer event stays");
}

/// Promotions stay within the per-sweep budget: each listed chunk costs one
/// unit, so a backlog of late events is promoted a budget at a time and the
/// quota then evicts them oldest first.
#[tokio::test]
async fn quota_promotions_spend_the_budget_and_make_progress() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let mut c = Vec::new();
    for i in 0..5u64 {
        c.push(f.sealed(cam, i, now() - days(1) + mins(i as i64 * 2)).await);
    }
    let s = settings(RecordingMode::Continuous, 0, 0);
    f.sweeper(vec![(cam.0, s.clone())])
        .sweep_at(now())
        .await
        .unwrap();
    // Every chunk gains an event after it was tiered continuous.
    for chunk in &c {
        f.review(cam.0, chunk.0.started_at, Some(chunk.0.ended_at))
            .await;
    }
    let sweeper = f.sweeper_with(
        vec![(
            cam.0,
            RecordingSettings {
                quota_bytes: 250,
                ..s
            },
        )],
        3,
    );
    let first = sweeper.sweep_at(now()).await.unwrap();
    assert_eq!((first.promoted, first.deleted), (3, 0), "{first:?}");
    let second = sweeper.sweep_at(now()).await.unwrap();
    assert_eq!((second.promoted, second.deleted), (2, 1), "{second:?}");
    let third = sweeper.sweep_at(now()).await.unwrap();
    assert_eq!((third.promoted, third.deleted), (0, 2), "{third:?}");
    let kept: Vec<bool> = futures::future::join_all(c.iter().map(|s| f.exists(s))).await;
    assert_eq!(kept, [false, false, false, true, true], "oldest events go");
}

/// A chunk repository that delegates everything to the fixture's, counting
/// the quota's candidate listings.
struct WatchedChunks {
    inner: Arc<dyn ChunkRepo>,
    quota_lists: AtomicUsize,
    /// A hold to place right after the first deletion listing, so that the
    /// listing names chunks held by the time they are reached.
    late_hold: parking_lot::Mutex<Option<(SqlxHoldRepo, Hold)>>,
    /// The disk a deleted chunk's bytes are given back to.
    disk: Option<Arc<eviction::FillingDisk>>,
    /// How many more eviction listings succeed before the database fails.
    eviction_lists: AtomicUsize,
}

impl WatchedChunks {
    fn new(f: &Fixture, late_hold: Option<Hold>) -> Arc<Self> {
        Arc::new(Self {
            late_hold: parking_lot::Mutex::new(late_hold.map(|h| (f.holds(), h))),
            ..Self::over(f)
        })
    }

    /// The fixture's own chunks, only counting.
    fn over(f: &Fixture) -> Self {
        Self {
            inner: f.chunks.clone(),
            quota_lists: AtomicUsize::new(0),
            late_hold: parking_lot::Mutex::new(None),
            disk: None,
            eviction_lists: AtomicUsize::new(usize::MAX),
        }
    }

    async fn listed(&self, chunks: Vec<Chunk>) -> Vec<Chunk> {
        let late = self.late_hold.lock().take();
        if let Some((holds, hold)) = late {
            holds.create(&hold).await.unwrap();
        }
        chunks
    }
}

#[async_trait::async_trait]
impl ChunkRepo for WatchedChunks {
    async fn open(&self, chunk: &Chunk) -> Result<(), falcon_db::DbError> {
        self.inner.open(chunk).await
    }
    async fn seal(
        &self,
        key: &str,
        ended_at: Timestamp,
        size_bytes: u64,
        motion: bool,
    ) -> Result<(), falcon_db::DbError> {
        self.inner.seal(key, ended_at, size_bytes, motion).await
    }
    async fn get(&self, key: &str) -> Result<Option<Chunk>, falcon_db::DbError> {
        self.inner.get(key).await
    }
    async fn footage(
        &self,
        key: &str,
    ) -> Result<Option<falcon_db::ChunkFootage>, falcon_db::DbError> {
        self.inner.footage(key).await
    }
    async fn restore(&self, footage: &falcon_db::ChunkFootage) -> Result<bool, falcon_db::DbError> {
        self.inner.restore(footage).await
    }
    async fn list_open(&self, limit: u32) -> Result<Vec<falcon_db::OpenChunk>, falcon_db::DbError> {
        self.inner.list_open(limit).await
    }
    async fn is_held(&self, key: &str) -> Result<bool, falcon_db::DbError> {
        self.inner.is_held(key).await
    }
    async fn list_eviction_candidates(&self, limit: u32) -> Result<Vec<Chunk>, falcon_db::DbError> {
        let left = self.eviction_lists.load(Ordering::SeqCst);
        let Some(left) = left.checked_sub(1) else {
            return Err(falcon_db::DbError::NotFound {
                entity: "chunks",
                id: "the database is gone".into(),
            });
        };
        self.eviction_lists.store(left, Ordering::SeqCst);
        Ok(self
            .listed(self.inner.list_eviction_candidates(limit).await?)
            .await)
    }
    async fn sealed_bytes(&self) -> Result<u64, falcon_db::DbError> {
        self.inner.sealed_bytes().await
    }
    async fn held_bytes(&self) -> Result<u64, falcon_db::DbError> {
        self.inner.held_bytes().await
    }
    async fn writes_between(
        &self,
        after: Timestamp,
        until: Timestamp,
    ) -> Result<Vec<falcon_db::CameraWrites>, falcon_db::DbError> {
        self.inner.writes_between(after, until).await
    }
    async fn mark_motion_after(
        &self,
        camera_id: CameraId,
        after: Timestamp,
    ) -> Result<u64, falcon_db::DbError> {
        self.inner.mark_motion_after(camera_id, after).await
    }
    async fn list_sealed_in_tier(
        &self,
        camera_id: CameraId,
        tier: ChunkTier,
        ended_before: Timestamp,
        limit: u32,
    ) -> Result<Vec<Chunk>, falcon_db::DbError> {
        self.inner
            .list_sealed_in_tier(camera_id, tier, ended_before, limit)
            .await
    }
    async fn set_tier(&self, key: &str, tier: ChunkTier) -> Result<(), falcon_db::DbError> {
        self.inner.set_tier(key, tier).await
    }
    async fn motion_between(
        &self,
        camera_id: CameraId,
        from: Timestamp,
        to: Timestamp,
    ) -> Result<bool, falcon_db::DbError> {
        self.inner.motion_between(camera_id, from, to).await
    }
    async fn tiered_bytes(&self, camera_id: CameraId) -> Result<u64, falcon_db::DbError> {
        self.inner.tiered_bytes(camera_id).await
    }
    async fn usage_by_tier(
        &self,
        after: Timestamp,
        until: Timestamp,
    ) -> Result<Vec<falcon_db::TierUsage>, falcon_db::DbError> {
        self.inner.usage_by_tier(after, until).await
    }
    async fn list_quota_candidates(
        &self,
        camera_id: CameraId,
        limit: u32,
    ) -> Result<Vec<Chunk>, falcon_db::DbError> {
        self.quota_lists.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .listed(self.inner.list_quota_candidates(camera_id, limit).await?)
            .await)
    }
    async fn delete(
        &self,
        key: &str,
        reason: Option<DeletionReason>,
    ) -> Result<(), falcon_db::DbError> {
        if let Some(disk) = &self.disk
            && let Some(chunk) = self.inner.get(key).await?
        {
            disk.used.fetch_sub(chunk.size_bytes, Ordering::SeqCst);
        }
        self.inner.delete(key, reason).await
    }
    async fn deletions(
        &self,
        camera_id: CameraId,
        from: Timestamp,
        to: Timestamp,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<falcon_db::FootageDeletion>, falcon_db::DbError> {
        self.inner
            .deletions(camera_id, from, to, limit, offset)
            .await
    }
}

/// Promotions do not multiply the quota's database reads: a batch that
/// holds every candidate is listed once however many of its chunks are
/// promoted, and each promoted chunk still goes by its age among the
/// events.
#[tokio::test]
async fn quota_promotions_rank_within_the_listed_batch() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let mut c = Vec::new();
    for i in 0..5u64 {
        c.push(f.sealed(cam, i, now() - days(1) + mins(i as i64 * 2)).await);
    }
    let s = settings(RecordingMode::Continuous, 0, 0);
    f.sweeper(vec![(cam.0, s.clone())])
        .sweep_at(now())
        .await
        .unwrap();
    // Every chunk gains an event after it was tiered continuous.
    for chunk in &c {
        f.review(cam.0, chunk.0.started_at, Some(chunk.0.ended_at))
            .await;
    }
    let chunks = WatchedChunks::new(&f, None);
    let sweeper = RetentionSweeper::new(
        RetentionConfig::new(Duration::from_secs(60)),
        Arc::new(StaticPolicies(vec![(
            cam.0,
            RecordingSettings {
                quota_bytes: 250,
                ..s
            },
        )])),
        f.storage.clone(),
        chunks.clone(),
        f.reviews.clone(),
    );
    let report = sweeper.sweep_at(now()).await.unwrap();
    assert_eq!((report.promoted, report.deleted), (5, 3), "{report:?}");
    assert_eq!(chunks.quota_lists.load(Ordering::SeqCst), 1, "one listing");
    let kept: Vec<bool> = futures::future::join_all(c.iter().map(|s| f.exists(s))).await;
    assert_eq!(kept, [false, false, false, true, true], "oldest events go");
}

mod requeue {
    use proptest::prelude::*;

    use super::*;

    /// A tiered candidate that ended `minute` minutes into the day.
    fn candidate(event: bool, minute: i64) -> Chunk {
        let ended_at = now() - days(1) + mins(minute);
        Chunk {
            storage_key: format!("chunk-{minute}"),
            recording_id: RecordingId::new(),
            camera_id: CameraId::new(),
            started_at: ended_at - mins(1),
            ended_at,
            size_bytes: 100,
            state: ChunkState::Sealed,
            motion: false,
            tier: if event {
                ChunkTier::Event
            } else {
                ChunkTier::Continuous
            },
        }
    }

    /// `list_quota_candidates`' order: non-event before event, then by end.
    fn ranked(set: &[Chunk]) -> Vec<String> {
        let mut set = set.to_vec();
        set.sort_by_key(|c| (c.tier == ChunkTier::Event, c.ended_at));
        set.into_iter().map(|c| c.storage_key).collect()
    }

    fn keys(queue: &VecDeque<Chunk>) -> Vec<String> {
        queue.iter().map(|c| c.storage_key.clone()).collect()
    }

    #[test]
    fn a_promoted_chunk_goes_before_the_first_later_event() {
        let mut queue =
            VecDeque::from([candidate(false, 1), candidate(true, 2), candidate(true, 6)]);
        let mut promoted = candidate(false, 4);
        promoted.tier = ChunkTier::Event;
        requeue_promoted(&mut queue, promoted, false);
        assert_eq!(keys(&queue), ["chunk-1", "chunk-2", "chunk-4", "chunk-6"]);
    }

    #[test]
    fn a_promoted_chunk_past_every_listed_event_waits_for_the_next_listing() {
        let mut queue = VecDeque::from([candidate(false, 1), candidate(true, 2)]);
        let mut promoted = candidate(false, 4);
        promoted.tier = ChunkTier::Event;
        requeue_promoted(&mut queue, promoted.clone(), false);
        assert_eq!(
            keys(&queue),
            ["chunk-1", "chunk-2"],
            "an unlisted event may precede it"
        );
        requeue_promoted(&mut queue, promoted, true);
        assert_eq!(
            keys(&queue),
            ["chunk-1", "chunk-2", "chunk-4"],
            "every candidate was listed"
        );
    }

    proptest! {
        /// Whatever the quota promotes or deletes, what is left of its batch
        /// is always a prefix of what `list_quota_candidates` would list
        /// now, so the in-batch re-rank deletes in exactly the order a
        /// re-listing after every promotion would.
        #[test]
        fn the_queue_stays_a_prefix_of_the_listing(
            events in proptest::collection::vec(any::<bool>(), 0..24),
            limit in 1usize..8,
            promote in proptest::collection::vec(any::<bool>(), 64),
        ) {
            let mut set: Vec<Chunk> = events
                .iter()
                .enumerate()
                .map(|(i, &e)| candidate(e, i64::try_from(i).unwrap()))
                .collect();
            let mut queue = VecDeque::new();
            let mut complete = false;
            for &promote in &promote {
                if queue.is_empty() {
                    let listed = ranked(&set);
                    complete = listed.len() < limit;
                    queue = listed
                        .iter()
                        .take(limit)
                        .map(|k| set.iter().find(|c| &c.storage_key == k).unwrap().clone())
                        .collect();
                }
                let Some(mut chunk) = queue.pop_front() else { break };
                let at = set.iter().position(|c| c.storage_key == chunk.storage_key).unwrap();
                if promote && chunk.tier != ChunkTier::Event {
                    chunk.tier = ChunkTier::Event;
                    set[at].tier = ChunkTier::Event;
                    requeue_promoted(&mut queue, chunk, complete);
                } else {
                    set.remove(at);
                }
                let listing = ranked(&set);
                prop_assert_eq!(&keys(&queue)[..], &listing[..queue.len()]);
            }
        }
    }
}

/// One camera's backlog cannot starve the cameras after it: a sweep that
/// exhausts its budget on a camera starts the next sweep at the camera
/// after it.
#[tokio::test]
async fn a_backlogged_camera_does_not_starve_the_rest() {
    let f = Fixture::new().await;
    let (a, b) = (f.camera().await, f.camera().await);
    for seq in 0..20 {
        f.sealed(a, seq, now() - days(40) + mins(seq as i64)).await;
    }
    let lone = f.sealed(b, 100, now() - days(40)).await;
    let s = settings(RecordingMode::Continuous, 7, 7);
    let sweeper = f.sweeper_with(vec![(a.0, s.clone()), (b.0, s)], 3);
    // Sweep 1 spends the budget on camera a; sweep 2 starts at camera b.
    for _ in 0..2 {
        sweeper.sweep_at(now()).await.unwrap();
    }
    assert!(
        !f.exists(&lone).await,
        "camera b's expired chunk is deleted"
    );
}

/// The per-sweep budget counts chunks tiered and deleted across the fleet;
/// the remainder goes next sweep.
#[tokio::test]
async fn the_budget_caps_work_per_sweep() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    for seq in 0..5 {
        f.sealed(cam, seq, now() - days(40) + mins(seq as i64))
            .await;
    }
    let sweeper = f.sweeper_with(vec![(cam.0, settings(RecordingMode::Continuous, 7, 7))], 3);
    // Sweep 1 tiers three; sweep 2 tiers two and deletes one; ...
    let mut deleted = 0;
    for _ in 0..6 {
        let r = sweeper.sweep_at(now()).await.unwrap();
        assert!(r.tiered + r.deleted <= 3, "{r:?}");
        deleted += r.deleted;
    }
    assert_eq!(deleted, 5);
}

/// #31 (d): eight cameras at the shortest chunk `storage.chunk_duration`
/// allows (2 s) seal 14,400 chunks an hour. At the production tunables
/// retention keeps up with them: after every sweep no chunk that has waited
/// out the decision delay is still waiting for its tier, and an hour of
/// discarded footage is gone once the last of it has waited.
#[tokio::test]
async fn retention_keeps_up_with_eight_cameras_for_an_hour() {
    const CAMERAS: usize = 8;
    let chunk = Duration::from_secs(2);
    let hour = Duration::from_secs(3600);
    let per_camera = hour.as_secs() / chunk.as_secs();

    let f = Fixture::new().await;
    let mut cams = Vec::new();
    for _ in 0..CAMERAS {
        cams.push(f.camera().await);
    }
    let config = RetentionConfig::new(chunk);
    let (interval, delay) = (config.sweep_interval, config.decision_delay);
    let events = settings(RecordingMode::Events, 7, 7);
    let sweeper = RetentionSweeper::new(
        config,
        Arc::new(StaticPolicies(
            cams.iter().map(|c| (c.0, events.clone())).collect(),
        )),
        f.storage.clone(),
        f.chunks.clone(),
        f.reviews.clone(),
    );

    // Chunk `k` of every camera ends at `start + k * 2 s`.
    let start = now() - days(1);
    let ends = |k: u64| after(start, chunk.saturating_mul(u32::try_from(k).unwrap()));
    let mut sealed = 0u64;
    let mut deleted = 0usize;
    let mut sweep_at = start;
    while deleted < CAMERAS * usize::try_from(per_camera).unwrap() {
        sweep_at = after(sweep_at, interval);
        assert!(
            sweep_at <= after(start, hour + delay + interval.saturating_mul(2)),
            "retention fell behind: {deleted} chunks deleted"
        );
        // The recorders seal what ended since the last sweep.
        while sealed < per_camera && ends(sealed + 1) <= sweep_at {
            sealed += 1;
            for &(camera_id, recording_id) in &cams {
                let key = format!("c/{camera_id}/chunk-{sealed:08}.chunk");
                let ended_at = ends(sealed);
                f.chunks
                    .open(&Chunk {
                        storage_key: key.clone(),
                        recording_id,
                        camera_id,
                        started_at: ends(sealed - 1),
                        ended_at,
                        size_bytes: 0,
                        state: ChunkState::Open,
                        motion: false,
                        tier: ChunkTier::Pending,
                    })
                    .await
                    .unwrap();
                f.chunks.seal(&key, ended_at, 100, false).await.unwrap();
            }
        }
        let report = sweeper.sweep_at(sweep_at).await.unwrap();
        deleted += report.deleted;
        for &(camera_id, _) in &cams {
            let waiting = f
                .chunks
                .list_sealed_in_tier(camera_id, ChunkTier::Pending, before(sweep_at, delay), 1)
                .await
                .unwrap();
            assert!(
                waiting.is_empty(),
                "a chunk that waited out the decision delay is still pending after the sweep \
                 at {sweep_at}: {:?}",
                waiting.first().map(|c| c.ended_at)
            );
        }
    }
}

/// adr/0046: each camera is swept by its stored settings, read afresh
/// every sweep; a camera with none keeps its footage forever.
#[tokio::test]
async fn camera_policies_read_each_cameras_stored_settings() {
    let f = Fixture::new().await;
    let repo = Arc::new(SqlxCameraRepo::new(f.pool.clone()));
    let (stored, _) = f.camera().await;
    let (bare, _) = f.camera().await;
    let first = settings(RecordingMode::Events, 1, 2);
    repo.set_recording(stored, Some(first.clone()))
        .await
        .unwrap();
    let policies = CameraRecordingPolicies::new(repo.clone());
    let got: HashMap<_, _> = policies.current().await.unwrap().into_iter().collect();
    assert_eq!(got.len(), 2);
    assert_eq!(got[&stored], first);
    assert_eq!(got[&bare], RecordingSettings::keep_forever());

    let second = settings(RecordingMode::Motion, 3, 4);
    repo.set_recording(stored, Some(second.clone()))
        .await
        .unwrap();
    let got: HashMap<_, _> = policies.current().await.unwrap().into_iter().collect();
    assert_eq!(got[&stored], second, "a change applies at the next sweep");
}

/// Fake pressure source: reports `initial` until the first `resample`,
/// then `after_resample` — deterministic eviction-loop driving.
struct FakePressure {
    free: std::sync::atomic::AtomicU64,
    after_resample: u64,
}

impl FakePressure {
    fn new(initial: u64, after_resample: u64) -> Arc<Self> {
        Arc::new(Self {
            free: std::sync::atomic::AtomicU64::new(initial),
            after_resample,
        })
    }
}

impl falcon_storage::DiskPressure for FakePressure {
    fn free_bytes(&self) -> Option<u64> {
        Some(self.free.load(std::sync::atomic::Ordering::Relaxed))
    }
    fn resample(&self) {
        self.free
            .store(self.after_resample, std::sync::atomic::Ordering::Relaxed);
    }
    fn evicts_below(&self, _bytes: u64) {}
}

struct EvictionFixture {
    f: Fixture,
    sweeper: RetentionSweeper,
    /// Oldest first: four chunks of an ended recording, then two of the
    /// active one.
    sealed: Vec<Seeded>,
    /// The active recording's chunk still being written.
    open: Seeded,
    health_sub: falcon_core::EventStream,
}

/// Seed 4 old sealed chunks in a *completed* recording, 2 fresh sealed
/// chunks and 1 open chunk in an *active* recording, and wire eviction
/// with the given pressure numbers.
async fn eviction_fixture(
    pressure: Arc<FakePressure>,
    watermark: u64,
    hysteresis: u64,
) -> EvictionFixture {
    use falcon_core::{BroadcastEventBus, EventBus};

    let f = Fixture::new().await;
    let (cam_id, ended_rid) = f.camera().await;
    let recordings = SqlxRecordingRepo::new(f.pool.clone());
    recordings
        .end(
            ended_rid,
            Timestamp::now() - days(25),
            falcon_db::RecordingStatus::Completed,
        )
        .await
        .unwrap();
    let active_rid = recordings.start(cam_id, Timestamp::now()).await.unwrap().id;

    let mut sealed = Vec::new();
    for i in 0..4 {
        sealed.push(
            f.sealed(
                (cam_id, ended_rid),
                i,
                Timestamp::now() - days(30 - i as i64),
            )
            .await,
        );
    }
    for i in 0..2 {
        sealed.push(
            f.sealed(
                (cam_id, active_rid),
                10 + i,
                Timestamp::now() - mins(10 - i as i64),
            )
            .await,
        );
    }
    let open = f
        .chunk(
            (cam_id, active_rid),
            20,
            Timestamp::now(),
            ChunkState::Open,
            false,
        )
        .await;

    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let health_sub = bus.subscribe();
    let sweeper = f
        // Keep forever: eviction must ignore every setting.
        .sweeper(vec![(cam_id, RecordingSettings::keep_forever())])
        .with_disk_eviction(
            pressure as Arc<dyn falcon_storage::DiskPressure>,
            EvictionConfig {
                horizon: Duration::ZERO,
                watermark_bytes: watermark,
                hysteresis_bytes: hysteresis,
            },
            bus,
        );
    EvictionFixture {
        f,
        sweeper,
        sealed,
        open,
        health_sub,
    }
}

impl EvictionFixture {
    /// Seal `count` chunks older than all others whose deletion fails, and
    /// return their keys.
    async fn stuck(&self, count: u32) -> Vec<String> {
        let oldest = &self.sealed[0].0;
        let mut stuck = Vec::new();
        for i in 0..count {
            // No storage key: deleting its object fails every time.
            let key = format!("../stuck-{i}");
            let ended_at = oldest.started_at - mins(i64::from(i) + 1);
            let chunk = Chunk {
                storage_key: key.clone(),
                started_at: ended_at - mins(1),
                ended_at,
                state: ChunkState::Open,
                ..oldest.clone()
            };
            self.f.chunks.open(&chunk).await.unwrap();
            let sealed = self.f.chunks.seal(&key, ended_at, 100, false).await;
            sealed.unwrap();
            stuck.push(key);
        }
        stuck
    }
}

async fn health_statuses(sub: &mut falcon_core::EventStream) -> Vec<falcon_core::HealthStatus> {
    use futures::StreamExt as _;
    let mut out = Vec::new();
    while let Ok(Some(evt)) = tokio::time::timeout(Duration::from_millis(20), sub.next()).await {
        if let falcon_core::EventPayload::SystemHealth(h) = evt.payload {
            assert_eq!(h.component, "storage:disk");
            out.push(h.status);
        }
    }
    out
}

/// Below the watermark, the oldest sealed chunks are evicted one small
/// batch at a time — ignoring every recording setting — and eviction stops
/// at the first batch that clears watermark + hysteresis, recovering the
/// `storage:disk` component.
#[tokio::test]
async fn eviction_frees_the_oldest_batch_and_recovers() {
    // Start at 500 free (watermark 1000); after the first batch, resample
    // reports 2000 ≥ target 1500 → stop + recover.
    let mut e = eviction_fixture(FakePressure::new(500, 2000), 1000, 500).await;
    let evicted = e.sweeper.evict_if_pressured().await.unwrap();
    assert_eq!(evicted, EVICTION_BATCH as usize);
    let (gone, kept) = e.sealed.split_at(EVICTION_BATCH as usize);
    for s in gone {
        assert!(!e.f.exists(s).await, "oldest first");
    }
    for s in kept {
        assert!(e.f.exists(s).await, "eviction stops at the target");
    }
    use falcon_core::HealthStatus;
    assert_eq!(
        health_statuses(&mut e.health_sub).await,
        vec![HealthStatus::Degraded, HealthStatus::Up]
    );
}

/// Candidates exhausted while still below target — eviction takes every
/// sealed chunk, an active recording's included, stops (loudly), stays
/// degraded, and never touches the open chunk.
#[tokio::test]
async fn eviction_stops_when_sealed_chunks_run_out() {
    // Even after resample, free (900) stays below target (1500).
    let mut e = eviction_fixture(FakePressure::new(500, 900), 1000, 500).await;
    let evicted = e.sweeper.evict_if_pressured().await.unwrap();
    assert_eq!(evicted, e.sealed.len());
    for s in &e.sealed {
        assert!(!e.f.exists(s).await);
    }
    assert!(e.f.exists(&e.open).await, "an open chunk is never evicted");
    use falcon_core::HealthStatus;
    // Degraded only — no recovery while still below the watermark.
    assert_eq!(
        health_statuses(&mut e.health_sub).await,
        vec![HealthStatus::Degraded]
    );
}

/// Chunks that cannot be deleted are passed over: the pass takes the ones
/// behind them and ends, however long the disk stays full.
#[tokio::test]
async fn eviction_goes_on_past_chunks_it_cannot_delete() {
    let e = eviction_fixture(FakePressure::new(500, 900), 1000, 500).await;
    let stuck = e.stuck(EVICTION_BATCH).await;
    // The loop yields only to the database, so the timeout can still fire.
    let pass = tokio::time::timeout(Duration::from_secs(10), e.sweeper.evict_if_pressured());
    let evicted = pass.await.expect("the pass ends").unwrap();
    assert_eq!(evicted, e.sealed.len());
    for s in &e.sealed {
        assert!(!e.f.exists(s).await);
    }
    for key in &stuck {
        assert!(e.f.chunks.get(key).await.unwrap().is_some(), "for a retry");
    }
}

/// Sixteen chunks that fail to delete are the store failing: the pass gives
/// up there, and one short of that it goes on.
#[tokio::test]
async fn eviction_gives_up_after_sixteen_failed_deletes() {
    for (failing, taken) in [(15, true), (16, false)] {
        let e = eviction_fixture(FakePressure::new(500, 900), 1000, 500).await;
        let stuck = e.stuck(failing).await;
        let evicted = e.sweeper.evict_if_pressured().await.unwrap();
        let expected = if taken { e.sealed.len() } else { 0 };
        assert_eq!(evicted, expected, "{failing} failing");
        for s in &e.sealed {
            assert_eq!(e.f.exists(s).await, !taken, "{failing} failing");
        }
        for key in &stuck {
            assert!(e.f.chunks.get(key).await.unwrap().is_some(), "for a retry");
        }
    }
}

/// Above the watermark nothing is deleted.
#[tokio::test]
async fn no_eviction_above_watermark() {
    let mut e = eviction_fixture(FakePressure::new(5_000, 5_000), 1000, 500).await;
    let evicted = e.sweeper.evict_if_pressured().await.unwrap();
    assert_eq!(evicted, 0);
    for s in e.sealed.iter().chain(std::iter::once(&e.open)) {
        assert!(e.f.exists(s).await);
    }
    assert!(health_statuses(&mut e.health_sub).await.is_empty());
}

/// The sweeper returns as soon as it is cancelled.
#[tokio::test]
async fn run_returns_when_cancelled() {
    let f = Fixture::new().await;
    let sweeper = f.sweeper(Vec::new());
    let cancel = CancellationToken::new();
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), sweeper.run(cancel))
        .await
        .unwrap()
        .unwrap();
}

/// Issue #72: neither a sweep nor an eviction deletes from a store that is
/// not the database's, or touches the rows of the footage it should hold.
#[tokio::test]
async fn nothing_is_deleted_from_a_store_that_does_not_match() {
    let e = eviction_fixture(FakePressure::new(50, 1_000), 100, 50).await;
    let store = crate::test_helpers::foreign_store(&e.f.storage).await;
    let identities = StoreIdentities::new(vec![store.clone()]);
    let sweeper = e.sweeper.with_identities(identities);
    let before =
        e.f.chunks
            .list_eviction_candidates(100)
            .await
            .unwrap()
            .len();

    sweeper.evict_if_pressured().await.unwrap_err();
    sweeper.sweep_once().await.unwrap_err();
    let after =
        e.f.chunks
            .list_eviction_candidates(100)
            .await
            .unwrap()
            .len();
    assert_eq!(after, before);

    store.adopt().await.unwrap();
    assert!(sweeper.evict_if_pressured().await.unwrap() > 0);
}

/// Retention holds (adr/0066).
mod holds {
    use proptest::prelude::*;

    use super::*;

    /// Eviction whose disk never recovers: it takes everything it may.
    fn evicting(sweeper: RetentionSweeper) -> RetentionSweeper {
        let bus = Arc::new(falcon_core::BroadcastEventBus::new(64));
        sweeper.with_disk_eviction(
            FakePressure::new(0, 0),
            EvictionConfig {
                horizon: Duration::ZERO,
                watermark_bytes: 1000,
                hysteresis_bytes: 0,
            },
            bus,
        )
    }

    /// Releasing a hold makes its chunks eligible at the very next pass, on
    /// each path that deletes: the discard tier, a day window, the quota and
    /// disk pressure.
    #[tokio::test]
    async fn a_released_chunk_goes_at_the_next_pass_on_every_path() {
        let discard = settings(RecordingMode::Events, 0, 0);
        let expired = settings(RecordingMode::Continuous, 1, 1);
        let over_quota = RecordingSettings {
            quota_bytes: 50,
            ..settings(RecordingMode::Continuous, 0, 0)
        };
        for (path, s) in [
            ("discard", Some(discard)),
            ("expiry", Some(expired)),
            ("quota", Some(over_quota)),
            ("pressure", None),
        ] {
            let f = Fixture::new().await;
            let cam = f.camera().await;
            let held = f.sealed(cam, 0, now() - days(3)).await;
            let free = f.sealed(cam, 1, now() - days(2)).await;
            let hold = f.hold(cam.0, held.0.started_at, held.0.ended_at).await;
            let pressure = s.is_none();
            let s = s.unwrap_or_else(RecordingSettings::keep_forever);
            let sweeper = evicting(f.sweeper(vec![(cam.0, s)]));
            let pass = || async {
                if pressure {
                    sweeper.evict_if_pressured().await.unwrap()
                } else {
                    sweeper.sweep_at(now()).await.unwrap().deleted
                }
            };
            assert_eq!(pass().await, 1, "{path}");
            assert!(!f.exists(&free).await, "{path}");
            assert_eq!(pass().await, 0, "{path}: nothing left to delete");
            assert!(f.exists(&held).await, "{path}: held");

            f.holds().delete(hold).await.unwrap();
            assert_eq!(pass().await, 1, "{path}");
            assert!(!f.exists(&held).await, "{path}: released");
        }
    }

    /// Held bytes count towards the quota: a hold displaces the camera's
    /// other footage instead of adding to its share.
    #[tokio::test]
    async fn held_bytes_count_towards_the_quota() {
        let f = Fixture::new().await;
        let cam = f.camera().await;
        let mut c = Vec::new();
        for i in 0..4u64 {
            c.push(f.sealed(cam, i, now() - days(1) + mins(i as i64 * 2)).await);
        }
        f.hold(cam.0, c[0].0.started_at, c[1].0.ended_at).await;
        // Four chunks of 100 bytes, two of them held.
        let s = RecordingSettings {
            quota_bytes: 300,
            ..settings(RecordingMode::Continuous, 0, 0)
        };
        let report = f.sweeper(vec![(cam.0, s)]).sweep_at(now()).await.unwrap();
        assert_eq!((report.tiered, report.deleted), (4, 1));
        let kept: Vec<bool> = futures::future::join_all(c.iter().map(|s| f.exists(s))).await;
        assert_eq!(kept, [true, true, false, true]);
    }

    /// A hold placed after a pass listed its chunks still stops the
    /// deletion of one it has not reached.
    #[tokio::test]
    async fn a_hold_placed_after_the_listing_is_honoured() {
        let f = Fixture::new().await;
        let cam = f.camera().await;
        let listed = f.sealed(cam, 0, now() - days(3)).await;
        let sweeper = f.sweeper(Vec::new());
        f.hold(cam.0, listed.0.started_at, listed.0.ended_at).await;
        assert_eq!(
            sweeper
                .delete_logged(&listed.0, DeletionReason::Expired)
                .await,
            Deletion::Held
        );
        assert!(f.exists(&listed).await);
    }

    /// A chunk the quota pass finds held after listing it is passed over, and
    /// the pass goes on to the next ones until the camera fits.
    #[tokio::test]
    async fn the_quota_pass_goes_on_past_a_chunk_held_since_its_listing() {
        let f = Fixture::new().await;
        let cam = f.camera().await;
        let mut c = Vec::new();
        for i in 0..4u64 {
            c.push(f.sealed(cam, i, now() - days(1) + mins(i as i64 * 2)).await);
        }
        let late = range_hold(cam.0, c[0].0.started_at, c[0].0.ended_at);
        // Four chunks of 100 bytes: two must go.
        let s = RecordingSettings {
            quota_bytes: 200,
            ..settings(RecordingMode::Continuous, 0, 0)
        };
        let mut sweeper = f.sweeper(vec![(cam.0, s)]);
        let chunks = WatchedChunks::new(&f, Some(late));
        sweeper.chunks = chunks.clone();
        let report = sweeper.sweep_at(now()).await.unwrap();
        assert_eq!(report.deleted, 2, "{report:?}");
        assert_eq!(chunks.quota_lists.load(Ordering::SeqCst), 1, "one listing");
        let kept: Vec<bool> = futures::future::join_all(c.iter().map(|s| f.exists(s))).await;
        assert_eq!(kept, [true, false, false, true]);
    }

    /// Eviction likewise: the held chunk stays, is not counted as evicted,
    /// and the rest of the batch still goes.
    #[tokio::test]
    async fn eviction_goes_on_past_a_chunk_held_since_its_listing() {
        // The first batch, of two chunks, clears the target.
        let mut e = eviction_fixture(FakePressure::new(500, 2000), 1000, 500).await;
        let oldest = &e.sealed[0].0;
        let late = range_hold(oldest.camera_id, oldest.started_at, oldest.ended_at);
        e.sweeper.chunks = WatchedChunks::new(&e.f, Some(late));
        assert_eq!(e.sweeper.evict_if_pressured().await.unwrap(), 1);
        let kept: Vec<bool> =
            futures::future::join_all(e.sealed.iter().map(|s| e.f.exists(s))).await;
        assert_eq!(kept, [true, false, true, true, true, true]);
    }

    /// Who holds a span, `at` minutes into the day for `len` of them.
    #[derive(Debug, Clone, Copy)]
    enum Holder {
        Range,
        Item,
        /// An item analysis has not closed, so its span has no end.
        OpenItem,
        Export,
    }

    fn holder() -> impl Strategy<Value = Holder> {
        prop_oneof![
            Just(Holder::Range),
            Just(Holder::Item),
            Just(Holder::OpenItem),
            Just(Holder::Export),
        ]
    }

    fn mode() -> impl Strategy<Value = RecordingMode> {
        prop_oneof![
            Just(RecordingMode::Continuous),
            Just(RecordingMode::Motion),
            Just(RecordingMode::Events),
        ]
    }

    fn tier() -> impl Strategy<Value = ChunkTier> {
        prop_oneof![
            Just(ChunkTier::Pending),
            Just(ChunkTier::Discard),
            Just(ChunkTier::Continuous),
            Just(ChunkTier::Event),
        ]
    }

    proptest! {
        // Each case is a database of its own.
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Whatever the tiers, windows, quota and holds, no sweep and no
        /// eviction deletes a chunk an active hold touches, while a disk
        /// that stays full takes every other one; and once the holds are
        /// released, those go too.
        #[test]
        fn no_pass_deletes_a_held_chunk(
            // Minute `i` of a day three days ago, of one of two cameras.
            chunks in proptest::collection::vec((any::<bool>(), tier(), any::<bool>()), 1..12),
            holds in proptest::collection::vec(
                (any::<bool>(), holder(), 0i64..720, 0i64..240), 0..5),
            mode in mode(),
            (continuous_days, event_days) in (0u32..5, 0u32..5),
            quota_bytes in 0u64..800,
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let f = Fixture::new().await;
                let cams = [f.camera().await, f.camera().await];
                let secs = SignedDuration::from_secs;
                let day = now() - days(3);
                let mut seeded = Vec::new();
                for (i, &(cam, tier, motion)) in (0u64..).zip(&chunks) {
                    let ended_at = day + mins(i as i64 + 1);
                    let c = f
                        .chunk(cams[usize::from(cam)], i, ended_at, ChunkState::Sealed, motion)
                        .await;
                    f.chunks.set_tier(&c.0.storage_key, tier).await.unwrap();
                    seeded.push(c);
                }
                // The spans held, an open one to no end.
                let mut spans = Vec::new();
                let (mut created, mut exports) = (Vec::new(), Vec::new());
                for &(cam, holder, at, len) in &holds {
                    let camera_id = cams[usize::from(cam)].0;
                    let (from, to) = (day + secs(at), day + secs(at + len));
                    let end = (!matches!(holder, Holder::OpenItem)).then_some(to);
                    match holder {
                        Holder::Range => created.push(f.hold(camera_id, from, to).await),
                        Holder::Item | Holder::OpenItem => {
                            let item = ReviewItemRow {
                                id: ReviewItemId::new(),
                                camera_id,
                                severity: ReviewSeverity::Alert,
                                started_at: from,
                                ended_at: end,
                                labels: Vec::new(),
                                label_scores: std::collections::BTreeMap::new(),
                                zones: Vec::new(),
                                recording_id: None,
                                segment_id: None,
                                acknowledged_at: None,
                                bookmarked_at: None,
                                // Not event footage: only the hold keeps it.
                                false_positive_at: Some(now()),
                            };
                            f.reviews.upsert(&item).await.unwrap();
                            let hold = Hold {
                                id: HoldId::new(),
                                camera_id,
                                review_item_id: Some(item.id),
                                from,
                                to: end,
                                created_by: "user:a".into(),
                                created_at: now(),
                            };
                            f.holds().create(&hold).await.unwrap();
                            created.push(hold.id);
                        }
                        Holder::Export => {
                            let export = ExportId::new();
                            let lease = Timestamp::now() + SignedDuration::from_hours(1);
                            let range = ClipRange { camera_id, from, to };
                            f.holds()
                                .hold_export(export, range, "user:a", lease)
                                .await
                                .unwrap();
                            exports.push(export);
                        }
                    }
                    spans.push((camera_id, from, end));
                }
                let held = |c: &Chunk| {
                    spans.iter().any(|&(camera, from, to)| {
                        camera == c.camera_id
                            && from <= c.ended_at
                            && to.is_none_or(|to| to >= c.started_at)
                    })
                };

                let s = RecordingSettings {
                    quota_bytes,
                    ..settings(mode, continuous_days, event_days)
                };
                let policies = cams.iter().map(|c| (c.0, s.clone())).collect();
                let sweeper = evicting(f.sweeper(policies));
                for _ in 0..2 {
                    sweeper.sweep_at(now()).await.unwrap();
                    for c in seeded.iter().filter(|c| held(&c.0)) {
                        assert!(f.exists(c).await, "a sweep deleted held {:?}", c.0);
                    }
                }
                sweeper.evict_if_pressured().await.unwrap();
                for c in &seeded {
                    assert_eq!(f.exists(c).await, held(&c.0), "eviction: {:?}", c.0);
                }

                for id in created {
                    f.holds().delete(id).await.unwrap();
                }
                for export in exports {
                    f.holds().release_export(export).await.unwrap();
                }
                sweeper.evict_if_pressured().await.unwrap();
                for c in &seeded {
                    assert!(!f.exists(c).await, "released: {:?}", c.0);
                }
            });
        }
    }
}
