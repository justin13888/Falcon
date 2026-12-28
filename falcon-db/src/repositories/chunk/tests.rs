use jiff::SignedDuration;

use super::*;
use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
use crate::repositories::hold::held_chunk;
use crate::repositories::hold::{Hold, HoldRepo, SqlxHoldRepo};
use crate::repositories::recording::{RecordingRepo, SqlxRecordingRepo};
use crate::repositories::review::{ReviewRepo, SqlxReviewRepo};
use crate::repositories::segment::{SegmentRepo, SqlxSegmentRepo};
use crate::testing::contract_tests;
use crate::time::SqlTimestamp;
use crate::types::{Camera, Segment};
use crate::types::{ChunkState, Recording, RecordingStatus};
use falcon_core::RecordingId;
use falcon_core::{
    CameraState, ClipRange, ExportId, HoldId, ReviewItemId, ReviewItemRow, ReviewSeverity,
    SegmentId,
};

contract_tests!(
    open_seal_get_round_trip,
    expiry_and_eviction_feeds_take_sealed_chunks_by_end,
    tiers_partition_the_expiry_feed,
    motion_between_sees_only_sealed_chunks_with_motion,
    late_motion_marks_only_pending_sealed_chunks_ending_after_it,
    quota_counts_tiered_bytes_and_evicts_events_last,
    eviction_lists_every_cameras_events_last,
    writes_are_summed_by_camera_over_chunk_ends,
    usage_is_split_by_camera_and_tier_and_windowed_by_end,
    held_chunks_leave_every_deletion_feed,
    delete_cascades_to_the_fragment_index,
    deletions_are_kept_by_hour_and_reason,
    footage_comes_back_whole_and_once,
    restoring_an_open_chunk_replaces_its_first_fragments,
    footage_is_not_restored_over_other_rows,
);

async fn setup(pool: Pool) -> (Pool, CameraId, RecordingId) {
    let id = CameraId::new();
    let cam = Camera {
        id,
        name: id.to_string(),
        url: "rtsp://".into(),
        transport: "tcp".into(),
        state: CameraState::Disabled,
        state_detail: None,
        created_at: Timestamp::now(),
        updated_at: Timestamp::now(),
    };
    SqlxCameraRepo::new(pool.clone())
        .create(&cam)
        .await
        .unwrap();
    let rec = SqlxRecordingRepo::new(pool.clone())
        .start(cam.id, Timestamp::now())
        .await
        .unwrap();
    (pool, cam.id, rec.id)
}

fn chunk(cam: CameraId, rec: RecordingId, n: u32, started_at: Timestamp) -> Chunk {
    Chunk {
        storage_key: format!("cameras/{cam}/chunk-{n:08}.chunk"),
        recording_id: rec,
        camera_id: cam,
        started_at,
        ended_at: started_at,
        size_bytes: 0,
        state: ChunkState::Open,
        motion: false,
        tier: ChunkTier::Pending,
    }
}

async fn open_seal_get_round_trip(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let repo = SqlxChunkRepo::new(pool);
    let started = Timestamp::now();
    let c = chunk(cam, rec, 0, started);
    repo.open(&c).await.unwrap();
    assert_eq!(repo.get(&c.storage_key).await.unwrap().unwrap(), c);
    assert_eq!(
        repo.list_open(10).await.unwrap(),
        vec![OpenChunk {
            chunk: c.clone(),
            writer: ChunkWriter::Own
        }]
    );

    let ended = started + SignedDuration::from_secs(60);
    repo.seal(&c.storage_key, ended, 4096, true).await.unwrap();
    let sealed = repo.get(&c.storage_key).await.unwrap().unwrap();
    assert_eq!(sealed.state, ChunkState::Sealed);
    assert_eq!(sealed.ended_at, ended);
    assert_eq!(sealed.size_bytes, 4096);
    assert!(sealed.motion, "the seal records the motion mark");
    assert_eq!(sealed.tier, ChunkTier::Pending, "sealing decides no tier");
    assert!(repo.list_open(10).await.unwrap().is_empty());

    let missing = repo.seal("nope", ended, 1, false).await.unwrap_err();
    assert!(matches!(missing, DbError::NotFound { .. }));
    let dup = repo.open(&c).await.unwrap_err();
    assert!(matches!(dup, DbError::Conflict { .. }));
}

/// Retention sees only sealed chunks that ended before the cutoff, of
/// its own camera, oldest end first; eviction sees every camera's.
async fn expiry_and_eviction_feeds_take_sealed_chunks_by_end(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let repo = SqlxChunkRepo::new(pool);
    let base = Timestamp::now() - SignedDuration::from_hours(48);
    for n in [2u32, 0, 1] {
        let start = base + SignedDuration::from_mins(i64::from(n));
        let c = chunk(cam, rec, n, start);
        repo.open(&c).await.unwrap();
        repo.seal(
            &c.storage_key,
            start + SignedDuration::from_secs(60),
            1,
            false,
        )
        .await
        .unwrap();
    }
    // Open, and older than every cutoff: never retention's to take.
    repo.open(&chunk(cam, rec, 9, base - SignedDuration::from_hours(1)))
        .await
        .unwrap();

    let cutoff = base + SignedDuration::from_secs(150);
    let expired = repo
        .list_sealed_in_tier(cam, ChunkTier::Pending, cutoff, 10)
        .await
        .unwrap();
    let names: Vec<_> = expired.iter().map(|c| c.storage_key.as_str()).collect();
    assert_eq!(
        names,
        [
            format!("cameras/{cam}/chunk-00000000.chunk"),
            format!("cameras/{cam}/chunk-00000001.chunk"),
        ]
    );
    assert!(
        repo.list_sealed_in_tier(CameraId::new(), ChunkTier::Pending, cutoff, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let oldest = repo.list_eviction_candidates(2).await.unwrap();
    assert_eq!(oldest, expired);
}

/// Migration 0010 turns every pre-chunk segment, which was its own
/// object, into a sealed one-fragment chunk at offset 0, so it stays
/// readable and retention can delete it. SQLite only: a PostgreSQL
/// database is new with this backend, so none holds pre-chunk rows.
#[tokio::test]
async fn migration_0010_turns_each_legacy_segment_into_a_chunk() {
    let pool = Pool::connect(&falcon_core::DatabaseConfig {
        url: "sqlite::memory:".into(),
        max_connections: 1,
        ..falcon_core::DatabaseConfig::default()
    })
    .await
    .unwrap();
    for sql in [
        include_str!("../../../migrations/sqlite/0001_init.sql"),
        include_str!("../../../migrations/sqlite/0002_face_recognition.sql"),
        include_str!("../../../migrations/sqlite/0003_audit.sql"),
        include_str!("../../../migrations/sqlite/0004_recording_init_key.sql"),
        include_str!("../../../migrations/sqlite/0005_audio_events.sql"),
        include_str!("../../../migrations/sqlite/0006_camera_zones.sql"),
        include_str!("../../../migrations/sqlite/0007_event_footage_linkage.sql"),
        include_str!("../../../migrations/sqlite/0008_face_match_enrollment_is_a_hint.sql"),
        include_str!("../../../migrations/sqlite/0009_event_journal.sql"),
    ] {
        sqlx::raw_sql(sql).execute(pool.sqlite()).await.unwrap();
    }
    let cam = CameraId::new();
    let rec = RecordingId::new();
    let now = SqlTimestamp(Timestamp::now());
    sqlx::query(
        "INSERT INTO cameras (id, name, url, created_at, updated_at) VALUES (?, 'c', 'rtsp://', ?, ?)",
    )
    .bind(cam.to_string())
    .bind(now)
    .bind(now)
    .execute(pool.sqlite())
    .await
    .unwrap();
    sqlx::query("INSERT INTO recordings (id, camera_id, started_at) VALUES (?, ?, ?)")
        .bind(rec.to_string())
        .bind(cam.to_string())
        .bind(now)
        .execute(pool.sqlite())
        .await
        .unwrap();
    for (sequence, size, key) in [(0i64, 100i64, "k/seg-0.m4s"), (1, 200, "k/seg-1.m4s")] {
        sqlx::query(
            "INSERT INTO segments (id, recording_id, camera_id, sequence, started_at, \
             duration_seconds, size_bytes, storage_key, content_type) \
             VALUES (?, ?, ?, ?, ?, 2.0, ?, ?, 'video/iso.segment')",
        )
        .bind(SegmentId::new().to_string())
        .bind(rec.to_string())
        .bind(cam.to_string())
        .bind(sequence)
        .bind(now)
        .bind(size)
        .bind(key)
        .execute(pool.sqlite())
        .await
        .unwrap();
    }

    for sql in [
        include_str!("../../../migrations/sqlite/0010_chunked_storage.sql"),
        include_str!("../../../migrations/sqlite/0011_camera_masks.sql"),
        include_str!("../../../migrations/sqlite/0012_review_items.sql"),
        include_str!("../../../migrations/sqlite/0013_identity.sql"),
        include_str!("../../../migrations/sqlite/0015_recording_tiers.sql"),
    ] {
        sqlx::raw_sql(sql).execute(pool.sqlite()).await.unwrap();
    }

    let chunks = SqlxChunkRepo::new(pool.clone());
    let segments = SqlxSegmentRepo::new(pool);
    for (key, size) in [("k/seg-0.m4s", 100u64), ("k/seg-1.m4s", 200)] {
        let chunk = chunks.get(key).await.unwrap().unwrap();
        assert_eq!(chunk.state, ChunkState::Sealed);
        assert_eq!(chunk.size_bytes, size);
        // Migration 0015: footage from before tiers stays continuous.
        assert_eq!(chunk.tier, ChunkTier::Continuous);
        assert!(chunk.motion);
        assert_eq!(chunk.recording_id, rec);
        let fragments = segments.list_for_chunk(key).await.unwrap();
        assert_eq!(fragments.len(), 1);
        assert_eq!(fragments[0].byte_offset, 0);
        assert_eq!(fragments[0].size_bytes, size);
    }
}

/// Open, then seal, chunk `n` of `minutes` length starting `start`.
async fn sealed(
    repo: &SqlxChunkRepo,
    (cam, rec): (CameraId, RecordingId),
    n: u32,
    start: Timestamp,
    size: u64,
    motion: bool,
) -> Chunk {
    let c = chunk(cam, rec, n, start);
    repo.open(&c).await.unwrap();
    repo.seal(
        &c.storage_key,
        start + SignedDuration::from_secs(60),
        size,
        motion,
    )
    .await
    .unwrap();
    repo.get(&c.storage_key).await.unwrap().unwrap()
}

/// A chunk leaves the pending feed once tiered and appears in its
/// tier's feed only; an unknown key is `NotFound`.
async fn tiers_partition_the_expiry_feed(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let repo = SqlxChunkRepo::new(pool);
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let a = sealed(&repo, (cam, rec), 0, base, 1, false).await;
    let b = sealed(
        &repo,
        (cam, rec),
        1,
        base + SignedDuration::from_mins(1),
        1,
        false,
    )
    .await;
    let now = Timestamp::now();
    let keys =
        |chunks: Vec<Chunk>| -> Vec<String> { chunks.into_iter().map(|c| c.storage_key).collect() };

    repo.set_tier(&a.storage_key, ChunkTier::Event)
        .await
        .unwrap();
    assert_eq!(
        keys(
            repo.list_sealed_in_tier(cam, ChunkTier::Pending, now, 10)
                .await
                .unwrap()
        ),
        [b.storage_key.clone()]
    );
    assert_eq!(
        keys(
            repo.list_sealed_in_tier(cam, ChunkTier::Event, now, 10)
                .await
                .unwrap()
        ),
        [a.storage_key.clone()]
    );
    assert!(
        repo.list_sealed_in_tier(cam, ChunkTier::Event, base, 10)
            .await
            .unwrap()
            .is_empty(),
        "only chunks that ended before the bound"
    );
    assert_eq!(
        repo.get(&a.storage_key).await.unwrap().unwrap().tier,
        ChunkTier::Event
    );
    assert!(matches!(
        repo.set_tier("nope", ChunkTier::Discard).await.unwrap_err(),
        DbError::NotFound { .. }
    ));
}

/// The pre/post-roll check sees a sealed chunk with motion overlapping
/// the range, inclusively, and nothing else.
async fn motion_between_sees_only_sealed_chunks_with_motion(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let repo = SqlxChunkRepo::new(pool);
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let min = |m: i64| base + SignedDuration::from_mins(m);
    // [0, 1] still, [1, 2] motion, [5, 5] open (unsealed).
    sealed(&repo, (cam, rec), 0, min(0), 1, false).await;
    sealed(&repo, (cam, rec), 1, min(1), 1, true).await;
    repo.open(&chunk(cam, rec, 5, min(5))).await.unwrap();

    assert!(repo.motion_between(cam, min(2), min(3)).await.unwrap());
    assert!(
        repo.motion_between(cam, min(0), min(1)).await.unwrap(),
        "touching counts"
    );
    assert!(!repo.motion_between(cam, min(3), min(10)).await.unwrap());
    assert!(
        !repo
            .motion_between(CameraId::new(), min(0), min(3))
            .await
            .unwrap()
    );
}

/// Late motion (adr/0066) marks the camera's sealed chunks still
/// awaiting their tier that end after it, and nothing else: not a chunk
/// ending at it, not an open one (the recorder marks that in memory),
/// not a tiered one, not another camera's.
async fn late_motion_marks_only_pending_sealed_chunks_ending_after_it(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let repo = SqlxChunkRepo::new(pool.clone());
    let (other, other_rec) = {
        let (_, c, r) = setup(pool).await;
        (c, r)
    };
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let min = |m: i64| base + SignedDuration::from_mins(m);
    // Chunks span [m, m + 1] minutes.
    let before = sealed(&repo, (cam, rec), 0, min(0), 1, false).await;
    let onset = sealed(&repo, (cam, rec), 1, min(1), 1, false).await;
    let tiered = sealed(&repo, (cam, rec), 2, min(2), 1, false).await;
    repo.set_tier(&tiered.storage_key, ChunkTier::Continuous)
        .await
        .unwrap();
    let after = sealed(&repo, (cam, rec), 3, min(3), 1, false).await;
    let open = chunk(cam, rec, 4, min(4));
    repo.open(&open).await.unwrap();
    let elsewhere = sealed(&repo, (other, other_rec), 9, min(3), 1, false).await;

    // Motion from the end of chunk 0, inside chunk 1.
    assert_eq!(repo.mark_motion_after(cam, min(1)).await.unwrap(), 2);
    let motion = |c: &Chunk| {
        let repo = repo.clone();
        let key = c.storage_key.clone();
        async move { repo.get(&key).await.unwrap().unwrap().motion }
    };
    assert!(!motion(&before).await, "a chunk ending at the onset");
    assert!(motion(&onset).await);
    assert!(!motion(&tiered).await, "a chunk already tiered");
    assert!(motion(&after).await);
    assert!(!motion(&open).await, "an open chunk");
    assert!(!motion(&elsewhere).await, "another camera's chunk");
    assert_eq!(
        repo.mark_motion_after(cam, min(1)).await.unwrap(),
        0,
        "marking again changes nothing"
    );
}

/// The quota counts tiered sealed bytes only, never takes a chunk
/// awaiting its tier, and evicts every non-event chunk before any event
/// chunk, oldest first within each.
async fn quota_counts_tiered_bytes_and_evicts_events_last(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let repo = SqlxChunkRepo::new(pool);
    assert_eq!(repo.tiered_bytes(cam).await.unwrap(), 0);
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let min = |m: i64| base + SignedDuration::from_mins(m);
    let old_event = sealed(&repo, (cam, rec), 0, min(0), 100, true).await;
    let continuous = sealed(&repo, (cam, rec), 1, min(1), 200, true).await;
    // Sealed but awaiting its tier: neither counted nor a candidate.
    let _pending = sealed(&repo, (cam, rec), 2, min(2), 300, true).await;
    repo.set_tier(&old_event.storage_key, ChunkTier::Event)
        .await
        .unwrap();
    repo.set_tier(&continuous.storage_key, ChunkTier::Continuous)
        .await
        .unwrap();
    repo.open(&chunk(cam, rec, 9, min(9))).await.unwrap();

    assert_eq!(repo.tiered_bytes(cam).await.unwrap(), 300);
    let order: Vec<_> = repo
        .list_quota_candidates(cam, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.storage_key)
        .collect();
    assert_eq!(order, [continuous.storage_key, old_event.storage_key]);
    assert_eq!(repo.tiered_bytes(CameraId::new()).await.unwrap(), 0);
}

/// Usage sums each camera's sealed chunks per tier, and its window takes
/// a chunk by its end, exclusive of the start and inclusive of the end.
/// Held bytes are counted once however many holds pin them, and the
/// oldest is the oldest no hold pins.
async fn usage_is_split_by_camera_and_tier_and_windowed_by_end(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let (_, other, other_rec) = setup(pool.clone()).await;
    let holds = SqlxHoldRepo::new(pool.clone());
    let repo = SqlxChunkRepo::new(pool);
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let min = |m: i64| base + SignedDuration::from_mins(m);
    assert!(repo.usage_by_tier(min(0), min(9)).await.unwrap().is_empty());
    // Chunk n ends at minute n + 1.
    for (n, size, tier) in [
        (0, 1, ChunkTier::Continuous),
        (1, 10, ChunkTier::Continuous),
        (2, 100, ChunkTier::Continuous),
        (3, 1_000, ChunkTier::Event),
    ] {
        let c = sealed(&repo, (cam, rec), n, min(i64::from(n)), size, false).await;
        repo.set_tier(&c.storage_key, tier).await.unwrap();
    }
    sealed(&repo, (other, other_rec), 0, min(1), 7, false).await;
    repo.open(&chunk(cam, rec, 9, min(9))).await.unwrap();

    let usage = || async {
        let mut usage = repo.usage_by_tier(min(1), min(3)).await.unwrap();
        usage.sort_by_key(|u| std::cmp::Reverse(u.bytes));
        usage
    };
    let row = |camera_id, tier, bytes, window_bytes, oldest| TierUsage {
        camera_id,
        tier,
        bytes,
        window_bytes,
        held_bytes: 0,
        oldest_unheld_at: Some(min(oldest)),
    };
    assert_eq!(
        usage().await,
        [
            row(cam, ChunkTier::Event, 1_000, 0, 4),
            row(cam, ChunkTier::Continuous, 111, 110, 1),
            row(other, ChunkTier::Pending, 7, 7, 2),
        ]
    );

    // Chunk 0 held twice over, and all of the event footage.
    for second in [30, 30, 210] {
        let at = base + SignedDuration::from_secs(second);
        holds
            .create(&Hold {
                id: HoldId::new(),
                camera_id: cam,
                review_item_id: None,
                from: at,
                to: Some(at),
                created_by: "user:a".into(),
                created_at: base,
            })
            .await
            .unwrap();
    }
    assert_eq!(
        usage().await,
        [
            TierUsage {
                held_bytes: 1_000,
                oldest_unheld_at: None,
                ..row(cam, ChunkTier::Event, 1_000, 0, 4)
            },
            TierUsage {
                held_bytes: 1,
                ..row(cam, ChunkTier::Continuous, 111, 110, 2)
            },
            row(other, ChunkTier::Pending, 7, 7, 2),
        ]
    );
}

/// Eviction's feed crosses cameras: whatever is not an event goes by
/// age, a chunk awaiting its tier among it, then the events by age.
async fn eviction_lists_every_cameras_events_last(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let (_, other, other_rec) = setup(pool.clone()).await;
    let repo = SqlxChunkRepo::new(pool);
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let min = |m: i64| base + SignedDuration::from_mins(m);
    let (a, b) = ((cam, rec), (other, other_rec));
    for (of, n, tier) in [
        (a, 0u32, ChunkTier::Event),
        (b, 1, ChunkTier::Continuous),
        (a, 2, ChunkTier::Pending),
        (b, 3, ChunkTier::Event),
        (b, 4, ChunkTier::Discard),
        (a, 5, ChunkTier::Continuous),
    ] {
        let c = sealed(&repo, of, n, min(i64::from(n)), 10, false).await;
        repo.set_tier(&c.storage_key, tier).await.unwrap();
    }
    repo.open(&chunk(cam, rec, 9, min(-9))).await.unwrap();
    let listed = repo.list_eviction_candidates(10).await.unwrap();
    let order: Vec<_> = listed.iter().map(|c| c.started_at).collect();
    assert_eq!(order, [1, 2, 4, 5, 0, 3].map(min));
    assert_eq!(repo.list_eviction_candidates(2).await.unwrap(), listed[..2]);
    assert_eq!(repo.sealed_bytes().await.unwrap(), 60, "never the open one");
}

/// The write-rate reading: chunks by when they end, spans by when they
/// start, nothing for a camera that sealed nothing.
async fn writes_are_summed_by_camera_over_chunk_ends(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let (_, other, other_rec) = setup(pool.clone()).await;
    let repo = SqlxChunkRepo::new(pool);
    assert_eq!(repo.sealed_bytes().await.unwrap(), 0);
    let base = Timestamp::now() - SignedDuration::from_hours(1);
    let min = |m: i64| base + SignedDuration::from_mins(m);
    // Each a minute long: the first ends as the span opens, the last
    // after it closes.
    let mut c = Vec::new();
    for n in 0..4u32 {
        c.push(sealed(&repo, (cam, rec), n, min(i64::from(n)), 1 << n, false).await);
    }
    sealed(&repo, (other, other_rec), 0, min(-30), 100, false).await;
    repo.open(&chunk(cam, rec, 9, min(2))).await.unwrap();
    let writes = repo
        .writes_between(c[0].ended_at, c[2].ended_at)
        .await
        .unwrap();
    assert_eq!(
        writes,
        [CameraWrites {
            camera_id: cam,
            chunks: 2,
            bytes: 0b110,
            started_at: c[1].started_at,
            ended_at: c[2].ended_at,
        }]
    );
}

/// The feed is read every minute on a full disk, so it walks its index
/// in order (migration 0023), however many event chunks are older than
/// the footage it wants.
#[tokio::test]
async fn the_eviction_feed_is_read_in_index_order() {
    let db = crate::testing::TestDb::sqlite().await;
    let pool = &db.pool;
    let plan = |sql: &'static str| async move {
        sqlx::query(sql)
            .bind(SqlTimestamp(Timestamp::now()))
            .fetch_all(pool.sqlite())
            .await
            .unwrap()
            .iter()
            .map(|row| sqlx::Row::get::<String, _>(row, "detail"))
            .collect::<Vec<_>>()
            .join("; ")
    };
    let feed = plan(concat!(
        "EXPLAIN QUERY PLAN SELECT * FROM chunks WHERE state = 'sealed' AND NOT ",
        held_chunk!("$1"),
        " ORDER BY CASE WHEN tier = 'event' THEN 1 ELSE 0 END ASC, ended_at ASC LIMIT 2"
    ))
    .await;
    assert!(feed.contains("idx_chunks_eviction"), "{feed}");
    assert!(!feed.contains("TEMP B-TREE"), "{feed}");
    let total =
        plan("EXPLAIN QUERY PLAN SELECT SUM(size_bytes), $1 FROM chunks WHERE state = 'sealed'")
            .await;
    assert!(
        total.contains("COVERING INDEX idx_chunks_eviction"),
        "{total}"
    );
}

/// A hold takes each chunk it touches out of every feed retention
/// deletes from, while it is still tiered and counted. It holds on its
/// own camera only, an open review item's to no end, an export's until
/// its lease ends.
async fn held_chunks_leave_every_deletion_feed(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let (_, other, other_rec) = setup(pool.clone()).await;
    let repo = SqlxChunkRepo::new(pool.clone());
    let holds = SqlxHoldRepo::new(pool.clone());
    let now = Timestamp::now();
    let base = now - SignedDuration::from_hours(1);
    let min = |m: i64| base + SignedDuration::from_mins(m);
    // Chunk n spans [2n, 2n + 1], so no two touch.
    let mut c = Vec::new();
    for n in 0..5u32 {
        c.push(sealed(&repo, (cam, rec), n, min(i64::from(n) * 2), 1, false).await);
    }
    let elsewhere = sealed(&repo, (other, other_rec), 0, min(2), 1, false).await;

    // What each feed lists of the camera's chunks, which must agree.
    let free = || {
        let (repo, c) = (repo.clone(), c.clone());
        async move {
            let of = |listed: Vec<Chunk>| -> Vec<bool> {
                c.iter()
                    .map(|c| listed.iter().any(|l| l.storage_key == c.storage_key))
                    .collect()
            };
            for c in &c {
                repo.set_tier(&c.storage_key, ChunkTier::Pending)
                    .await
                    .unwrap();
            }
            let tiering = repo
                .list_sealed_in_tier(cam, ChunkTier::Pending, now, 10)
                .await
                .unwrap();
            assert_eq!(of(tiering), [true; 5], "every chunk is tiered");
            for c in &c {
                repo.set_tier(&c.storage_key, ChunkTier::Continuous)
                    .await
                    .unwrap();
            }
            assert_eq!(repo.tiered_bytes(cam).await.unwrap(), 5);
            assert_eq!(repo.sealed_bytes().await.unwrap(), 6, "and elsewhere's");
            let evictable = of(repo.list_eviction_candidates(10).await.unwrap());
            let expired = repo
                .list_sealed_in_tier(cam, ChunkTier::Continuous, now, 10)
                .await
                .unwrap();
            assert_eq!(of(expired), evictable);
            let held = evictable.iter().filter(|free| !**free).count() as u64;
            assert_eq!(repo.held_bytes().await.unwrap(), held);
            let quota = repo.list_quota_candidates(cam, 10).await.unwrap();
            assert_eq!(of(quota), evictable);
            for (c, &free) in c.iter().zip(&evictable) {
                assert_eq!(repo.is_held(&c.storage_key).await.unwrap(), !free);
            }
            evictable
        }
    };
    assert_eq!(free().await, [true; 5]);

    // From inside chunk 1 to the instant chunk 2 starts.
    let secs = SignedDuration::from_secs;
    let range = Hold {
        id: HoldId::new(),
        camera_id: cam,
        review_item_id: None,
        from: min(2) + secs(30),
        to: Some(min(4)),
        created_by: "user:a".into(),
        created_at: now,
    };
    holds.create(&range).await.unwrap();
    assert_eq!(free().await, [true, false, false, true, true]);
    assert!(!repo.is_held(&elsewhere.storage_key).await.unwrap());
    assert!(!repo.is_held("nope").await.unwrap());

    let mut item = ReviewItemRow {
        id: ReviewItemId::new(),
        camera_id: cam,
        severity: ReviewSeverity::Alert,
        started_at: min(6) + secs(30),
        ended_at: None,
        labels: Vec::new(),
        label_scores: std::collections::BTreeMap::new(),
        zones: Vec::new(),
        recording_id: None,
        segment_id: None,
        acknowledged_at: None,
        bookmarked_at: None,
        false_positive_at: Some(now),
    };
    let reviews = SqlxReviewRepo::new(pool);
    reviews.upsert(&item).await.unwrap();
    let held_item = Hold {
        id: HoldId::new(),
        review_item_id: Some(item.id),
        ..range.clone()
    };
    holds.create(&held_item).await.unwrap();
    assert_eq!(free().await, [true, false, false, false, false]);
    item.ended_at = Some(min(6) + secs(40));
    reviews.upsert(&item).await.unwrap();
    assert_eq!(free().await, [true, false, false, false, true]);

    // Releasing one leaves the other.
    holds.delete(range.id).await.unwrap();
    assert_eq!(free().await, [true, true, true, false, true]);
    holds.delete(held_item.id).await.unwrap();

    let export = ExportId::new();
    let clip = ClipRange {
        camera_id: cam,
        from: min(0),
        to: min(1),
    };
    let hour = SignedDuration::from_hours(1);
    holds
        .hold_export(export, clip, "user:a", now + hour)
        .await
        .unwrap();
    assert_eq!(free().await, [false, true, true, true, true]);
    holds.renew_exports(&[export], now - hour).await.unwrap();
    assert_eq!(free().await, [true; 5], "the lease lapsed");
    holds.renew_exports(&[export], now + hour).await.unwrap();
    assert_eq!(free().await, [false, true, true, true, true]);
    holds.release_export(export).await.unwrap();
    assert_eq!(free().await, [true; 5]);
}

/// Deleting a chunk deletes its fragment rows with it.
async fn delete_cascades_to_the_fragment_index(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let repo = SqlxChunkRepo::new(pool.clone());
    let segments = SqlxSegmentRepo::new(pool);
    let c = chunk(cam, rec, 0, Timestamp::now());
    repo.open(&c).await.unwrap();
    for (sequence, offset) in [(0u64, 0u64), (1, 100)] {
        segments
            .insert(&Segment {
                id: SegmentId::new(),
                recording_id: rec,
                camera_id: cam,
                sequence,
                started_at: Timestamp::now(),
                duration_seconds: 2.0,
                size_bytes: 100,
                storage_key: c.storage_key.clone(),
                byte_offset: offset,
                content_type: "video/iso.segment".into(),
                is_keyframe_aligned: true,
            })
            .await
            .unwrap();
    }
    assert_eq!(
        segments.list_for_chunk(&c.storage_key).await.unwrap().len(),
        2
    );
    repo.delete(&c.storage_key, None).await.unwrap();
    assert!(repo.get(&c.storage_key).await.unwrap().is_none());
    assert!(
        segments
            .list_for_chunk(&c.storage_key)
            .await
            .unwrap()
            .is_empty()
    );
}

/// A sealed chunk of `fragments` fragments, as its own index has it, in a
/// recording no row knows.
fn footage(cam: CameraId, fragments: u64) -> ChunkFootage {
    let start = Timestamp::from_second(1_800_000_000).unwrap();
    let id = RecordingId::new();
    let mut chunk = chunk(cam, id, 0, start);
    chunk.storage_key = format!("cameras/{cam}/{id}.chunk");
    chunk.ended_at = start + SignedDuration::from_secs(2 * fragments as i64);
    chunk.size_bytes = 100 * fragments + 40;
    chunk.state = ChunkState::Sealed;
    chunk.motion = true;
    chunk.tier = ChunkTier::Event;
    let segments = (0..fragments).map(|n| Segment {
        id: SegmentId::new(),
        recording_id: id,
        camera_id: cam,
        sequence: n,
        started_at: start + SignedDuration::from_secs(2 * n as i64),
        duration_seconds: 2.0,
        size_bytes: 100,
        storage_key: chunk.storage_key.clone(),
        byte_offset: 100 * n,
        content_type: "video/iso.segment".into(),
        is_keyframe_aligned: true,
    });
    ChunkFootage {
        recording: Recording {
            id,
            camera_id: cam,
            started_at: start,
            ended_at: Some(chunk.ended_at),
            status: RecordingStatus::Failed,
            init_storage_key: Some(format!("cameras/{cam}/{id}/init.m4s")),
        },
        segments: segments.collect(),
        chunk,
    }
}

/// What is taken in reads back as it went, and a second time changes
/// nothing, whatever retention made of it since. A later chunk of the same
/// recording only moves its end.
async fn footage_comes_back_whole_and_once(pool: Pool) {
    let (pool, cam, _) = setup(pool).await;
    let repo = SqlxChunkRepo::new(pool.clone());
    let first = footage(cam, 3);
    let key = first.chunk.storage_key.as_str();
    assert_eq!(repo.footage(key).await.unwrap(), None);
    assert!(repo.restore(&first).await.unwrap());
    assert_eq!(repo.footage(key).await.unwrap().as_ref(), Some(&first));

    repo.set_tier(key, ChunkTier::Continuous).await.unwrap();
    assert!(!repo.restore(&first).await.unwrap());
    let kept = repo.get(key).await.unwrap().unwrap();
    assert_eq!(kept.tier, ChunkTier::Continuous);

    let mut next = footage(cam, 1);
    let later = first.chunk.ended_at + SignedDuration::from_secs(60);
    next.chunk.recording_id = first.recording.id;
    next.recording = Recording {
        ended_at: Some(later),
        init_storage_key: None,
        ..first.recording.clone()
    };
    next.segments[0].recording_id = first.recording.id;
    next.segments[0].sequence = 9;
    assert!(repo.restore(&next).await.unwrap());
    let recordings = SqlxRecordingRepo::new(pool);
    let recording = recordings.get(first.recording.id).await.unwrap().unwrap();
    assert_eq!(recording.ended_at, Some(later));
    assert_eq!(recording.init_storage_key, first.recording.init_storage_key);
}

/// A backup taken while the chunk was being written knows its first
/// fragments and a recording still active: the chunk ends sealed with all
/// of them, and the recording stays as it was.
async fn restoring_an_open_chunk_replaces_its_first_fragments(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let repo = SqlxChunkRepo::new(pool.clone());
    let mut whole = footage(cam, 3);
    whole.recording.id = rec;
    whole.chunk.recording_id = rec;
    for segment in &mut whole.segments {
        segment.recording_id = rec;
    }
    let open = Chunk {
        ended_at: whole.chunk.started_at,
        size_bytes: 0,
        state: ChunkState::Open,
        motion: false,
        tier: ChunkTier::Pending,
        ..whole.chunk.clone()
    };
    repo.open(&open).await.unwrap();
    let segments = SqlxSegmentRepo::new(pool);
    segments.insert(&whole.segments[0]).await.unwrap();

    assert!(repo.restore(&whole).await.unwrap());
    let key = whole.chunk.storage_key.as_str();
    let back = repo.footage(key).await.unwrap().unwrap();
    assert_eq!(back.chunk, whole.chunk);
    assert_eq!(back.segments, whole.segments);
    assert_eq!(back.recording.status, RecordingStatus::Active);
    assert_eq!(back.recording.ended_at, None);
    assert!(repo.list_open(10).await.unwrap().is_empty());
}

/// A chunk of a camera this database lacks, or one claiming a fragment that
/// is another chunk's, is refused and leaves no row behind.
async fn footage_is_not_restored_over_other_rows(pool: Pool) {
    let (pool, cam, _) = setup(pool).await;
    let repo = SqlxChunkRepo::new(pool.clone());
    let stranger = footage(CameraId::new(), 1);
    let error = repo.restore(&stranger).await.unwrap_err();
    assert!(
        matches!(
            error,
            DbError::NotFound {
                entity: "camera",
                ..
            }
        ),
        "{error:?}"
    );

    let first = footage(cam, 2);
    repo.restore(&first).await.unwrap();
    let mut thief = footage(cam, 1);
    thief.segments[0].id = first.segments[1].id;
    let error = repo.restore(&thief).await.unwrap_err();
    assert!(matches!(error, DbError::Conflict { .. }), "{error:?}");
    let recordings = SqlxRecordingRepo::new(pool);
    for refused in [stranger, thief] {
        let key = refused.chunk.storage_key.as_str();
        assert_eq!(repo.get(key).await.unwrap(), None);
        let recording = recordings.get(refused.recording.id).await.unwrap();
        assert_eq!(recording, None);
    }
}

/// An hour's deletions for one reason are one row, which outlives its
/// camera's footage; a chunk with nothing in it is no footage lost.
async fn deletions_are_kept_by_hour_and_reason(pool: Pool) {
    let (pool, cam, rec) = setup(pool).await;
    let repo = SqlxChunkRepo::new(pool);
    let noon = Timestamp::from_second(1_800_000_000 / 3_600 * 3_600).unwrap();
    let at = |minutes| noon + SignedDuration::from_mins(minutes);
    let (expired, evicted) = (DeletionReason::Expired, DeletionReason::Evicted);
    for (n, start, reason) in [
        (1, 10, Some(expired)),
        (2, 5, Some(expired)),
        (3, 20, Some(evicted)),
        (4, 30, None),
        (5, 59, Some(expired)),
        (6, 60, Some(expired)),
    ] {
        let chunk = chunk(cam, rec, n, at(start));
        repo.open(&chunk).await.unwrap();
        let key = &chunk.storage_key;
        repo.seal(key, at(start + 1), 100, false).await.unwrap();
        repo.delete(key, reason).await.unwrap();
        // One already gone is not counted again.
        repo.delete(key, reason).await.unwrap();
    }
    let within = async |from, to| -> Vec<_> {
        let rows = repo.deletions(cam, at(from), at(to), 10, 0).await.unwrap();
        rows.into_iter()
            .map(|d| (d.reason, d.started_at, d.ended_at, d.chunks, d.size_bytes))
            .collect()
    };
    let first = [
        (evicted, at(20), at(21), 1, 100),
        (expired, at(5), at(60), 3, 300),
    ];
    let next = (expired, at(60), at(61), 1, 100);
    assert_eq!(within(0, 60).await, first);
    assert_eq!(within(60, 120).await, [next]);
    assert_eq!(within(0, 120).await.len(), 3);
    assert_eq!(within(61, 120).await, []);
    let paged = repo.deletions(cam, at(0), at(120), 1, 1).await.unwrap();
    assert_eq!((paged.len(), paged[0].reason), (1, expired));
    let other = repo.deletions(CameraId::new(), at(0), at(120), 10, 0);
    assert!(other.await.unwrap().is_empty());
}
