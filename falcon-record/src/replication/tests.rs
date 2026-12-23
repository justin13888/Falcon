#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use bytes::Bytes;
use falcon_core::{
    BroadcastEventBus, CameraId, DatabaseConfig, EventBus, EventPayload, HealthStatus,
};
use falcon_db::{
    Chunk, ChunkRepo as _, ChunkState, ChunkTier, Pool, RecordingRepo as _, SqlxCameraRepo,
    SqlxChunkRepo, SqlxRecordingRepo, SqlxReplicationRepo, SqlxStoreIdentityRepo,
    StoreIdentityRepo as _, StoreOpenRow,
};
use falcon_storage::{ObjectMetadata, OpendalStorage, RedundantStorage};
use futures::StreamExt as _;
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use proptest::prelude::*;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::*;
use crate::test_helpers::{foreign_store, insert_camera};

const TARGET: &str = "fs:/offsite";
const SNAPSHOT: &str = "database/s/manifest";

/// A clock that moves only when told, or by being slept on.
struct ManualClock(Mutex<Timestamp>);

impl ManualClock {
    fn advance(&self, by: Duration) {
        *self.0.lock() += by;
    }
}

#[async_trait]
impl Clock for ManualClock {
    fn now(&self) -> Timestamp {
        *self.0.lock()
    }
    async fn sleep(&self, dur: Duration) {
        self.advance(dur);
        tokio::task::yield_now().await;
    }
}

/// A memory backend that can be down, and whose writes wait for a permit.
struct Backend {
    inner: OpendalStorage,
    down: AtomicBool,
    puts: AtomicU32,
    gate: Semaphore,
}

impl Backend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: OpendalStorage::memory().unwrap(),
            down: AtomicBool::new(false),
            puts: AtomicU32::new(0),
            gate: Semaphore::new(Semaphore::MAX_PERMITS),
        })
    }

    fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    fn up(&self) -> Result<(), StorageError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(StorageError::StoreUnverified {
                store: "test".into(),
                detail: "simulated outage".into(),
            });
        }
        Ok(())
    }

    async fn holds(&self, key: &str) -> bool {
        self.inner.head(&k(key)).await.unwrap().is_some()
    }
}

#[async_trait]
impl Storage for Backend {
    fn name(&self) -> &str {
        "test"
    }
    async fn put(
        &self,
        key: &StorageKey,
        body: Bytes,
        content_type: ContentType,
    ) -> Result<(), StorageError> {
        self.up()?;
        let _permit = self.gate.acquire().await.unwrap();
        self.puts.fetch_add(1, Ordering::SeqCst);
        self.inner.put(key, body, content_type).await
    }
    async fn get(&self, key: &StorageKey) -> Result<Bytes, StorageError> {
        self.up()?;
        self.inner.get(key).await
    }
    async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.up()?;
        self.inner.delete(key).await
    }
    async fn head(&self, key: &StorageKey) -> Result<Option<ObjectMetadata>, StorageError> {
        self.up()?;
        self.inner.head(key).await
    }
    async fn list(
        &self,
        prefix: String,
        after: Option<String>,
        limit: usize,
    ) -> Result<Vec<ObjectMetadata>, StorageError> {
        self.up()?;
        self.inner.list(prefix, after, limit).await
    }
}

fn k(key: &str) -> StorageKey {
    StorageKey::new(key).unwrap()
}

/// A primary, one target and the outbox between them.
struct Rig {
    pool: Pool,
    repo: Arc<SqlxReplicationRepo>,
    primary: Arc<Backend>,
    target: Arc<Backend>,
    clock: Arc<ManualClock>,
    bus: Arc<dyn EventBus>,
}

impl Rig {
    async fn new() -> Self {
        Self::over(
            Pool::connect_in_memory_for_tests().await.unwrap(),
            Backend::new(),
        )
        .await
    }

    async fn over(pool: Pool, primary: Arc<Backend>) -> Self {
        let repo = Arc::new(SqlxReplicationRepo::new(pool.clone()));
        repo.set_targets(&[TARGET.to_string()], Timestamp::now())
            .await
            .unwrap();
        Self {
            pool,
            repo,
            primary,
            target: Backend::new(),
            // Ahead of the wall clock the outbox stamps tasks with.
            clock: Arc::new(ManualClock(Mutex::new(
                Timestamp::now() + SignedDuration::from_hours(1),
            ))),
            bus: Arc::new(BroadcastEventBus::new(16)),
        }
    }

    /// The storage stack a recorder writes through.
    fn stack(&self) -> RedundantStorage {
        RedundantStorage::new(self.primary.clone(), vec![], Duration::from_secs(5))
            .with_outbox(Arc::new(DbOutbox::new(self.repo.clone())))
    }

    async fn store(&self, key: &str) {
        self.stack()
            .put(
                &k(key),
                Bytes::from(key.to_string()),
                ContentType::octet_stream(),
            )
            .await
            .unwrap();
    }

    fn replicator(&self) -> Replicator {
        self.replicator_of(StoreIdentities::default())
    }

    fn replicator_of(&self, identities: StoreIdentities) -> Replicator {
        Replicator::new(
            ReplicaTarget {
                location: TARGET.into(),
                storage: self.target.clone(),
            },
            Arc::new(self.stack()),
            identities,
            self.repo.clone(),
            Arc::new(HealthSignal::new("storage:replication", self.bus.clone())),
            self.clock.clone(),
        )
    }

    async fn pass(&self) -> Pass {
        self.replicator()
            .pass(&CancellationToken::new())
            .await
            .unwrap()
    }

    async fn owed(&self) -> u64 {
        let status = self.repo.status(TARGET).await.unwrap();
        status.copies + status.deletes
    }

    /// Record that the target's store was opened, as its identity check does.
    async fn open_store(&self, sequence: u64) {
        let stores = SqlxStoreIdentityRepo::new(self.pool.clone());
        let (id, claim) = (Uuid::now_v7(), Uuid::now_v7());
        stores.insert_or_get(TARGET, id).await.unwrap();
        stores.replace(TARGET, id, claim).await.unwrap();
        let open = StoreOpenRow {
            sequence,
            id: Uuid::now_v7(),
        };
        assert!(stores.complete_open(id, claim, open).await.unwrap());
    }

    /// Sealed chunks `keys`, an init segment `init` and a database snapshot,
    /// stored before the outbox existed.
    async fn footage(&self, keys: &[&str]) {
        let camera = CameraId::new();
        insert_camera(&SqlxCameraRepo::new(self.pool.clone()), camera).await;
        let recordings = SqlxRecordingRepo::new(self.pool.clone());
        let at = Timestamp::now();
        let recording = recordings.start(camera, at).await.unwrap().id;
        recordings.set_init_key(recording, "init").await.unwrap();
        let chunks = SqlxChunkRepo::new(self.pool.clone());
        for key in keys {
            chunks
                .open(&Chunk {
                    storage_key: (*key).into(),
                    recording_id: recording,
                    camera_id: camera,
                    started_at: at,
                    ended_at: at,
                    size_bytes: 0,
                    state: ChunkState::Open,
                    motion: false,
                    tier: ChunkTier::Pending,
                })
                .await
                .unwrap();
            chunks.seal(key, at, key.len() as u64, false).await.unwrap();
        }
        for key in keys.iter().chain(&["init", SNAPSHOT]) {
            let body = Bytes::from((*key).to_string());
            self.primary
                .inner
                .put(&k(key), body, ContentType::octet_stream())
                .await
                .unwrap();
        }
    }
}

/// A target that was down gets everything stored meanwhile, each object
/// attempted again only after its backoff.
#[tokio::test]
async fn an_outage_delays_copies_and_loses_none() {
    let rig = Rig::new().await;
    rig.target.set_down(true);
    rig.store("a").await;
    rig.store("b").await;
    for _ in 0..2 {
        assert!(matches!(rig.pass().await, Pass::TargetFailed(_)));
    }
    assert_eq!(rig.pass().await, Pass::Idle, "both wait out their backoff");
    rig.target.set_down(false);
    assert_eq!(rig.pass().await, Pass::Idle);
    rig.clock.advance(RETRY_FIRST);
    assert_eq!(rig.pass().await, Pass::CaughtUp);
    assert!(rig.target.holds("a").await && rig.target.holds("b").await);
    assert_eq!(rig.owed().await, 0);
}

/// What a target is owed outlives the process and its database connection.
#[tokio::test]
async fn the_outbox_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let open = async || {
        let pool = Pool::connect(&DatabaseConfig {
            url: format!(
                "sqlite://{}?mode=rwc",
                dir.path().join("falcon.sqlite").display()
            ),
            ..DatabaseConfig::default()
        })
        .await
        .unwrap();
        pool.migrate().await.unwrap();
        pool
    };
    let before = Rig::over(open().await, Backend::new()).await;
    before.target.set_down(true);
    before.store("a").await;
    assert!(matches!(before.pass().await, Pass::TargetFailed(_)));
    before.pool.shutdown(true).await;

    let after = Rig::over(open().await, before.primary.clone()).await;
    assert_eq!(after.owed().await, 1);
    after.clock.advance(RETRY_FIRST);
    assert_eq!(after.pass().await, Pass::CaughtUp);
    assert!(after.target.holds("a").await);
}

/// A new target gets the footage recorded before it, without sending again
/// what it already holds, and gets it once more if its store is replaced.
#[tokio::test]
async fn a_new_or_replaced_target_is_backfilled() {
    let rig = Rig::new().await;
    rig.footage(&["a", "b"]).await;
    assert_eq!(rig.pass().await, Pass::Idle, "its store is not open yet");
    rig.target
        .inner
        .put(&k("a"), Bytes::from("a"), ContentType::octet_stream())
        .await
        .unwrap();
    rig.open_store(1).await;
    assert_eq!(rig.pass().await, Pass::CaughtUp);
    assert_eq!(rig.target.puts.load(Ordering::SeqCst), 3, "`a` was held");
    for key in ["a", "b", "init", SNAPSHOT] {
        assert!(rig.target.holds(key).await, "{key}");
        rig.target.inner.delete(&k(key)).await.unwrap();
    }
    assert_eq!(rig.pass().await, Pass::Idle);

    rig.open_store(1).await;
    assert_eq!(rig.pass().await, Pass::CaughtUp);
    for key in ["a", "b", "init", SNAPSHOT] {
        assert!(rig.target.holds(key).await, "{key}");
    }
}

#[tokio::test]
async fn a_delete_reaches_the_target() {
    let rig = Rig::new().await;
    rig.store("a").await;
    rig.pass().await;
    rig.stack().delete(&k("a")).await.unwrap();
    assert!(rig.target.holds("a").await, "deletes are queued too");
    assert_eq!(rig.pass().await, Pass::CaughtUp);
    assert!(!rig.target.holds("a").await);
}

/// An object deleted while it is being copied does not stay on the target.
#[tokio::test]
async fn a_delete_during_the_copy_wins() {
    let rig = Rig::new().await;
    rig.store("a").await;
    let gate = rig
        .target
        .gate
        .acquire_many(Semaphore::MAX_PERMITS as u32)
        .await
        .unwrap();
    let delete = async {
        // The copy holds its claim once its task is no longer due.
        while !rig
            .repo
            .due(TARGET, rig.clock.now(), 1)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
        rig.stack().delete(&k("a")).await.unwrap();
        drop(gate);
    };
    let (pass, ()) = tokio::join!(rig.pass(), delete);
    assert_eq!(pass, Pass::CaughtUp);
    assert!(!rig.target.holds("a").await);
    assert_eq!(rig.owed().await, 0);
}

/// A copy cut short by shutdown is due at once for the next process.
#[tokio::test]
async fn shutdown_gives_a_running_copy_back() {
    let rig = Rig::new().await;
    rig.store("a").await;
    rig.target.gate.forget_permits(Semaphore::MAX_PERMITS);
    let cancel = CancellationToken::new();
    let replicator = rig.replicator();
    let stop = async {
        while !rig
            .repo
            .due(TARGET, rig.clock.now(), 1)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
    };
    let (pass, ()) = tokio::join!(replicator.pass(&cancel), stop);
    assert_eq!(pass.unwrap(), Pass::Idle);
    let due = rig.repo.due(TARGET, rig.clock.now(), 1).await.unwrap();
    assert_eq!(due[0].attempts, 0);
}

/// An unreadable source keeps the copy owed; only an object every verified
/// store lacks is given up on. Neither says anything about the target: it
/// was sent nothing.
#[tokio::test]
async fn only_an_object_that_is_really_gone_is_given_up() {
    let rig = Rig::new().await;
    rig.store("a").await;
    rig.primary.set_down(true);
    assert_eq!(rig.pass().await, Pass::Idle);
    assert_eq!(rig.owed().await, 1, "the primary is down");
    rig.primary.set_down(false);

    rig.primary.inner.delete(&k("a")).await.unwrap();
    rig.clock.advance(RETRY_FIRST);
    let other: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
    let foreign = StoreIdentities::new(vec![foreign_store(&other).await]);
    let pass = rig
        .replicator_of(foreign)
        .pass(&CancellationToken::new())
        .await;
    assert_eq!(pass.unwrap(), Pass::Idle);
    assert_eq!(rig.owed().await, 1, "the primary is another database's");

    rig.clock.advance(RETRY_FIRST * 2);
    assert_eq!(rig.pass().await, Pass::Idle);
    assert_eq!(rig.owed().await, 0);
}

/// Three failed passes in a row degrade `storage:replication`, and the
/// first copy that lands recovers it.
#[tokio::test]
async fn a_failing_target_degrades_health_until_it_works() {
    let rig = Rig::new().await;
    rig.target.set_down(true);
    rig.store("a").await;
    let mut events = rig.bus.subscribe();
    let cancel = CancellationToken::new();
    let replicator = rig.replicator();
    let watch = async {
        let mut next = async || match events.next().await.unwrap().payload.clone() {
            EventPayload::SystemHealth(event) => (event.component, event.status),
            other => panic!("unexpected {other:?}"),
        };
        let component = "storage:replication".to_string();
        assert_eq!(next().await, (component.clone(), HealthStatus::Degraded));
        rig.target.set_down(false);
        assert_eq!(next().await, (component, HealthStatus::Up));
        cancel.cancel();
    };
    let (ran, ()) = tokio::join!(replicator.run(cancel.clone()), watch);
    ran.unwrap();
    assert!(rig.target.holds("a").await);
}

/// A target already failing does not recover on a pass that only failed to
/// read the source: it still took nothing.
#[tokio::test]
async fn an_unreadable_source_does_not_recover_a_failing_target() {
    let rig = Rig::new().await;
    rig.target.set_down(true);
    rig.store("a").await;
    let mut events = rig.bus.subscribe();
    let cancel = CancellationToken::new();
    let replicator = rig.replicator();
    let watch = async {
        assert!(events.next().await.is_some(), "degraded");
        rig.target.set_down(false);
        rig.primary.set_down(true);
        let attempts = async || {
            let later = rig.clock.now() + SignedDuration::from_hours(1);
            rig.repo.due(TARGET, later, 1).await.unwrap()[0].attempts
        };
        let before = attempts().await;
        while attempts().await < before + 2 {
            tokio::task::yield_now().await;
        }
        assert!(replicator.health.is_degraded());
        rig.primary.set_down(false);
        assert!(events.next().await.is_some(), "recovered");
        assert!(rig.target.holds("a").await);
        cancel.cancel();
    };
    let (ran, ()) = tokio::join!(replicator.run(cancel.clone()), watch);
    ran.unwrap();
}

/// The gauges say how much a target is owed and how long the oldest of it
/// has waited, and drop to zero once it caught up.
#[tokio::test]
async fn lag_is_published() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let gauges = || {
        let mut found = std::collections::BTreeMap::new();
        for (key, _, _, value) in snapshotter.snapshot().into_vec() {
            if let DebugValue::Gauge(value) = value {
                let op = key.key().labels().find(|l| l.key() == "op");
                let op = op.map_or("", |l| l.value());
                found.insert(format!("{}{op}", key.key().name()), value.0);
            }
        }
        found
    };
    let rig = Rig::new().await;
    rig.target.set_down(true);
    rig.store("a").await;
    rig.pass().await;
    let found = gauges();
    assert_eq!(found["falcon_replication_pendingcopy"], 1.0);
    assert_eq!(found["falcon_replication_pendingdelete"], 0.0);
    let lag = found["falcon_replication_lag_seconds"];
    assert!(
        (3_590.0..3_700.0).contains(&lag),
        "queued an hour ago: {lag}"
    );

    rig.target.set_down(false);
    rig.clock.advance(RETRY_FIRST);
    rig.pass().await;
    rig.pass().await;
    let found = gauges();
    assert_eq!(found["falcon_replication_pendingcopy"], 0.0);
    assert_eq!(found["falcon_replication_lag_seconds"], 0.0);
}

proptest! {
    /// Retries never come at once, never wait past the cap, and the first
    /// comes within the base delay.
    #[test]
    fn retries_back_off_within_bounds(failed in 0_u32..100, entropy: u64) {
        let delay = retry_delay(failed, entropy);
        let base = RETRY_FIRST.as_secs() << failed.min(6);
        let base = Duration::from_secs(base).min(RETRY_MAX);
        prop_assert!(delay >= base / 2 && delay <= base, "{delay:?} of {base:?}");
    }
}
