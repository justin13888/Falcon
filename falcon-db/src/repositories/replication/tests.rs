use falcon_core::{CameraId, CameraState, RecordingId, StillId, StillKind, StillRow};
use jiff::SignedDuration;

use super::*;
use crate::pool::Pool;
use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
use crate::repositories::chunk::{ChunkRepo, SqlxChunkRepo};
use crate::repositories::recording::{RecordingRepo, SqlxRecordingRepo};
use crate::repositories::still::{SqlxStillRepo, StillRepo};
use crate::repositories::store_identity::{SqlxStoreIdentityRepo, StoreIdentityRepo, StoreOpenRow};
use crate::testing::contract_tests;
use crate::types::{Camera, Chunk, ChunkState, ChunkTier};

contract_tests!(
    every_target_is_owed_each_operation,
    one_of_two_claims_wins_and_completes,
    a_failed_attempt_is_due_again_later,
    a_delete_overtakes_the_copy_in_progress,
    live_work_goes_ahead_of_backfill,
    backlogs_leave_the_backfill_out,
    a_dropped_target_is_owed_nothing,
    a_backfill_covers_each_store_once,
    stored_objects_are_listed_in_pages,
);

fn at(second: i64) -> Timestamp {
    Timestamp::from_second(1_800_000_000).unwrap() + SignedDuration::from_secs(second)
}

fn names(targets: &[&str]) -> Vec<String> {
    targets.iter().map(ToString::to_string).collect()
}

async fn repo(pool: Pool, targets: &[&str]) -> SqlxReplicationRepo {
    let repo = SqlxReplicationRepo::new(pool);
    repo.set_targets(&names(targets), at(0)).await.unwrap();
    repo
}

async fn only(repo: &SqlxReplicationRepo, target: &str, now: Timestamp) -> ReplicationTask {
    let mut due = repo.due(target, now, 10).await.unwrap();
    assert_eq!(due.len(), 1, "{due:?}");
    due.remove(0)
}

async fn every_target_is_owed_each_operation(pool: Pool) {
    let repo = repo(pool, &["a", "b"]).await;
    repo.enqueue("k", ReplicationOp::Copy, at(1)).await.unwrap();
    for target in ["a", "b"] {
        assert!(repo.due(target, at(0), 10).await.unwrap().is_empty());
        let task = only(&repo, target, at(1)).await;
        assert_eq!(
            (task.op, task.backfill, task.attempts, task.queued_at),
            (ReplicationOp::Copy, false, 0, at(1))
        );
        assert_eq!(
            repo.status(target).await.unwrap(),
            ReplicationStatus {
                copies: 1,
                deletes: 0,
                oldest_queued_at: Some(at(1)),
            }
        );
    }
    // Naming the same targets again keeps what they are owed.
    repo.set_targets(&names(&["b", "a"]), at(2)).await.unwrap();
    only(&repo, "a", at(1)).await;
    assert_eq!(
        repo.status("nowhere").await.unwrap(),
        ReplicationStatus::default()
    );
}

/// Two workers that both read the task race to claim it: one wins, and
/// it is not due again until the lease ends.
async fn one_of_two_claims_wins_and_completes(pool: Pool) {
    let repo = repo(pool, &["a"]).await;
    repo.enqueue("k", ReplicationOp::Copy, at(0)).await.unwrap();
    let task = only(&repo, "a", at(0)).await;
    let claimed = repo.claim(&task, at(60)).await.unwrap().unwrap();
    assert_eq!(claimed.next_attempt_at, at(60));
    assert_eq!(repo.claim(&task, at(61)).await.unwrap(), None);
    assert!(repo.due("a", at(59), 10).await.unwrap().is_empty());
    let copy = Some(ReplicationOp::Copy);
    assert_eq!(repo.owed("a", "k").await.unwrap(), copy, "owed until done");
    assert_eq!(repo.owed("a", "other").await.unwrap(), None);
    // The lease ran out and another worker has it: the first settles
    // nothing.
    let again = only(&repo, "a", at(60)).await;
    let second = repo.claim(&again, at(120)).await.unwrap().unwrap();
    assert!(!repo.complete(&claimed).await.unwrap());
    assert!(!repo.retry(&claimed, at(61), "late").await.unwrap());
    assert!(repo.complete(&second).await.unwrap());
    assert_eq!(
        repo.status("a").await.unwrap(),
        ReplicationStatus::default()
    );
}

async fn a_failed_attempt_is_due_again_later(pool: Pool) {
    let repo = repo(pool, &["a"]).await;
    repo.enqueue("k", ReplicationOp::Copy, at(0)).await.unwrap();
    let task = only(&repo, "a", at(0)).await;
    let claimed = repo.claim(&task, at(60)).await.unwrap().unwrap();
    assert!(repo.retry(&claimed, at(10), "503").await.unwrap());
    assert!(repo.due("a", at(9), 10).await.unwrap().is_empty());
    let task = only(&repo, "a", at(10)).await;
    assert_eq!((task.attempts, task.queued_at), (1, at(0)));
    // A release counts no attempt.
    let claimed = repo.claim(&task, at(70)).await.unwrap().unwrap();
    repo.release(&claimed, at(11)).await.unwrap();
    assert_eq!(only(&repo, "a", at(11)).await.attempts, 1);
}

/// A delete queued while the copy runs waits for the copy's lease, so
/// the copy cannot land after it, and the copy's end does not settle it.
async fn a_delete_overtakes_the_copy_in_progress(pool: Pool) {
    let repo = repo(pool, &["a"]).await;
    repo.enqueue("k", ReplicationOp::Copy, at(0)).await.unwrap();
    let task = only(&repo, "a", at(0)).await;
    let copying = repo.claim(&task, at(60)).await.unwrap().unwrap();
    repo.enqueue("k", ReplicationOp::Delete, at(5))
        .await
        .unwrap();
    assert!(repo.due("a", at(59), 10).await.unwrap().is_empty());
    assert!(!repo.complete(&copying).await.unwrap());
    repo.release(&copying, at(6)).await.unwrap();
    let task = only(&repo, "a", at(6)).await;
    assert_eq!((task.op, task.queued_at), (ReplicationOp::Delete, at(5)));
    assert_eq!(repo.status("a").await.unwrap().deletes, 1);
}

async fn live_work_goes_ahead_of_backfill(pool: Pool) {
    let repo = repo(pool, &["a"]).await;
    repo.enqueue("queued", ReplicationOp::Delete, at(0))
        .await
        .unwrap();
    repo.enqueue_backfill("a", &names(&["old", "queued"]), at(0))
        .await
        .unwrap();
    repo.enqueue("new", ReplicationOp::Copy, at(9))
        .await
        .unwrap();
    let due = repo.due("a", at(10), 10).await.unwrap();
    let order: Vec<_> = due
        .iter()
        .map(|t| (t.storage_key.as_str(), t.op, t.backfill))
        .collect();
    assert_eq!(
        order,
        [
            ("queued", ReplicationOp::Delete, false),
            ("new", ReplicationOp::Copy, false),
            ("old", ReplicationOp::Copy, true),
        ]
    );
    assert_eq!(repo.due("a", at(10), 1).await.unwrap().len(), 1);
}

/// A backlog is as old as the oldest live operation; a backfill, which
/// takes as long as it takes, is none.
async fn backlogs_leave_the_backfill_out(pool: Pool) {
    let repo = repo(pool, &["a", "b", "c"]).await;
    assert!(repo.backlogs().await.unwrap().is_empty());
    for (key, second) in [("k", 5), ("l", 9)] {
        repo.enqueue(key, ReplicationOp::Copy, at(second))
            .await
            .unwrap();
    }
    for key in ["k", "l"] {
        let due = repo.due("c", at(10), 10).await.unwrap();
        let task = due.iter().find(|t| t.storage_key == key).unwrap();
        let claimed = repo.claim(task, at(60)).await.unwrap().unwrap();
        assert!(repo.complete(&claimed).await.unwrap());
    }
    for target in ["a", "c"] {
        repo.enqueue_backfill(target, &names(&["old"]), at(0))
            .await
            .unwrap();
    }
    let backlog = |target: &str| ReplicaBacklog {
        target: target.into(),
        oldest_queued_at: at(5),
    };
    assert_eq!(repo.backlogs().await.unwrap(), [backlog("a"), backlog("b")]);
}

async fn a_dropped_target_is_owed_nothing(pool: Pool) {
    let repo = repo(pool, &["a", "b"]).await;
    repo.enqueue("k", ReplicationOp::Copy, at(0)).await.unwrap();
    repo.set_targets(&names(&["b"]), at(1)).await.unwrap();
    repo.enqueue("l", ReplicationOp::Copy, at(1)).await.unwrap();
    assert_eq!(
        repo.status("a").await.unwrap(),
        ReplicationStatus::default()
    );
    assert_eq!(repo.status("b").await.unwrap().copies, 2);
}

/// `count` sealed chunks of one recording with an init segment, and one
/// still open.
async fn footage(pool: &Pool, count: u32) -> Vec<String> {
    let camera = Camera {
        id: CameraId::new(),
        name: "c".into(),
        url: "rtsp://".into(),
        transport: "tcp".into(),
        state: CameraState::Disabled,
        state_detail: None,
        created_at: at(0),
        updated_at: at(0),
    };
    SqlxCameraRepo::new(pool.clone())
        .create(&camera)
        .await
        .unwrap();
    let recordings = SqlxRecordingRepo::new(pool.clone());
    let recording: RecordingId = recordings.start(camera.id, at(0)).await.unwrap().id;
    recordings.set_init_key(recording, "init").await.unwrap();
    let chunks = SqlxChunkRepo::new(pool.clone());
    let mut keys = Vec::new();
    for n in 0..=count {
        let key = format!("chunk-{n}");
        chunks
            .open(&Chunk {
                storage_key: key.clone(),
                recording_id: recording,
                camera_id: camera.id,
                started_at: at(0),
                ended_at: at(0),
                size_bytes: 0,
                state: ChunkState::Open,
                motion: false,
                tier: ChunkTier::Pending,
            })
            .await
            .unwrap();
        if n < count {
            chunks
                .seal(&key, at(1), u64::from(n) + 1, false)
                .await
                .unwrap();
            keys.push(key);
        }
    }
    keys
}

/// The backfill is due once the target's store is open, covers every
/// sealed chunk, and comes due again only when the store is replaced.
async fn a_backfill_covers_each_store_once(pool: Pool) {
    let keys = footage(&pool, 3).await;
    let repo = repo(pool.clone(), &["a"]).await;
    let stills = SqlxStillRepo::new(pool.clone());
    let stores = SqlxStoreIdentityRepo::new(pool);
    assert_eq!(repo.backfill_due("a").await.unwrap(), None);
    let claim = Uuid::now_v7();
    let open = |sequence| StoreOpenRow {
        sequence,
        id: Uuid::now_v7(),
    };
    let first = stores.insert_or_get("a", Uuid::now_v7()).await.unwrap().id;
    assert_eq!(repo.backfill_due("a").await.unwrap(), None, "never opened");
    assert!(stores.claim(first, claim, at(0)).await.unwrap());
    assert!(stores.complete_open(first, claim, open(1)).await.unwrap());
    assert_eq!(repo.backfill_due("a").await.unwrap(), Some(first));

    repo.enqueue(&keys[1], ReplicationOp::Delete, at(0))
        .await
        .unwrap();
    let page = repo.backfill_media("a", "", 2, at(1)).await.unwrap();
    assert_eq!(page.as_deref(), Some(keys[1].as_str()));
    let page = repo.backfill_media("a", &keys[1], 2, at(1)).await.unwrap();
    assert_eq!(page.as_deref(), Some(keys[2].as_str()));
    let page = repo.backfill_media("a", &keys[2], 2, at(1)).await.unwrap();
    assert_eq!(page, None);
    let status = repo.status("a").await.unwrap();
    assert_eq!((status.copies, status.deletes), (2, 1));

    // Stills page with the chunks, in one key order.
    let old = still(&stills, "chunk-1b").await;
    let last = still(&stills, "still-9").await;
    let page = repo.backfill_media("a", &keys[1], 1, at(1)).await.unwrap();
    assert_eq!(page.as_deref(), Some(old.as_str()));
    let page = repo.backfill_media("a", &old, 9, at(1)).await.unwrap();
    assert_eq!(page.as_deref(), Some(last.as_str()));
    assert_eq!(repo.status("a").await.unwrap().copies, 4);

    repo.finish_backfill("a", first).await.unwrap();
    assert_eq!(repo.backfill_due("a").await.unwrap(), None);

    let second = Uuid::now_v7();
    stores.replace("a", second, claim).await.unwrap();
    assert!(stores.complete_open(second, claim, open(1)).await.unwrap());
    assert_eq!(repo.backfill_due("a").await.unwrap(), Some(second));
}

/// A still frame stored under `key`.
async fn still(stills: &SqlxStillRepo, key: &str) -> String {
    let row = StillRow {
        id: StillId::new(),
        camera_id: CameraId::new(),
        kind: StillKind::Snapshot,
        review_item_id: None,
        label: None,
        started_at: at(0),
        ended_at: at(0),
        width: 1,
        height: 1,
        tiles: None,
        storage_key: key.into(),
        size_bytes: 7,
    };
    stills.insert(&row).await.unwrap();
    row.storage_key
}

async fn stored_objects_are_listed_in_pages(pool: Pool) {
    let repo = repo(pool.clone(), &[]).await;
    assert_eq!(repo.last_chunk_started_at().await.unwrap(), None);
    let keys = footage(&pool, 3).await;
    assert_eq!(repo.last_chunk_started_at().await.unwrap(), Some(at(0)));
    let first = repo.sealed_chunks("", 2).await.unwrap();
    assert_eq!(first, [(keys[0].clone(), 1), (keys[1].clone(), 2)]);
    let rest = repo.sealed_chunks(&keys[1], 2).await.unwrap();
    assert_eq!(rest, [(keys[2].clone(), 3)]);
    assert_eq!(repo.init_segments().await.unwrap(), ["init"]);

    let stills = SqlxStillRepo::new(pool);
    for key in ["s1", "s2", "s3"] {
        still(&stills, key).await;
    }
    assert_eq!(repo.stills("", 2).await.unwrap(), ["s1", "s2"]);
    assert_eq!(repo.stills("s2", 2).await.unwrap(), ["s3"]);
}
