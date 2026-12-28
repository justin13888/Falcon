//! Eviction by write-bandwidth horizon and store quota (adr/0066).

use std::sync::atomic::AtomicU64;

use falcon_core::{
    BroadcastEventBus, Event, EventBus, EventPayload, EventStream, EvictionLimit,
    FootageEvictedEvent, HealthStatus,
};
use falcon_storage::DiskPressure;
use futures::FutureExt as _;
use futures::StreamExt as _;
use proptest::prelude::*;
use tokio::task::unconstrained;

use super::*;

/// Every seeded chunk is this big, and a minute long.
const CHUNK: u64 = 100;

/// A disk of `capacity` bytes that holds the seeded chunks and nothing else.
pub(super) struct FillingDisk {
    capacity: u64,
    pub(super) used: AtomicU64,
    /// What eviction last said it keeps free.
    evicts_below: AtomicU64,
}

impl FillingDisk {
    fn new(capacity: u64) -> Arc<Self> {
        Arc::new(Self {
            capacity,
            used: AtomicU64::new(0),
            evicts_below: AtomicU64::new(0),
        })
    }

    fn free(&self) -> u64 {
        self.capacity
            .checked_sub(self.used.load(Ordering::SeqCst))
            .expect("a write failed on a full disk")
    }
}

impl DiskPressure for FillingDisk {
    fn free_bytes(&self) -> Option<u64> {
        Some(self.free())
    }
    fn resample(&self) {}
    fn evicts_below(&self, bytes: u64) {
        self.evicts_below.store(bytes, Ordering::SeqCst);
    }
}

fn config(horizon: Duration) -> EvictionConfig {
    EvictionConfig {
        horizon,
        watermark_bytes: 0,
        hysteresis_bytes: 0,
    }
}

const fn minutes(m: u64) -> Duration {
    Duration::from_secs(m * 60)
}

/// A sweeper that evicts from `disk`, whose space its deletions give back.
fn on_disk(
    f: &Fixture,
    disk: &Arc<FillingDisk>,
    config: EvictionConfig,
) -> (RetentionSweeper, EventStream) {
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(4096));
    let events = bus.subscribe();
    let mut sweeper = f
        .sweeper(Vec::new())
        .with_disk_eviction(disk.clone(), config, bus);
    sweeper.chunks = Arc::new(WatchedChunks {
        disk: Some(disk.clone()),
        ..WatchedChunks::over(f)
    });
    (sweeper, events)
}

fn under_quota(f: &Fixture, quota: u64, config: EvictionConfig) -> (RetentionSweeper, EventStream) {
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(4096));
    let events = bus.subscribe();
    let sweeper = f.sweeper(Vec::new()).with_store_quota(quota, config, bus);
    (sweeper, events)
}

/// Every event published so far.
fn published(events: &mut EventStream) -> Vec<EventPayload> {
    // Unconstrained, or the runtime's budget ends the reading early.
    std::iter::from_fn(|| unconstrained(events.next()).now_or_never().flatten())
        .map(|Event { payload, .. }| payload)
        .collect()
}

fn evictions(events: &mut EventStream) -> Vec<FootageEvictedEvent> {
    published(events)
        .into_iter()
        .filter_map(|payload| match payload {
            EventPayload::FootageEvicted(evicted) => Some(evicted),
            _ => None,
        })
        .collect()
}

async fn survivors(f: &Fixture, seeded: &[Seeded]) -> Vec<bool> {
    futures::future::join_all(seeded.iter().map(|s| f.exists(s))).await
}

impl Fixture {
    /// A chunk of each `tier`, a minute apart, the last ending at `now()`.
    async fn tiered(&self, cam: (CameraId, RecordingId), tiers: &[ChunkTier]) -> Vec<Seeded> {
        let mut seeded = Vec::new();
        for (i, &tier) in (0i64..).zip(tiers) {
            let ended_at = now() - mins(tiers.len() as i64 - 1 - i);
            let c = self.sealed(cam, i as u64, ended_at).await;
            self.chunks.set_tier(&c.0.storage_key, tier).await.unwrap();
            seeded.push(c);
        }
        seeded
    }

    /// Hold exactly `chunks`, which follow one another.
    async fn hold_oldest(&self, camera_id: CameraId, chunks: &[Seeded]) {
        let (first, last) = (&chunks[0].0, &chunks[chunks.len() - 1].0);
        let to = last.ended_at - SignedDuration::from_secs(1);
        self.hold(camera_id, first.started_at, to).await;
    }
}

/// Issue #74: two cameras record for hours onto a disk that holds half an
/// hour of them. Every write finds room, the horizon is kept free, the
/// oldest non-event footage goes first, and event and held footage stays.
#[tokio::test]
async fn recording_goes_on_as_the_disk_fills() {
    let f = Fixture::new().await;
    let cams = [f.camera().await, f.camera().await];
    // 200 bytes a minute, so ten minutes of writing is 2,000.
    let disk = FillingDisk::new(6_000);
    let (sweeper, mut events) = on_disk(&f, &disk, config(minutes(10)));
    let start = now() - mins(180);
    let mut seeded: Vec<(Seeded, bool)> = Vec::new();
    let mut deleted = 0;
    for minute in 0..180u64 {
        let at = start + mins(minute as i64 + 1);
        for (i, &cam) in cams.iter().enumerate() {
            disk.used.fetch_add(CHUNK, Ordering::SeqCst);
            disk.free();
            let c = f.sealed(cam, minute, at).await;
            // Three spells the first camera must keep: two events, one of
            // which nobody tiered, and a hold.
            let kept = i == 0 && [20, 40, 60].contains(&minute);
            let (from, to) = (at - mins(1), at);
            let middle = from + SignedDuration::from_secs(30);
            match minute {
                20 | 40 if kept => f.review(cam.0, middle, Some(middle)).await,
                60 if kept => {
                    let second = SignedDuration::from_secs(1);
                    f.hold(cam.0, from + second, to - second).await;
                }
                _ => {}
            }
            if minute == 20 && kept {
                f.chunks
                    .set_tier(&c.0.storage_key, ChunkTier::Event)
                    .await
                    .unwrap();
            }
            seeded.push((c, kept));
        }
        deleted += sweeper.evict_at(at).await.unwrap();
        // Rates settle once the cameras have written for a while.
        if minute >= 10 {
            assert_eq!(disk.evicts_below.load(Ordering::SeqCst), 2_000);
            assert!(disk.free() >= 2_000, "minute {minute}: {}", disk.free());
        }
    }

    let mut oldest_left = None;
    for (c, kept) in &seeded {
        let there = f.exists(c).await;
        if *kept {
            assert!(there, "event and held footage stays: {:?}", c.0);
        } else if there {
            oldest_left.get_or_insert(c.0.ended_at);
        } else {
            assert_eq!(oldest_left, None, "newer footage went first: {:?}", c.0);
        }
    }
    // The disk is used up to the horizon, not beyond need.
    assert!(disk.free() <= 2_000 + 2 * CHUNK, "{}", disk.free());

    let told = evictions(&mut events);
    assert_eq!(told.iter().map(|e| e.chunks).sum::<u64>(), deleted as u64);
    assert!(told.iter().all(|e| e.event_chunks == 0));
    let bytes: u64 = told.iter().map(|e| e.bytes).sum();
    assert_eq!(bytes, deleted as u64 * CHUNK);
}

/// Event footage goes only once nothing else is left, the oldest first, and
/// one event per camera tells what went.
#[tokio::test]
async fn event_footage_goes_last_and_each_camera_is_told_of_its_own() {
    use ChunkTier::{Continuous, Discard, Event, Pending};
    let f = Fixture::new().await;
    let (a, b) = (f.camera().await, f.camera().await);
    let ours = f.tiered(a, &[Event, Continuous, Event, Pending]).await;
    let theirs = f.tiered(b, &[Discard]).await;
    let disk = FillingDisk::new(1_000);
    disk.used.store(5 * CHUNK, Ordering::SeqCst);
    // 500 bytes are free: 900 takes the three others and one event.
    let (sweeper, mut events) = on_disk(
        &f,
        &disk,
        EvictionConfig {
            watermark_bytes: 900,
            ..config(Duration::ZERO)
        },
    );
    assert_eq!(sweeper.evict_at(now()).await.unwrap(), 4);
    assert_eq!(survivors(&f, &ours).await, [false, false, true, false]);
    assert_eq!(survivors(&f, &theirs).await, [false]);
    let evicted = falcon_db::DeletionReason::Evicted;
    assert_eq!(f.deleted(a.0).await, [(evicted, 3)]);
    assert_eq!(f.deleted(b.0).await, [(evicted, 1)]);

    let told = published(&mut events);
    let health: Vec<_> = told
        .iter()
        .filter_map(|p| match p {
            EventPayload::SystemHealth(h) => Some((h.component.as_str(), h.status)),
            _ => None,
        })
        .collect();
    assert_eq!(
        health,
        [
            ("storage:disk", HealthStatus::Degraded),
            ("storage:disk", HealthStatus::Up)
        ]
    );
    let mut evicted: Vec<_> = told
        .into_iter()
        .filter_map(|p| match p {
            EventPayload::FootageEvicted(e) => Some(e),
            _ => None,
        })
        .collect();
    evicted.sort_by_key(|e| e.chunks);
    assert_eq!(
        evicted,
        [
            FootageEvictedEvent {
                camera_id: b.0,
                limit: EvictionLimit::Disk,
                chunks: 1,
                event_chunks: 0,
                bytes: CHUNK,
                started_at: theirs[0].0.started_at,
                ended_at: theirs[0].0.ended_at,
            },
            FootageEvictedEvent {
                camera_id: a.0,
                limit: EvictionLimit::Disk,
                chunks: 3,
                event_chunks: 1,
                bytes: 3 * CHUNK,
                started_at: ours[0].0.started_at,
                ended_at: ours[3].0.ended_at,
            },
        ]
    );
}

/// The limit's health recovers after the last footage it took is told of,
/// not before, so whoever listens can tell one spell from the next
/// (adr/0072), however many passes a spell takes.
#[tokio::test]
async fn a_spell_ends_after_its_last_footage_is_told() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    f.tiered(cam, &[ChunkTier::Continuous; 30]).await;
    let disk = FillingDisk::new(30 * CHUNK);
    disk.used.store(30 * CHUNK, Ordering::SeqCst);
    let (sweeper, mut events) = on_disk(
        &f,
        &disk,
        EvictionConfig {
            watermark_bytes: 20 * CHUNK,
            ..config(Duration::ZERO)
        },
    );
    let mut told = || {
        published(&mut events)
            .into_iter()
            .map(|payload| match payload {
                EventPayload::FootageEvicted(e) => format!("evicted {}", e.chunks),
                EventPayload::SystemHealth(h) => format!("{:?}", h.status),
                other => format!("unexpected {other:?}"),
            })
            .collect::<Vec<_>>()
    };
    sweeper.evict_at(now()).await.unwrap();
    assert_eq!(told(), ["Degraded", "evicted 16"]);
    sweeper.evict_at(now()).await.unwrap();
    assert_eq!(told(), ["evicted 4", "Up"]);
}

/// An event reported since a chunk was tiered, or before it was, keeps it:
/// it is ranked with the events, by age, before any of those goes.
#[tokio::test]
async fn a_late_event_is_ranked_with_the_events() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let c = f
        .tiered(
            cam,
            &[
                ChunkTier::Continuous,
                ChunkTier::Event,
                ChunkTier::Continuous,
                ChunkTier::Pending,
            ],
        )
        .await;
    for late in [&c[0].0, &c[3].0] {
        let middle = late.started_at + SignedDuration::from_secs(30);
        f.review(cam.0, middle, Some(middle)).await;
    }
    let disk = FillingDisk::new(400);
    disk.used.store(400, Ordering::SeqCst);
    let evict = |watermark_bytes| {
        let config = EvictionConfig {
            watermark_bytes,
            ..config(Duration::ZERO)
        };
        on_disk(&f, &disk, config).0
    };
    assert_eq!(evict(100).evict_at(now()).await.unwrap(), 1);
    assert_eq!(survivors(&f, &c).await, [true, true, false, true]);
    assert_eq!(evict(200).evict_at(now()).await.unwrap(), 1);
    assert_eq!(survivors(&f, &c).await, [false, true, false, true]);
    assert_eq!(f.tier(&c[3]).await, ChunkTier::Event);
}

/// A store too small for the horizon keeps half its room for footage, not
/// counting what a hold pins, which eviction cannot free.
#[tokio::test]
async fn a_small_store_keeps_half_its_footage() {
    for held in [0usize, 4] {
        let f = Fixture::new().await;
        let cam = f.camera().await;
        let c = f.tiered(cam, &[ChunkTier::Continuous; 10]).await;
        if held > 0 {
            f.hold_oldest(cam.0, &c[..held]).await;
        }
        let disk = FillingDisk::new(1_000);
        disk.used.store(1_000, Ordering::SeqCst);
        let (sweeper, _events) = on_disk(&f, &disk, config(minutes(60)));
        for _ in 0..2 {
            sweeper.evict_at(now()).await.unwrap();
            let gone = (10 - held) / 2;
            let left = survivors(&f, &c).await;
            assert_eq!(left.iter().filter(|there| !**there).count(), gone);
            assert!(left[..held].iter().all(|there| *there), "held");
            assert!(left[held + gone..].iter().all(|there| *there), "newest");
        }
    }
}

/// `storage.store_quota_bytes`: with no disk to measure, the footage itself
/// is measured against the quota, less the horizon.
#[tokio::test]
async fn a_store_quota_bounds_all_footage() {
    let f = Fixture::new().await;
    let (a, b) = (f.camera().await, f.camera().await);
    let ours = f.tiered(a, &[ChunkTier::Continuous; 6]).await;
    let theirs = f.tiered(b, &[ChunkTier::Event; 2]).await;
    // 800 bytes stored. The cameras write 200 a minute between them.
    let (sweeper, mut events) = under_quota(&f, 1_100, config(minutes(2)));
    assert_eq!(sweeper.evict_at(now()).await.unwrap(), 1);
    assert_eq!(survivors(&f, &theirs).await, [true, true]);
    assert_eq!(
        survivors(&f, &ours).await,
        [false, true, true, true, true, true]
    );
    assert_eq!(sweeper.evict_at(now()).await.unwrap(), 0, "within it now");
    let told = published(&mut events);
    assert!(told.iter().any(|p| matches!(
        p,
        EventPayload::FootageEvicted(e)
            if e.limit == EvictionLimit::StoreQuota && e.camera_id == a.0
    )));
    assert!(told.iter().any(|p| matches!(
        p,
        EventPayload::SystemHealth(h) if h.component == "storage:quota"
    )));

    // Long after the last write there is no rate, but the quota still holds.
    let later = now() + days(1);
    let (sweeper, _events) = under_quota(&f, 500, config(minutes(2)));
    assert_eq!(sweeper.evict_at(later).await.unwrap(), 3);
    assert_eq!(f.chunks.sealed_bytes().await.unwrap(), 400);
}

/// Issue #46: of several servers on one database only the one on duty
/// deletes footage. Off duty, neither a sweep nor an eviction does anything.
#[tokio::test]
async fn only_a_server_on_duty_sweeps_and_evicts() {
    let f = Fixture::new().await;
    let (swept, evicted) = (f.camera().await, f.camera().await);
    // Past its window, and the last footage eviction would turn to.
    let old = f.sealed(swept, 0, Timestamp::now() - days(10)).await;
    let key = &old.0.storage_key;
    f.chunks.set_tier(key, ChunkTier::Event).await.unwrap();
    let recent = f.tiered(evicted, &[ChunkTier::Continuous; 2]).await;
    let left = async || {
        let recent = survivors(&f, &recent).await;
        (f.exists(&old).await, recent[0], recent[1])
    };
    for (on_duty, expected) in [(false, (true, true, true)), (true, (false, false, true))] {
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        // Both timers are due at once. Asked for the second time it stops
        // after that turn, which it finishes.
        let (cancel, asked) = (CancellationToken::new(), AtomicUsize::new(0));
        let sweeper = f
            .sweeper(vec![(swept.0, settings(RecordingMode::Continuous, 1, 1))])
            .with_store_quota(CHUNK * 3 / 2, config(Duration::ZERO), bus)
            .while_on_duty({
                let cancel = cancel.clone();
                move || {
                    if asked.fetch_add(1, Ordering::SeqCst) == 1 {
                        cancel.cancel();
                    }
                    on_duty
                }
            });
        sweeper.run(cancel).await.unwrap();
        assert_eq!(left().await, expected, "on duty: {on_duty}");
    }
}

/// Eviction under a quota goes on past its start by the hysteresis, but by
/// no more than a tenth of the quota, or the default margin would empty a
/// small one.
#[tokio::test]
async fn the_hysteresis_of_a_store_quota_is_at_most_a_tenth_of_it() {
    // A tenth of 1,000 is one chunk; one free byte more takes a second.
    for (hysteresis_bytes, evicted) in [(0, 1), (99, 1), (100, 2), (536_870_912, 2)] {
        let f = Fixture::new().await;
        let cam = f.camera().await;
        f.tiered(cam, &[ChunkTier::Continuous; 10]).await;
        let config = EvictionConfig {
            hysteresis_bytes,
            ..config(Duration::ZERO)
        };
        let (sweeper, _events) = under_quota(&f, 1_000, config);
        assert_eq!(
            sweeper.evict_at(now()).await.unwrap(),
            evicted,
            "hysteresis {hysteresis_bytes}"
        );
    }
}

/// The horizon claims half of what a quota leaves for footage no hold pins:
/// with most of it held, the rest is not all evicted.
#[tokio::test]
async fn a_mostly_held_store_quota_keeps_half_of_the_rest() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let c = f.tiered(cam, &[ChunkTier::Continuous; 10]).await;
    f.hold_oldest(cam.0, &c[..6]).await;
    let (sweeper, _events) = under_quota(&f, 1_000, config(minutes(60)));
    assert_eq!(sweeper.evict_at(now()).await.unwrap(), 2);
    assert_eq!(sweeper.evict_at(now()).await.unwrap(), 0, "settled");
    let left = survivors(&f, &c).await;
    assert_eq!(left[..6], [true; 6], "held");
    assert_eq!(left[6..], [false, false, true, true], "the oldest went");
}

/// What a pass deleted before the database failed is told all the same.
#[tokio::test]
async fn a_pass_that_fails_half_way_tells_what_it_deleted() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let c = f.tiered(cam, &[ChunkTier::Continuous; 5]).await;
    let disk = FillingDisk::new(5 * CHUNK);
    disk.used.store(5 * CHUNK, Ordering::SeqCst);
    let everything = EvictionConfig {
        watermark_bytes: u64::MAX,
        ..config(Duration::ZERO)
    };
    let (mut sweeper, mut events) = on_disk(&f, &disk, everything);
    sweeper.chunks = Arc::new(WatchedChunks {
        disk: Some(disk),
        eviction_lists: AtomicUsize::new(1),
        ..WatchedChunks::over(&f)
    });
    sweeper.evict_at(now()).await.unwrap_err();
    assert_eq!(survivors(&f, &c).await, [false, false, true, true, true]);
    assert_eq!(
        evictions(&mut events),
        [FootageEvictedEvent {
            camera_id: cam.0,
            limit: EvictionLimit::Disk,
            chunks: 2,
            event_chunks: 0,
            bytes: 2 * CHUNK,
            started_at: c[0].0.started_at,
            ended_at: c[1].0.ended_at,
        }]
    );
}

/// Neither limit installed, nothing goes however full the store.
#[tokio::test]
async fn without_a_limit_nothing_is_evicted() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let c = f.tiered(cam, &[ChunkTier::Continuous; 3]).await;
    let sweeper = f.sweeper(Vec::new());
    assert_eq!(sweeper.evict_at(now()).await.unwrap(), 0);
    assert_eq!(survivors(&f, &c).await, [true; 3]);
}

/// A pass deletes as many chunks as it takes to outpace the cameras: eight
/// of them at the shortest chunk seal 240 a minute.
#[tokio::test]
async fn a_pass_outpaces_short_chunks() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let second = SignedDuration::from_secs(1);
    for i in 0..400u64 {
        f.sealed(cam, i, now() - second * i32::try_from(i).unwrap())
            .await;
    }
    let disk = FillingDisk::new(400 * CHUNK);
    disk.used.store(400 * CHUNK, Ordering::SeqCst);
    let everything = EvictionConfig {
        watermark_bytes: u64::MAX,
        ..config(Duration::ZERO)
    };
    let (sweeper, _events) = on_disk(&f, &disk, everything);
    // 400 sealed in ten minutes is 40 a minute.
    assert_eq!(sweeper.evict_at(now()).await.unwrap(), 160);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Whatever the tiers, sizes of store and horizon, one settled check
    /// leaves the horizon free or half the store, takes an event only when
    /// no other footage is left, and takes the oldest of each kind.
    #[test]
    fn eviction_keeps_the_newest_of_each_kind(
        events in proptest::collection::vec(any::<bool>(), 1..16),
        spare in 0u64..1_600,
        horizon in 0u64..40,
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let f = Fixture::new().await;
            let cam = f.camera().await;
            let tiers: Vec<_> = events
                .iter()
                .map(|e| if *e { ChunkTier::Event } else { ChunkTier::Continuous })
                .collect();
            let c = f.tiered(cam, &tiers).await;
            let used = c.len() as u64 * CHUNK;
            let disk = FillingDisk::new(used + spare);
            disk.used.store(used, Ordering::SeqCst);
            let (sweeper, _events) = on_disk(&f, &disk, config(minutes(horizon)));
            sweeper.evict_at(now()).await.unwrap();

            let wanted = (horizon * CHUNK).min(disk.capacity / 2);
            assert!(disk.free() >= wanted, "{} of {wanted}", disk.free());
            if disk.used.load(Ordering::SeqCst) < used {
                assert!(disk.free() < wanted + CHUNK, "no more than it takes");
            }
            let left = survivors(&f, &c).await;
            // In eviction order what went is a prefix.
            let (others, kept): (Vec<_>, Vec<_>) =
                left.iter().zip(&events).partition(|(_, event)| !**event);
            let order: Vec<bool> = others.into_iter().chain(kept).map(|(l, _)| *l).collect();
            assert!(order.is_sorted(), "{order:?}");
        });
    }
}
