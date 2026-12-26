#![allow(clippy::unwrap_used)]

use std::num::NonZeroU32;
use std::time::Duration;

use falcon_core::{CameraId, ClipRange, ExportState, Timelapse};
use jiff::SignedDuration;

use super::*;
use crate::repositories::{CameraLeaseRepo as _, SqlxCameraLeaseRepo};
use crate::testing::contract_tests;

const TTL: Duration = Duration::from_secs(60);
const HOUR: SignedDuration = SignedDuration::from_hours(1);

contract_tests!(
    a_job_reads_back_as_written_in_every_state,
    only_a_running_server_takes_jobs,
    a_gone_servers_jobs_have_all_failed,
    a_job_is_written_only_by_its_holder,
    expired_jobs_are_forgotten,
);

fn job(timelapse: Option<Timelapse>) -> ExportJob {
    let from = Timestamp::new(1_800_000_000, 5).unwrap();
    ExportJob {
        id: ExportId::new(),
        owner: "user:a".into(),
        range: ClipRange {
            camera_id: CameraId::new(),
            from,
            to: from + HOUR,
        },
        timelapse,
        state: ExportState::Queued,
        created_at: Timestamp::now(),
        finished_at: None,
        expires_at: None,
    }
}

fn finished(mut job: ExportJob, state: ExportState) -> ExportJob {
    let now = Timestamp::now();
    job.state = state;
    job.finished_at = Some(now);
    job.expires_at = Some(now + HOUR);
    job
}

fn failed(reason: &str) -> ExportState {
    ExportState::Failed {
        reason: reason.into(),
    }
}

/// A server reached at `address`, running for a minute.
async fn server(pool: &Pool, address: Option<&str>) -> ReplicaId {
    let id = ReplicaId::new();
    SqlxCameraLeaseRepo::new(pool.clone())
        .heartbeat(id, address.map(str::to_owned), TTL)
        .await
        .unwrap();
    id
}

async fn kill(pool: &Pool, server: ReplicaId) {
    on_pool!(pool, |p| {
        sqlx::query("UPDATE replicas SET expires_at = 1 WHERE id = $1")
            .bind(server.to_string())
            .execute(p)
            .await
            .unwrap()
            .rows_affected()
    });
}

async fn a_job_reads_back_as_written_in_every_state(pool: Pool) {
    let repo = SqlxExportJobRepo::new(pool.clone());
    let me = server(&pool, None).await;
    let n = |n| NonZeroU32::new(n).unwrap();
    let mut jobs = Vec::new();
    for timelapse in [
        None,
        Some(Timelapse::Speed(n(u32::MAX))),
        Some(Timelapse::Seconds(n(30))),
    ] {
        let mut job = job(timelapse);
        assert!(repo.insert(me, &job).await.unwrap());
        assert_eq!(repo.get(job.id).await.unwrap().as_ref(), Some(&job));
        job.state = ExportState::Running {
            scanned: 3,
            total: 9,
        };
        let ready = finished(
            job.clone(),
            ExportState::Ready {
                size_bytes: 1 << 40,
            },
        );
        let broken = finished(job.clone(), failed("no footage"));
        for next in [job, ready, broken] {
            assert!(repo.update(me, &next).await.unwrap());
            assert_eq!(repo.get(next.id).await.unwrap().as_ref(), Some(&next));
            jobs.retain(|job: &ExportJob| job.id != next.id);
            jobs.push(next);
        }
    }
    assert_eq!(repo.list().await.unwrap(), jobs, "oldest first");
    let first = jobs.remove(0);
    assert_eq!(repo.delete(first.id).await.unwrap(), Some(first.clone()));
    assert_eq!(repo.delete(first.id).await.unwrap(), None);
    assert_eq!(repo.get(first.id).await.unwrap(), None);
}

/// A server that has not said it runs yet, or no longer does, stores no job
/// that would at once be lost.
async fn only_a_running_server_takes_jobs(pool: Pool) {
    let repo = SqlxExportJobRepo::new(pool.clone());
    assert!(!repo.insert(ReplicaId::new(), &job(None)).await.unwrap());
    let gone = server(&pool, None).await;
    kill(&pool, gone).await;
    assert!(!repo.insert(gone, &job(None)).await.unwrap());
    assert!(repo.list().await.unwrap().is_empty());
}

/// Issue #135: whatever a server that is gone was doing with a job, the job
/// has failed, with a reason and an end; another server's is untouched.
async fn a_gone_servers_jobs_have_all_failed(pool: Pool) {
    let repo = SqlxExportJobRepo::new(pool.clone());
    let doomed = server(&pool, Some("http://a:3000/")).await;
    let other = server(&pool, Some("http://b:3000/")).await;
    let queued = job(None);
    let ready = finished(job(None), ExportState::Ready { size_bytes: 7 });
    let broken = finished(job(None), failed("no footage"));
    let theirs = job(None);
    for (holder, job) in [
        (doomed, &queued),
        (doomed, &ready),
        (doomed, &broken),
        (other, &theirs),
    ] {
        assert!(repo.insert(holder, job).await.unwrap());
    }
    let settle = async |at| repo.settle_lost("the server is gone", at, at + HOUR).await;
    assert_eq!(settle(Timestamp::now()).await.unwrap(), 0, "all run");
    let held = repo.held(doomed).await.unwrap();
    assert_eq!(held, BTreeSet::from([queued.id, ready.id, broken.id]));
    repo.delete(queued.id).await.unwrap();
    let held = repo.held(doomed).await.unwrap();
    assert_eq!(held, BTreeSet::from([ready.id, broken.id]));
    assert!(repo.insert(doomed, &queued).await.unwrap());
    assert_eq!(
        repo.holder(ready.id).await.unwrap(),
        Some(ExportHolder {
            replica: doomed,
            address: Some("http://a:3000/".into()),
        })
    );

    kill(&pool, doomed).await;
    assert_eq!(repo.holder(ready.id).await.unwrap(), None);
    let at = Timestamp::now();
    assert_eq!(settle(at).await.unwrap(), 3);
    assert!(repo.held(doomed).await.unwrap().is_empty());
    let held = repo.held(other).await.unwrap();
    assert_eq!(held, BTreeSet::from([theirs.id]));
    assert_eq!(settle(at + HOUR).await.unwrap(), 0, "settled once");
    let expected = [
        ExportJob {
            state: failed("the server is gone"),
            finished_at: Some(at),
            expires_at: Some(at + HOUR),
            ..queued
        },
        // Its file went with the server; it expires when it would have.
        ExportJob {
            state: failed("the server is gone"),
            ..ready
        },
        broken,
        theirs,
    ];
    assert_eq!(repo.list().await.unwrap(), expected);
}

/// A server that was taken for gone cannot bring its job back, nor can one
/// whose job was deleted.
async fn a_job_is_written_only_by_its_holder(pool: Pool) {
    let repo = SqlxExportJobRepo::new(pool.clone());
    let (me, other) = (server(&pool, None).await, server(&pool, None).await);
    let mut mine = job(None);
    assert!(repo.insert(me, &mine).await.unwrap());
    mine.state = ExportState::Running {
        scanned: 1,
        total: 2,
    };
    assert!(!repo.update(other, &mine).await.unwrap());
    assert!(repo.update(me, &mine).await.unwrap());

    kill(&pool, me).await;
    let now = Timestamp::now();
    repo.settle_lost("gone", now, now + HOUR).await.unwrap();
    assert!(!repo.update(me, &mine).await.unwrap());
    assert_eq!(
        repo.get(mine.id).await.unwrap().unwrap().state,
        failed("gone")
    );
    repo.delete(mine.id).await.unwrap();
    assert!(!repo.update(me, &mine).await.unwrap());
}

async fn expired_jobs_are_forgotten(pool: Pool) {
    let repo = SqlxExportJobRepo::new(pool.clone());
    let me = server(&pool, None).await;
    let mut old = finished(job(None), failed("no footage"));
    old.expires_at = Some(Timestamp::now() - SignedDuration::from_secs(1));
    assert!(repo.insert(me, &old).await.unwrap());
    assert_eq!(repo.get(old.id).await.unwrap(), None);
    assert!(repo.list().await.unwrap().is_empty());
    // The next job clears its row away.
    assert!(repo.insert(me, &job(None)).await.unwrap());
    assert_eq!(repo.delete(old.id).await.unwrap(), None);
}
