#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use falcon_core::{BroadcastEventBus, EventBus, ExportId, ExportJob};
use falcon_db::{ClusterView, DbError, ExportHolder, ExportJobRepo, Pool, SqlxExportJobRepo};
use jiff::Timestamp;
use testkit::TestInfra;

use super::*;

const TTL: Duration = Duration::from_secs(60);

/// A server on `infra`'s database that others reach at `address`. The
/// leases work the same on SQLite, which only a test shares.
pub(super) fn member(infra: &TestInfra, address: Option<Url>) -> Arc<Cluster> {
    let leases = infra.repos.camera_leases.clone();
    Cluster::shared(leases, ReplicaId::new(), address, TTL)
}

/// Export jobs over a connection that can be lost, one kind of call at a
/// time.
pub(super) struct FlakyJobs {
    jobs: Arc<dyn ExportJobRepo>,
    /// Over a closed pool, so every call fails as it does for real.
    lost: SqlxExportJobRepo,
    /// The calls that fail, and whether the database did as asked before the
    /// answer was lost.
    failing: parking_lot::Mutex<BTreeMap<&'static str, bool>>,
}

impl FlakyJobs {
    pub(super) async fn over(infra: &TestInfra) -> Arc<Self> {
        let closed = Pool::connect_in_memory_for_tests().await.unwrap();
        closed.shutdown(false).await;
        Arc::new(Self {
            jobs: infra.repos.export_jobs.clone(),
            lost: SqlxExportJobRepo::new(closed),
            failing: parking_lot::Mutex::default(),
        })
    }

    /// From now on `call` fails, `done` all the same or not.
    pub(super) fn fail(&self, call: &'static str, done: bool) {
        self.failing.lock().insert(call, done);
    }

    pub(super) fn recover(&self) {
        self.failing.lock().clear();
    }
}

/// `$call` of the jobs, or its failure.
macro_rules! flaky {
    ($self:ident.$call:ident($($arg:expr),*)) => {{
        let failing = $self.failing.lock().get(stringify!($call)).copied();
        if failing != Some(false) {
            let answer = $self.jobs.$call($($arg),*).await;
            if failing.is_none() {
                return answer;
            }
            answer?;
        }
        $self.lost.$call($($arg),*).await
    }};
}

#[async_trait::async_trait]
impl ExportJobRepo for FlakyJobs {
    async fn insert(&self, holder: ReplicaId, job: &ExportJob) -> Result<bool, DbError> {
        flaky!(self.insert(holder, job))
    }
    async fn update(&self, holder: ReplicaId, job: &ExportJob) -> Result<bool, DbError> {
        flaky!(self.update(holder, job))
    }
    async fn settle_lost(
        &self,
        reason: &str,
        now: Timestamp,
        expires_at: Timestamp,
    ) -> Result<u64, DbError> {
        flaky!(self.settle_lost(reason, now, expires_at))
    }
    async fn get(&self, id: ExportId) -> Result<Option<ExportJob>, DbError> {
        flaky!(self.get(id))
    }
    async fn list(&self) -> Result<Vec<ExportJob>, DbError> {
        flaky!(self.list())
    }
    async fn held(&self, holder: ReplicaId) -> Result<BTreeSet<ExportId>, DbError> {
        flaky!(self.held(holder))
    }
    async fn holder(&self, id: ExportId) -> Result<Option<ExportHolder>, DbError> {
        flaky!(self.holder(id))
    }
    async fn delete(&self, id: ExportId) -> Result<Option<ExportJob>, DbError> {
        flaky!(self.delete(id))
    }
}

impl Cluster {
    pub(crate) async fn beat_now(&self) -> Duration {
        self.beat(self.member.as_ref().unwrap(), false)
            .await
            .unwrap()
    }

    pub(crate) fn fence_now(&self) {
        self.fence();
    }

    pub(crate) async fn leave_now(&self) {
        let member = self.member.as_ref().unwrap();
        member.leases.leave(member.me).await.unwrap();
    }
}

fn owned(cluster: &Cluster) -> BTreeSet<CameraId> {
    cluster.share().owned.clone().unwrap()
}

fn health() -> Arc<HealthSignal> {
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
    Arc::new(HealthSignal::new("cluster:leases", bus))
}

/// Issue #46: servers come to an even share each, never recording a camera
/// another still does, and take over when one leaves.
#[tokio::test]
async fn servers_share_the_cameras_evenly() {
    let infra = TestInfra::new().await.unwrap();
    let mut cameras = BTreeSet::new();
    for n in 0..5 {
        cameras.insert(infra.insert_camera(&format!("c{n}")).await.unwrap());
    }
    let (a, b) = (member(&infra, None), member(&infra, None));
    a.beat_now().await;
    assert_eq!(owned(&a), cameras, "alone, it records them all");

    // The newcomer gets nothing before the other has stopped recording it.
    b.beat_now().await;
    assert!(owned(&b).is_empty());
    a.beat_now().await;
    let surplus: Vec<CameraId> = a.share().surplus().collect();
    assert_eq!((owned(&a).len(), surplus.len()), (3, 2));
    b.beat_now().await;
    assert!(owned(&b).is_empty(), "their chains have not stopped yet");
    for id in &surplus {
        assert!(!a.share().owns(*id));
        a.give_back(*id).await.unwrap();
    }
    b.beat_now().await;
    assert_eq!(owned(&b), surplus.iter().copied().collect());
    assert!(a.share().leads ^ b.share().leads, "one of them leads");
    let first = surplus.first().unwrap();
    assert_eq!(b.share().owner(*first), Owner::Me);
    a.beat_now().await;
    assert_eq!(a.share().owner(*first), Owner::Peer(None));

    a.leave_now().await;
    b.beat_now().await;
    assert_eq!(owned(&b), cameras);
    assert!(b.share().leads);
}

/// A camera added through a server is that server's while it has room, and
/// otherwise left to the others.
#[tokio::test]
async fn a_new_camera_is_taken_where_there_is_room() {
    let infra = TestInfra::new().await.unwrap();
    let (a, b) = (member(&infra, None), member(&infra, None));
    a.beat_now().await;
    b.beat_now().await;
    let first = infra.insert_camera("first").await.unwrap();
    assert!(a.take(first).await.unwrap());
    assert!(!b.take(first).await.unwrap(), "the other server's");
    let second = infra.insert_camera("second").await.unwrap();
    assert!(!a.take(second).await.unwrap(), "it has its share");
    assert!(b.take(second).await.unwrap());
    assert!(a.share().owns(first) && b.share().owns(second));
}

/// A camera taken again before it was given back stays: releasing it then
/// would let another server record it beside this one.
#[tokio::test]
async fn a_camera_taken_again_is_not_given_back() {
    let infra = TestInfra::new().await.unwrap();
    let (a, b) = (member(&infra, None), member(&infra, None));
    for name in ["first", "second"] {
        infra.insert_camera(name).await.unwrap();
    }
    a.beat_now().await;
    b.beat_now().await;
    a.beat_now().await;
    let surplus = a.share().surplus().next().unwrap();
    // Room again before the next beat.
    b.leave_now().await;
    infra.insert_camera("third").await.unwrap();
    assert!(a.take(surplus).await.unwrap());
    a.give_back(surplus).await.unwrap();
    b.beat_now().await;
    assert!(a.share().owns(surplus) && !b.share().owns(surplus));
}

/// Issue #46: a server shutting down takes no more cameras but keeps the
/// ones it has until it is told its chains have stopped. Then it gives them
/// up at once, long before their leases end.
#[tokio::test]
async fn a_stopping_server_keeps_its_leases_until_its_chains_have_stopped() {
    let infra = TestInfra::new().await.unwrap();
    let first = infra.insert_camera("first").await.unwrap();
    let (stopping, peer) = (member(&infra, None), member(&infra, None));
    let (closing, leaving) = (CancellationToken::new(), CancellationToken::new());
    let keeper = {
        let (cluster, closing, leaving) = (stopping.clone(), closing.clone(), leaving.clone());
        tokio::spawn(async move { cluster.run(health(), closing, leaving).await })
    };
    let mut share = stopping.watch();
    share.wait_for(|share| share.owns(first)).await.unwrap();

    closing.cancel();
    let second = infra.insert_camera("second").await.unwrap();
    // Let it beat again, and see that it did by what it hears of.
    peer.beat_now().await;
    assert_eq!(owned(&peer), BTreeSet::from([second]));
    stopping.heard(Signal::Leases);
    share
        .wait_for(|share| share.owner(second) == Owner::Peer(None))
        .await
        .unwrap();
    peer.leave_now().await;
    stopping.heard(Signal::Leases);
    share
        .wait_for(|share| share.owner(second) != Owner::Peer(None))
        .await
        .unwrap();
    assert_eq!(owned(&stopping), BTreeSet::from([first]), "takes no more");

    peer.beat_now().await;
    assert!(!peer.share().owns(first), "it may still be recording");
    leaving.cancel();
    keeper.await.unwrap();
    peer.beat_now().await;
    assert_eq!(owned(&peer), BTreeSet::from([first, second]));
}

/// A database that answers until told not to.
struct Silenced {
    camera: CameraId,
    silent: AtomicBool,
}

#[async_trait::async_trait]
impl CameraLeaseRepo for Silenced {
    async fn heartbeat(
        &self,
        _: ReplicaId,
        _: Option<String>,
        _: Duration,
    ) -> Result<Vec<CameraId>, DbError> {
        if self.silent.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(vec![self.camera])
    }
    async fn acquire(&self, _: ReplicaId, _: Duration, _: u32) -> Result<Vec<CameraId>, DbError> {
        Ok(Vec::new())
    }
    async fn claim(&self, _: ReplicaId, _: Duration, _: CameraId) -> Result<bool, DbError> {
        Ok(false)
    }
    async fn release(&self, _: ReplicaId, _: CameraId) -> Result<(), DbError> {
        Ok(())
    }
    async fn leave(&self, _: ReplicaId) -> Result<(), DbError> {
        Ok(())
    }
    async fn view(&self, _: ReplicaId) -> Result<ClusterView, DbError> {
        Ok(ClusterView {
            cameras: 1,
            replicas: 1,
            ..ClusterView::default()
        })
    }
    async fn announce_cameras(&self) -> Result<(), DbError> {
        Ok(())
    }
}

/// Issue #46: a server that loses the database, even one that hangs rather
/// than fails, stops recording before its lease can end, and goes on once
/// the database is back.
#[tokio::test(start_paused = true)]
async fn a_server_out_of_touch_stops_before_its_lease_ends() {
    let database = Arc::new(Silenced {
        camera: CameraId::new(),
        silent: AtomicBool::new(false),
    });
    let cluster = Cluster::shared(database.clone(), ReplicaId::new(), None, TTL);
    let mut share = cluster.watch();
    let leaving = CancellationToken::new();
    let keeper = {
        let (cluster, leaving) = (cluster.clone(), leaving.clone());
        let health = health();
        tokio::spawn(async move { cluster.run(health, CancellationToken::new(), leaving).await })
    };
    share
        .wait_for(|share| share.owns(database.camera))
        .await
        .unwrap();
    // It renews as long as the database answers.
    tokio::time::sleep(TTL * 5).await;
    assert!(cluster.share().owns(database.camera));

    database.silent.store(true, Ordering::SeqCst);
    let lost_at = Instant::now();
    share
        .wait_for(|share| !share.owns(database.camera))
        .await
        .unwrap();
    assert!(!cluster.share().current);
    // Its last renewal was at the latest just now.
    assert!(lost_at.elapsed() < TTL, "{:?}", lost_at.elapsed());

    database.silent.store(false, Ordering::SeqCst);
    share
        .wait_for(|share| share.owns(database.camera))
        .await
        .unwrap();
    leaving.cancel();
    keeper.await.unwrap();
}

#[tokio::test]
async fn a_server_that_is_alone_records_everything() {
    let cluster = Cluster::alone();
    let camera = CameraId::new();
    assert!(cluster.share().owns(camera) && cluster.share().leads);
    assert!(cluster.take(camera).await.unwrap());
    assert_eq!(cluster.share().owner(camera), Owner::Me);
}
