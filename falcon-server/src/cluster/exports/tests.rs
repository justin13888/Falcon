#![allow(clippy::unwrap_used)]

use falcon_core::{CameraId, ExportState, INLINE_CLIP_MAX_SPAN};
use falcon_live::{Exporter, QueueLimits};
use testkit::TestInfra;

use super::*;

const TTL: Duration = Duration::from_secs(60);

/// A server on `infra`'s database, with a queue of its own that nothing
/// works off until [`ExportQueue::run`].
struct Server {
    exports: Arc<SharedExports>,
    me: ReplicaId,
}

impl Server {
    /// One the others know to be running.
    async fn start(infra: &TestInfra) -> Self {
        Self::retaining(infra, 1).await
    }

    /// One that keeps `retained` finished jobs.
    async fn retaining(infra: &TestInfra, retained: usize) -> Self {
        let server = Self::unannounced(infra, retained);
        let leases = &infra.repos.camera_leases;
        leases.heartbeat(server.me, None, TTL).await.unwrap();
        server
    }

    fn unannounced(infra: &TestInfra, retained: usize) -> Self {
        let repos = &infra.repos;
        let exporter = Exporter::new(
            infra.media.clone(),
            repos.chunks.clone(),
            repos.segments.clone(),
            repos.recordings.clone(),
        );
        let limits = QueueLimits {
            waiting: 2,
            retained,
            ..QueueLimits::default()
        };
        let queue = ExportQueue::new(exporter, repos.holds.clone(), limits);
        let me = ReplicaId::new();
        Self {
            exports: SharedExports::new(queue, repos.export_jobs.clone(), me),
            me,
        }
    }

    async fn submit(&self, camera: CameraId) -> Result<ExportJob, ExportError> {
        let from = Timestamp::UNIX_EPOCH;
        let range = ClipRange {
            camera_id: camera,
            from,
            to: from + INLINE_CLIP_MAX_SPAN,
        };
        self.exports.submit("user:a".into(), range, None).await
    }

    async fn job(&self, id: ExportId) -> Option<ExportJob> {
        self.exports.job(id).await.unwrap()
    }

    /// Work the queue off, and store how it went.
    async fn work(&self) {
        let queue = self.exports.queue.clone();
        let idle = async {
            while queue.jobs().iter().any(|job| job.finished_at.is_none()) {
                tokio::task::yield_now().await;
            }
        };
        queue.clone().run(idle).await;
        self.exports.tell().await.unwrap();
    }
}

/// Issue #135: a job submitted to one server is the same job on the other,
/// from the moment it is accepted to its end.
#[tokio::test]
async fn every_server_answers_for_a_job_alike() {
    let infra = TestInfra::new().await.unwrap();
    let camera = infra.insert_camera("porch").await.unwrap();
    let (a, b) = (Server::start(&infra).await, Server::start(&infra).await);
    let job = a.submit(camera).await.unwrap();
    let theirs = b.submit(camera).await.unwrap();
    assert_eq!(b.job(job.id).await.as_ref(), Some(&job));
    assert_eq!(a.job(job.id).await.as_ref(), Some(&job));
    let all = a.exports.jobs().await.unwrap();
    assert_eq!(all, [job.clone(), theirs.clone()]);
    assert_eq!(b.exports.jobs().await.unwrap(), all);

    a.work().await;
    let done = b.job(job.id).await.unwrap();
    let ExportState::Failed { reason } = &done.state else {
        panic!("an export of no footage: {done:?}");
    };
    assert_eq!(reason, "no footage in the range");
    assert_eq!(a.job(job.id).await, Some(done));
    assert_eq!(b.job(theirs.id).await, Some(theirs), "not a's to run");
}

/// Issue #135: when the server that held them is gone, its jobs have
/// failed, on every server alike: neither endlessly queued nor unknown.
#[tokio::test]
async fn the_jobs_of_a_gone_server_have_failed() {
    let infra = TestInfra::new().await.unwrap();
    let camera = infra.insert_camera("porch").await.unwrap();
    let gone = Server::start(&infra).await;
    let (a, b) = (Server::start(&infra).await, Server::start(&infra).await);
    let job = gone.submit(camera).await.unwrap();
    infra.repos.camera_leases.leave(gone.me).await.unwrap();

    let lost = a.job(job.id).await.unwrap();
    assert_eq!(
        lost.state,
        ExportState::Failed {
            reason: LOST.into()
        }
    );
    assert_eq!(
        lost.expires_at.unwrap(),
        lost.finished_at.unwrap() + KEEP_LOST
    );
    assert_eq!(b.job(job.id).await, Some(lost.clone()));
    // Taken for gone while it still ran, it drops the job rather than
    // bring it back.
    gone.exports.tell().await.unwrap();
    assert!(gone.exports.queue.jobs().is_empty());
    assert_eq!(b.job(job.id).await, Some(lost));
}

/// Whichever server is asked to delete a job, the one running it stops.
#[tokio::test]
async fn a_job_deleted_on_another_server_stops() {
    let infra = TestInfra::new().await.unwrap();
    let camera = infra.insert_camera("porch").await.unwrap();
    let (a, b) = (Server::start(&infra).await, Server::start(&infra).await);
    let (first, second) = (
        a.submit(camera).await.unwrap(),
        a.submit(camera).await.unwrap(),
    );
    let removed = b.exports.remove(first.id).await.unwrap();
    assert_eq!(removed.map(|job| job.id), Some(first.id));
    assert_eq!(a.job(first.id).await, None);
    assert!(a.exports.tell().await.unwrap(), "the second still waits");
    let left = a.exports.queue.jobs();
    assert_eq!(left.iter().map(|j| j.id).collect::<Vec<_>>(), [second.id]);
    // Its own, at once.
    a.exports.remove(second.id).await.unwrap();
    assert!(a.exports.queue.jobs().is_empty());
    assert_eq!(b.exports.remove(second.id).await.unwrap(), None);
}

/// Issue #135: a finished job deleted through another server is dropped by
/// the one that ran it, and takes no older job's place there.
#[tokio::test]
async fn a_finished_job_deleted_on_another_server_frees_its_place() {
    let infra = TestInfra::new().await.unwrap();
    let camera = infra.insert_camera("porch").await.unwrap();
    let a = Server::retaining(&infra, 2).await;
    let b = Server::start(&infra).await;
    let wanted = a.submit(camera).await.unwrap().id;
    let deleted = a.submit(camera).await.unwrap().id;
    a.work().await;
    let ids = || {
        let jobs = a.exports.queue.jobs();
        jobs.iter().map(|job| job.id).collect::<Vec<_>>()
    };
    assert_eq!(ids(), [wanted, deleted]);
    b.exports.remove(deleted).await.unwrap().unwrap();
    assert!(!a.exports.tell().await.unwrap(), "nothing to hurry for");
    assert_eq!(ids(), [wanted]);

    let newest = a.submit(camera).await.unwrap().id;
    a.work().await;
    assert_eq!(ids(), [wanted, newest]);
    assert!(b.job(wanted).await.is_some());
}

/// Issue #135: a server taken for gone while it runs drops the jobs it had
/// finished too: they have failed on every server.
#[tokio::test]
async fn a_finished_job_settled_as_lost_is_dropped() {
    let infra = TestInfra::new().await.unwrap();
    let camera = infra.insert_camera("porch").await.unwrap();
    let (a, b) = (Server::start(&infra).await, Server::start(&infra).await);
    let job = a.submit(camera).await.unwrap();
    a.work().await;
    let leases = &infra.repos.camera_leases;
    leases.leave(a.me).await.unwrap();
    let settled = b.job(job.id).await.unwrap();
    // It is back, and none the wiser.
    leases.heartbeat(a.me, None, TTL).await.unwrap();
    assert_eq!(a.job(job.id).await.as_ref(), Some(&settled));
    a.exports.tell().await.unwrap();
    assert!(a.exports.queue.jobs().is_empty());
    assert_eq!(b.job(job.id).await, Some(settled), "its row stays");
}

/// Each server refuses and forgets by its own limits, on every server's
/// list.
#[tokio::test]
async fn limits_are_each_servers_own() {
    let infra = TestInfra::new().await.unwrap();
    let camera = infra.insert_camera("porch").await.unwrap();
    let (a, b) = (Server::start(&infra).await, Server::start(&infra).await);
    a.submit(camera).await.unwrap();
    let kept = a.submit(camera).await.unwrap();
    let refused = a.submit(camera).await;
    assert!(matches!(refused, Err(ExportError::QueueFull)));
    assert_eq!(b.exports.jobs().await.unwrap().len(), 2);
    let theirs = b.submit(camera).await.unwrap();

    // It keeps one finished job.
    a.work().await;
    let ids = |jobs: Vec<ExportJob>| jobs.iter().map(|j| j.id).collect::<Vec<_>>();
    let listed = ids(b.exports.jobs().await.unwrap());
    assert_eq!(listed, [kept.id, theirs.id]);
}

/// A job that could not be stored is not taken, nor left running.
#[tokio::test]
async fn a_job_no_server_could_answer_for_is_refused() {
    let infra = TestInfra::new().await.unwrap();
    let camera = infra.insert_camera("porch").await.unwrap();
    let server = Server::unannounced(&infra, 1);
    let refused = server.submit(camera).await;
    assert!(matches!(refused, Err(ExportError::Unavailable)));
    assert!(server.exports.queue.jobs().is_empty());

    // One whose request ended before it was stored.
    let range = ClipRange {
        camera_id: camera,
        from: Timestamp::UNIX_EPOCH,
        to: Timestamp::UNIX_EPOCH + INLINE_CLIP_MAX_SPAN,
    };
    let queue = &server.exports.queue;
    queue.submit("user:a".into(), range, None).await.unwrap();
    assert!(!server.exports.tell().await.unwrap());
    assert!(queue.jobs().is_empty());
}

/// The running task stores a job's end at once, not at its next turn.
#[tokio::test]
async fn the_end_of_a_job_is_told_at_once() {
    let infra = TestInfra::new().await.unwrap();
    let camera = infra.insert_camera("porch").await.unwrap();
    let (a, b) = (Server::start(&infra).await, Server::start(&infra).await);
    let cancel = CancellationToken::new();
    let telling = tokio::spawn(a.exports.clone().run(cancel.clone()));
    let worker = a.exports.queue.clone();
    let working = tokio::spawn(worker.run(cancel.clone().cancelled_owned()));
    let job = a.submit(camera).await.unwrap();
    let ended = async {
        while b.job(job.id).await.unwrap().finished_at.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), ended)
        .await
        .unwrap();
    cancel.cancel();
    telling.await.unwrap();
    working.await.unwrap();
}
