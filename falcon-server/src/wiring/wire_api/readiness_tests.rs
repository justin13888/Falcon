use std::time::Duration;

use falcon_api::CheckStatus;
use falcon_core::ReplicaId;
use testkit::{TestInfra, camera_record, synthetic_camera_config};

use super::*;
use crate::camera_registry::test_registry;

/// One server of `cluster` on `infra`'s database, and what its `/readyz`
/// makes of its cameras: `None`, or why it is not ready.
struct Server<'a> {
    infra: &'a TestInfra,
    registry: Arc<CameraRegistry>,
    cluster: Arc<Cluster>,
}

impl<'a> Server<'a> {
    fn new(infra: &'a TestInfra, cluster: Arc<Cluster>) -> Self {
        Self {
            infra,
            registry: test_registry(infra, &GracefulShutdown::new(), None),
            cluster,
        }
    }

    fn sharing(infra: &'a TestInfra) -> Self {
        let leases = infra.repos.camera_leases.clone();
        let ttl = Duration::from_secs(60);
        Self::new(infra, Cluster::shared(leases, ReplicaId::new(), None, ttl))
    }

    async fn unready(&self) -> Option<String> {
        let TestInfra { repos, storage, .. } = self.infra;
        let ownership = camera_ownership(repos, &self.registry, &self.cluster);
        let stores = StoreIdentities::default();
        let probe = readiness_probe(repos.clone(), storage.clone(), stores, ownership);
        let report = probe().await;
        match report.checks["cameras"].clone() {
            CheckStatus::Ok => {
                assert!(report.is_ready(), "{report:?}");
                None
            }
            CheckStatus::Failed(why) => Some(why),
        }
    }
}

/// adr/0076: a server sharing the database is ready once it knows its
/// place and runs what it holds a lease on. One with no camera of its
/// own is ready, and one out of touch is not, whatever it runs.
#[tokio::test]
async fn readiness_asks_for_the_cameras_a_server_leases() {
    let infra = TestInfra::new().await.unwrap();
    let camera = synthetic_camera_config(falcon_core::CameraId::new());
    let record = camera_record(&camera);
    infra.repos.cameras.create_record(&record).await.unwrap();
    let (first, spare) = (Server::sharing(&infra), Server::sharing(&infra));

    let why = first.unready().await.unwrap();
    assert!(why.contains("no current camera leases"), "{why}");
    first.cluster.beat_now().await;
    assert!(first.cluster.share().owns(camera.id));
    let why = first.unready().await.unwrap();
    assert!(why.contains("runs none of the cameras"), "{why}");
    first.registry.start(&camera, 1).await.unwrap();
    assert_eq!(first.unready().await, None);

    // The one stored camera is taken.
    assert!(spare.unready().await.is_some(), "before its first beat");
    spare.cluster.beat_now().await;
    assert_eq!(spare.cluster.share().owned(), Some(0));
    assert_eq!(spare.unready().await, None);

    first.cluster.fence_now();
    assert_eq!(first.registry.running_count().await, 1);
    let why = first.unready().await.unwrap();
    assert!(why.contains("no current camera leases"), "{why}");
    first.cluster.beat_now().await;
    assert_eq!(first.unready().await, None);
    first.registry.stop_all().await;

    // Alone, every stored camera is its own to run.
    let alone = Server::new(&infra, Cluster::alone());
    assert!(alone.unready().await.is_some());
    infra.repos.cameras.delete(camera.id).await.unwrap();
    assert_eq!(alone.unready().await, None, "there is none to run");
}
