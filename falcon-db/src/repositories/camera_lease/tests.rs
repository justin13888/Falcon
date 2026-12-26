#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::HashSet;

use falcon_core::{
    CameraState, RecordingId, ReviewItemId, ReviewItemRow, ReviewSeverity, SegmentId,
};
use futures::future::join_all;
use jiff::{SignedDuration, Timestamp};

use super::*;
use crate::repositories::{
    CameraRepo, ChunkRepo, ChunkWriter, RecordingRepo, Repositories, ReviewRepo, SegmentRepo,
    SegmentWindow, SqlxCameraRepo, SqlxChunkRepo, SqlxRecordingRepo, SqlxReviewRepo,
    SqlxSegmentRepo,
};
use crate::testing::contract_tests;
use crate::types::{Camera, Chunk, ChunkState, ChunkTier, Segment};

const TTL: Duration = Duration::from_secs(60);

contract_tests!(
    no_camera_has_two_owners_under_contention,
    only_an_ended_lease_changes_hands,
    a_lost_lease_is_not_renewed,
    a_view_counts_the_running,
    a_removed_camera_has_no_lease,
    open_chunks_name_their_writer,
    footage_of_a_gone_writer_is_not_listed,
    only_unowned_reviews_are_closed,
    the_state_of_a_camera_is_its_holders_to_write,
);

/// Issue #46: a replica that lost a camera may still be waiting to write its
/// last state. Once another holds the camera that write changes nothing.
async fn the_state_of_a_camera_is_its_holders_to_write(pool: Pool) {
    let (loser, winner) = (ReplicaId::new(), ReplicaId::new());
    let camera = store_camera(&pool).await;
    let seen_by = |replica| Repositories::for_replica(pool.clone(), replica);
    let (theirs, ours) = (seen_by(loser), seen_by(winner));
    let state = async || ours.cameras.get(camera).await.unwrap().unwrap().state;

    // Nobody's yet, so anybody may, as for one that cannot start.
    let write = async |repos: &Repositories, state| {
        let _ = repos.cameras.set_state(camera, state, None).await.unwrap();
    };
    write(&theirs, CameraState::Unhealthy).await;
    assert_eq!(state().await, CameraState::Unhealthy);
    let leases = &ours.camera_leases;
    assert!(leases.claim(loser, TTL, camera).await.unwrap());
    write(&theirs, CameraState::Healthy).await;
    assert_eq!(state().await, CameraState::Healthy);
    // Its lease ended, and nobody has taken the camera.
    expire(&pool, loser).await;
    write(&theirs, CameraState::Disabled).await;
    assert_eq!(state().await, CameraState::Disabled);

    assert!(leases.claim(winner, TTL, camera).await.unwrap());
    write(&ours, CameraState::Healthy).await;
    write(&theirs, CameraState::Disabled).await;
    assert_eq!(state().await, CameraState::Healthy, "not the loser's");
}

async fn store_camera(pool: &Pool) -> CameraId {
    let id = CameraId::new();
    let camera = Camera {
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
        .create(&camera)
        .await
        .unwrap();
    camera.id
}

/// End everything `holder` holds, as time passing does.
async fn expire(pool: &Pool, holder: ReplicaId) {
    on_pool!(pool, |p| for sql in [
        "UPDATE camera_leases SET expires_at = 1 WHERE holder = $1",
        "UPDATE replicas SET expires_at = 1 WHERE id = $1",
    ] {
        sqlx::query(sql)
            .bind(holder.to_string())
            .execute(p)
            .await
            .unwrap();
    });
}

async fn expire_camera(pool: &Pool, camera_id: CameraId) {
    on_pool!(pool, |p| {
        sqlx::query("UPDATE camera_leases SET expires_at = 1 WHERE camera_id = $1")
            .bind(camera_id.to_string())
            .execute(p)
            .await
            .unwrap()
            .rows_affected()
    });
}

/// Issue #46: replicas that race for the same ended leases, by every way
/// there is to take one, never both get a camera, and none is left over.
async fn no_camera_has_two_owners_under_contention(pool: Pool) {
    let repo = SqlxCameraLeaseRepo::new(pool.clone());
    let mut cameras = Vec::new();
    for _ in 0..12 {
        cameras.push(store_camera(&pool).await);
    }
    let replicas: Vec<ReplicaId> = (0..4).map(|_| ReplicaId::new()).collect();
    for round in 0..15usize {
        for camera in cameras.iter().skip(round % 3).step_by(1 + round % 4) {
            expire_camera(&pool, *camera).await;
        }
        // What each replica was told it holds, which is what it records:
        // the table has one holder per camera whatever they believe.
        let held = join_all(replicas.iter().enumerate().map(|(n, me)| {
            let (repo, cameras) = (&repo, &cameras);
            async move {
                let mut held = HashSet::new();
                let camera = cameras[(round + n / 2) % 12];
                if repo.claim(*me, TTL, camera).await.unwrap() {
                    held.insert(camera);
                }
                held.extend(repo.acquire(*me, TTL, 5).await.unwrap());
                held.extend(repo.heartbeat(*me, None, TTL).await.unwrap());
                held.extend(repo.acquire(*me, TTL, 12).await.unwrap());
                held
            }
        }))
        .await;
        let held: Vec<CameraId> = held.into_iter().flatten().collect();
        let distinct: HashSet<CameraId> = held.iter().copied().collect();
        assert_eq!(held.len(), distinct.len(), "round {round}: two owners");
        assert_eq!(distinct, cameras.iter().copied().collect(), "round {round}");
    }
}

async fn only_an_ended_lease_changes_hands(pool: Pool) {
    let repo = SqlxCameraLeaseRepo::new(pool.clone());
    let (a, b) = (ReplicaId::new(), ReplicaId::new());
    let camera = store_camera(&pool).await;
    assert_eq!(repo.acquire(a, TTL, 9).await.unwrap(), [camera]);
    assert!(repo.claim(a, TTL, camera).await.unwrap(), "still its own");

    assert!(repo.acquire(b, TTL, 9).await.unwrap().is_empty());
    assert!(!repo.claim(b, TTL, camera).await.unwrap());
    repo.release(b, camera).await.unwrap();
    assert_eq!(repo.heartbeat(a, None, TTL).await.unwrap(), [camera]);

    expire(&pool, a).await;
    assert!(repo.claim(b, TTL, camera).await.unwrap());
    assert!(!repo.claim(a, TTL, camera).await.unwrap());
    repo.release(b, camera).await.unwrap();
    assert_eq!(repo.acquire(a, TTL, 9).await.unwrap(), [camera]);
    repo.leave(a).await.unwrap();
    assert!(repo.claim(b, TTL, camera).await.unwrap());
    assert!(
        !repo.claim(b, TTL, CameraId::new()).await.unwrap(),
        "not stored"
    );
}

/// A replica that was away past its lease learns so, even when nobody took
/// the camera meanwhile.
async fn a_lost_lease_is_not_renewed(pool: Pool) {
    let repo = SqlxCameraLeaseRepo::new(pool.clone());
    let me = ReplicaId::new();
    let (kept, lost) = (store_camera(&pool).await, store_camera(&pool).await);
    assert_eq!(repo.acquire(me, TTL, 9).await.unwrap().len(), 2);
    expire_camera(&pool, lost).await;
    assert_eq!(repo.heartbeat(me, None, TTL).await.unwrap(), [kept]);
}

async fn a_view_counts_the_running(pool: Pool) {
    let repo = SqlxCameraLeaseRepo::new(pool.clone());
    let (a, b) = (ReplicaId::new(), ReplicaId::new());
    assert_eq!(repo.view(a).await.unwrap(), ClusterView::default());
    let (mine, theirs) = (store_camera(&pool).await, store_camera(&pool).await);
    store_camera(&pool).await;
    repo.heartbeat(b, Some("http://b:3000/".into()), TTL)
        .await
        .unwrap();
    repo.heartbeat(a, None, TTL).await.unwrap();
    assert!(repo.claim(a, TTL, mine).await.unwrap());
    assert!(repo.claim(b, TTL, theirs).await.unwrap());

    let view = repo.view(a).await.unwrap();
    assert_eq!((view.cameras, view.replicas, view.unowned), (3, 2, 1));
    assert_eq!(view.leader, Some(a.min(b)));
    assert_eq!(
        view.elsewhere,
        HashMap::from([(theirs, Some("http://b:3000/".to_owned()))])
    );
    let next = view.next_expiry.unwrap();
    assert!(next <= TTL && next > TTL / 2, "{next:?}");

    expire(&pool, b).await;
    let view = repo.view(a).await.unwrap();
    assert_eq!((view.replicas, view.unowned), (1, 2));
    assert_eq!((view.leader, view.next_expiry), (Some(a), None));
    assert!(view.elsewhere.is_empty());
}

async fn a_removed_camera_has_no_lease(pool: Pool) {
    let repo = SqlxCameraLeaseRepo::new(pool.clone());
    let me = ReplicaId::new();
    let camera = store_camera(&pool).await;
    repo.acquire(me, TTL, 9).await.unwrap();
    SqlxCameraRepo::new(pool).delete(camera).await.unwrap();
    assert!(repo.heartbeat(me, None, TTL).await.unwrap().is_empty());
}

/// Open a chunk of `camera` as `writer`, with one fragment.
async fn open_chunk(pool: &Pool, camera: CameraId, writer: Option<ReplicaId>, key: &str) {
    let recording_id: RecordingId = SqlxRecordingRepo::new(pool.clone())
        .start(camera, Timestamp::now())
        .await
        .unwrap()
        .id;
    let chunk = Chunk {
        storage_key: key.to_owned(),
        recording_id,
        camera_id: camera,
        started_at: Timestamp::now(),
        ended_at: Timestamp::now(),
        size_bytes: 0,
        state: ChunkState::Open,
        motion: false,
        tier: ChunkTier::Pending,
    };
    SqlxChunkRepo::new(pool.clone())
        .with_writer(writer)
        .open(&chunk)
        .await
        .unwrap();
    let segment = Segment {
        id: SegmentId::new(),
        recording_id,
        camera_id: camera,
        sequence: 0,
        started_at: Timestamp::now(),
        duration_seconds: 2.0,
        size_bytes: 8,
        storage_key: key.to_owned(),
        byte_offset: 0,
        content_type: "video/iso.segment".into(),
        is_keyframe_aligned: true,
    };
    SqlxSegmentRepo::new(pool.clone())
        .insert(&segment)
        .await
        .unwrap();
}

async fn open_chunks_name_their_writer(pool: Pool) {
    let leases = SqlxCameraLeaseRepo::new(pool.clone());
    let (me, peer, gone) = (ReplicaId::new(), ReplicaId::new(), ReplicaId::new());
    let camera = store_camera(&pool).await;
    leases.heartbeat(peer, None, TTL).await.unwrap();
    for (key, writer) in [
        ("me", Some(me)),
        ("peer", Some(peer)),
        ("gone", Some(gone)),
        ("nobody", None),
    ] {
        open_chunk(&pool, camera, writer, key).await;
    }
    let seen_by = async |writer| -> HashMap<String, ChunkWriter> {
        let repo = SqlxChunkRepo::new(pool.clone()).with_writer(writer);
        let open = repo.list_open(9).await.unwrap();
        open.into_iter()
            .map(|open| (open.chunk.storage_key, open.writer))
            .collect()
    };
    let expected = [
        ("me", ChunkWriter::Own),
        ("peer", ChunkWriter::Running),
        ("gone", ChunkWriter::Gone),
        ("nobody", ChunkWriter::Gone),
    ];
    let expected = expected.map(|(key, writer)| (key.to_owned(), writer));
    assert_eq!(seen_by(Some(me)).await, HashMap::from(expected));
    let alone = seen_by(None).await;
    assert!(alone.values().all(|writer| *writer == ChunkWriter::Own));
}

/// A replica that dies takes the end of its last chunk along: no list may
/// offer what no replica can read, until it is sealed after all.
async fn footage_of_a_gone_writer_is_not_listed(pool: Pool) {
    let leases = SqlxCameraLeaseRepo::new(pool.clone());
    let writer = ReplicaId::new();
    let camera = store_camera(&pool).await;
    leases.heartbeat(writer, None, TTL).await.unwrap();
    open_chunk(&pool, camera, Some(writer), "theirs").await;
    open_chunk(&pool, camera, None, "alone").await;
    let hour = SignedDuration::from_hours(1);
    let window = SegmentWindow {
        from: Timestamp::now() - hour,
        to: Timestamp::now() + hour,
    };
    let listed = async || -> HashSet<String> {
        let segments = SqlxSegmentRepo::new(pool.clone());
        let page = segments.list_for_camera_in_window(camera, window, 9, 0);
        page.await
            .unwrap()
            .into_iter()
            .map(|s| s.storage_key)
            .collect()
    };
    let both = HashSet::from(["theirs".to_owned(), "alone".to_owned()]);
    assert_eq!(listed().await, both);
    expire(&pool, writer).await;
    assert_eq!(listed().await, HashSet::from(["alone".to_owned()]));
    SqlxChunkRepo::new(pool.clone())
        .seal("theirs", Timestamp::now(), 8, false)
        .await
        .unwrap();
    assert_eq!(listed().await, both);
}

async fn only_unowned_reviews_are_closed(pool: Pool) {
    let leases = SqlxCameraLeaseRepo::new(pool.clone());
    let reviews = SqlxReviewRepo::new(pool.clone());
    let (owned, unowned) = (store_camera(&pool).await, store_camera(&pool).await);
    assert!(leases.claim(ReplicaId::new(), TTL, owned).await.unwrap());
    for camera_id in [owned, unowned] {
        let item = ReviewItemRow {
            id: ReviewItemId::new(),
            camera_id,
            severity: ReviewSeverity::Alert,
            started_at: Timestamp::now(),
            ended_at: None,
            labels: vec![],
            label_scores: std::collections::BTreeMap::new(),
            zones: vec![],
            recording_id: None,
            segment_id: None,
            acknowledged_at: None,
            bookmarked_at: None,
            false_positive_at: None,
        };
        reviews.upsert(&item).await.unwrap();
    }
    assert_eq!(reviews.close_unowned().await.unwrap(), 1);
    assert_eq!(reviews.close_open(Some(owned), None).await.unwrap(), 1);
}

mod lock_order {
    mod postgres {
        use super::super::*;
        use crate::testing::TestDb;
        use sqlx::PgConnection;
        use tokio::task::JoinHandle;

        /// Lock one lease, or fail at once when another transaction has it.
        const LOCK: &str = "SELECT 1 FROM camera_leases WHERE camera_id = $1 FOR UPDATE NOWAIT";

        /// Return once `call` waits for a lock that `other` holds.
        async fn until_it_waits<T>(other: &mut PgConnection, call: &JoinHandle<T>) {
            let waits = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
                         AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))";
            let blocked = async {
                while !sqlx::query_scalar::<_, bool>(waits)
                    .fetch_one(&mut *other)
                    .await
                    .unwrap()
                {
                    assert!(!call.is_finished(), "it did not wait for the lease");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(30), blocked)
                .await
                .expect("it neither finished nor waited for the lease");
        }

        /// Run `call` for a replica whose leases are stored in the reverse of
        /// the order of their ids, while another transaction holds the first
        /// of them. While it waits for that one it must hold none after it:
        /// `acquire` takes them in id order, and would wait for it in turn.
        async fn waits_holding_no_later_lease<F, T>(
            call: impl FnOnce(SqlxCameraLeaseRepo, ReplicaId) -> F,
        ) -> (T, [CameraId; 2])
        where
            F: Future<Output = Result<T, DbError>> + Send + 'static,
            T: Send + 'static,
        {
            let db = TestDb::postgres().await;
            let repo = SqlxCameraLeaseRepo::new(db.pool.clone());
            let me = ReplicaId::new();
            let mut ids = [store_camera(&db.pool).await, store_camera(&db.pool).await];
            ids.sort_by_key(ToString::to_string);
            let [first, later] = ids;
            for camera in [later, first] {
                assert!(repo.claim(me, TTL, camera).await.unwrap());
            }

            let Inner::Postgres(pool) = db.pool.inner() else {
                panic!("not a PostgreSQL pool");
            };
            let mut other = pool.begin().await.unwrap();
            sqlx::query(LOCK)
                .bind(first.to_string())
                .execute(&mut *other)
                .await
                .unwrap();
            let call = tokio::spawn(call(repo, me));
            until_it_waits(&mut other, &call).await;
            let taken = sqlx::query(LOCK)
                .bind(later.to_string())
                .execute(&mut *other)
                .await;
            assert!(taken.is_ok(), "it holds the later lease: {taken:?}");
            other.rollback().await.unwrap();
            (call.await.unwrap().unwrap(), [first, later])
        }

        /// Issue #139: a heartbeat that locked its leases in the order it
        /// found them deadlocked with another replica's `acquire`.
        #[tokio::test]
        async fn a_heartbeat_locks_leases_in_id_order() {
            let (held, both) = waits_holding_no_later_lease(|repo, me| async move {
                repo.heartbeat(me, None, TTL).await
            })
            .await;
            assert_eq!(HashSet::from(both), held.into_iter().collect());
        }

        #[tokio::test]
        async fn leaving_locks_leases_in_id_order() {
            waits_holding_no_later_lease(|repo, me| async move { repo.leave(me).await }).await;
        }

        /// A lease the heartbeat has locked can still end while it waits for
        /// a later one. It is then lost, not renewed after its end.
        #[tokio::test]
        async fn a_lease_that_ends_while_the_heartbeat_waits_is_lost() {
            // Long enough for a busy machine to start the heartbeat within.
            const BRIEF: Duration = Duration::from_secs(5);
            let db = TestDb::postgres().await;
            let repo = SqlxCameraLeaseRepo::new(db.pool.clone());
            let me = ReplicaId::new();
            let mut ids = [store_camera(&db.pool).await, store_camera(&db.pool).await];
            ids.sort_by_key(ToString::to_string);
            let [first, later] = ids;
            let Inner::Postgres(pool) = db.pool.inner() else {
                panic!("not a PostgreSQL pool");
            };

            // Stored in this order, so that an UPDATE which scans the table
            // comes to the first lease before it has waited for the later.
            assert!(repo.claim(me, BRIEF, first).await.unwrap());
            assert!(repo.claim(me, TTL, later).await.unwrap());
            let mut other = pool.begin().await.unwrap();
            sqlx::query(LOCK)
                .bind(later.to_string())
                .execute(&mut *other)
                .await
                .unwrap();
            let call = tokio::spawn({
                let repo = repo.clone();
                async move { repo.heartbeat(me, None, TTL).await }
            });
            until_it_waits(&mut other, &call).await;
            // Locked, so the heartbeat found it still running.
            let taken = sqlx::query(LOCK).bind(first.to_string()).execute(pool);
            let refused = taken.await.unwrap_err();
            let code = refused.as_database_error().and_then(|e| e.code());
            assert_eq!(code.as_deref(), Some("55P03"), "{refused}");

            sqlx::query(
                "SELECT pg_sleep(GREATEST(0, expires_at / 1000.0 + 0.01
                     - EXTRACT(EPOCH FROM clock_timestamp()))::float8)
                 FROM camera_leases WHERE camera_id = $1",
            )
            .bind(first.to_string())
            .execute(pool)
            .await
            .unwrap();
            other.rollback().await.unwrap();
            assert_eq!(call.await.unwrap().unwrap(), [later]);
            assert!(repo.claim(ReplicaId::new(), TTL, first).await.unwrap());
        }
    }
}

mod postgres_signals {
    mod postgres {
        use crate::repositories::{EventJournalRepo as _, SqlxEventJournalRepo};
        use crate::signals::Signal;
        use crate::testing::TestDb;

        use super::super::*;

        /// Every signal reaches a listener that was there before it, and
        /// the listener takes no connection from the pool.
        #[tokio::test]
        async fn replicas_hear_each_other() {
            let db = TestDb::postgres().await;
            let mut signals = db.pool.listen().await.unwrap().unwrap();
            let repo = SqlxCameraLeaseRepo::new(db.pool.clone());
            repo.announce_cameras().await.unwrap();
            assert_eq!(signals.next().await.unwrap(), Signal::Cameras);
            repo.leave(ReplicaId::new()).await.unwrap();
            assert_eq!(signals.next().await.unwrap(), Signal::Leases);

            let event = falcon_core::Event::new(falcon_core::EventPayload::SystemHealth(
                falcon_core::SystemHealthEvent {
                    component: "c".into(),
                    status: falcon_core::HealthStatus::Up,
                    detail: None,
                },
            ));
            SqlxEventJournalRepo::new(db.pool.clone())
                .append(&event)
                .await
                .unwrap();
            assert_eq!(signals.next().await.unwrap(), Signal::Journal);
        }
    }

    #[tokio::test]
    async fn sqlite_has_nobody_to_hear() {
        let pool = crate::Pool::connect_in_memory_for_tests().await.unwrap();
        assert!(pool.listen().await.unwrap().is_none());
    }
}
