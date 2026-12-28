//! Export jobs any server answers for (adr/0088).
//!
//! A job runs in this server's own [`ExportQueue`]. What the queue knows of
//! it is copied to the database, and every server, this one included,
//! answers from there, so a client polling through a load balancer never
//! sees a job go backwards. Only the file stays with the server that made
//! it: [`super::relay`] sends its download there.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use falcon_core::{
    ClipBody, ClipExporter, ClipRange, ExportError, ExportId, ExportJob, PortError, ReplicaId,
    SignedManifest, Timelapse,
};
use falcon_db::{DbError, ExportJobRepo};
use falcon_live::ExportQueue;
use jiff::{SignedDuration, Timestamp};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// How often the rows are gone over while a job is unfinished, and so how
/// old its progress may be and how long a deleted one may go on.
const TELL_EVERY: Duration = Duration::from_secs(1);
/// How often when every job has finished: for those that expired, and those
/// that are no longer this server's.
const TIDY_EVERY: Duration = Duration::from_secs(60);
/// How long a job whose server is gone is kept as failed: as long as the
/// queue keeps one that finished.
const KEEP_LOST: SignedDuration = SignedDuration::from_hours(1);

/// Why a job failed whose server is gone.
const LOST: &str = "the server that held this export is gone; ask for the export again";

/// This server's export queue, and the jobs of all the servers.
pub(crate) struct SharedExports {
    queue: Arc<ExportQueue>,
    jobs: Arc<dyn ExportJobRepo>,
    me: ReplicaId,
    /// This server's jobs, as their rows have them, and those refused whose
    /// row may exist. Held while a job is
    /// queued and stored, so [`Self::tell`] never sees one without the
    /// other.
    told: Mutex<BTreeMap<ExportId, ExportJob>>,
}

impl SharedExports {
    pub(crate) fn new(
        queue: Arc<ExportQueue>,
        jobs: Arc<dyn ExportJobRepo>,
        me: ReplicaId,
    ) -> Arc<Self> {
        Arc::new(Self {
            queue,
            jobs,
            me,
            told: Mutex::default(),
        })
    }

    /// Keep the rows of this server's jobs current until `cancel` fires.
    /// Whoever looks after this server is gone then fails them.
    pub(crate) async fn run(self: Arc<Self>, cancel: CancellationToken) {
        loop {
            let pause = match self.tell().await {
                Ok(false) => TIDY_EVERY,
                Ok(true) => TELL_EVERY,
                Err(e) => {
                    warn!(error = %e, "could not store how the export jobs are doing; retrying");
                    TELL_EVERY
                }
            };
            tokio::select! {
                () = cancel.cancelled() => return,
                () = self.queue.changed() => {}
                () = tokio::time::sleep(pause) => {}
            }
        }
    }

    /// Store what changed, and drop the jobs that are no longer this
    /// server's. Returns whether any has yet to finish.
    async fn tell(&self) -> Result<bool, DbError> {
        let mut told = self.told.lock().await;
        self.drop_unheld(&mut told).await?;
        let jobs: BTreeMap<_, _> = self.queue.jobs().into_iter().map(|j| (j.id, j)).collect();
        let mut unfinished = false;
        for (id, job) in &jobs {
            let running = job.finished_at.is_none();
            // An unfinished one is written even as it was, to find out
            // whether it is still wanted.
            let ours = match told.get(id) {
                Some(row) if row == job && !running => continue,
                Some(_) => self.jobs.update(self.me, job).await?,
                // Its request ended before this server knew it stored.
                None => {
                    self.jobs.delete(*id).await?;
                    false
                }
            };
            if ours {
                told.insert(*id, job.clone());
                unfinished |= running;
            } else {
                self.queue.remove(*id).await;
                told.remove(id);
            }
        }
        // The queue forgot these: they expired, it keeps no more, or their
        // row was not confirmed.
        let forgotten: Vec<ExportId> = told
            .keys()
            .filter(|id| !jobs.contains_key(id))
            .copied()
            .collect();
        for id in forgotten {
            self.jobs.delete(id).await?;
            told.remove(&id);
        }
        Ok(unfinished)
    }

    /// Drop the jobs that were deleted, or settled as lost, on another
    /// server. With none finished there is nothing to ask: writing the
    /// unfinished ones tells. To be called before the queue lists its jobs,
    /// when it forgets the oldest it has no place for.
    async fn drop_unheld(&self, told: &mut BTreeMap<ExportId, ExportJob>) -> Result<(), DbError> {
        if told.values().all(|job| job.finished_at.is_none()) {
            return Ok(());
        }
        let held = self.jobs.held(self.me).await?;
        let dropped: Vec<ExportId> = told
            .keys()
            .filter(|id| !held.contains(id))
            .copied()
            .collect();
        for id in dropped {
            self.queue.remove(id).await;
            told.remove(&id);
        }
        Ok(())
    }

    /// Fail the jobs of servers that are gone, before any is read.
    async fn settle(&self) -> Result<(), DbError> {
        let now = Timestamp::now();
        let expires_at = now.saturating_add(KEEP_LOST).unwrap_or(now);
        let lost = self.jobs.settle_lost(LOST, now, expires_at).await?;
        if lost > 0 {
            warn!(jobs = lost, "export jobs were lost with their server");
        }
        Ok(())
    }
}

#[async_trait]
impl ClipExporter for SharedExports {
    async fn clip(&self, range: ClipRange) -> Result<Arc<dyn ClipBody>, ExportError> {
        self.queue.clip(range).await
    }

    async fn submit(
        &self,
        owner: String,
        range: ClipRange,
        timelapse: Option<Timelapse>,
    ) -> Result<ExportJob, ExportError> {
        let mut told = self.told.lock().await;
        let job = self.queue.submit(owner, range, timelapse).await?;
        match self.jobs.insert(self.me, &job).await {
            Ok(true) => {
                told.insert(job.id, job.clone());
                Ok(job)
            }
            Ok(false) => {
                self.queue.remove(job.id).await;
                Err(ExportError::Unavailable)
            }
            Err(e) => {
                // It may be stored all the same. Told of and not queued, its
                // row is one `tell` deletes, however often that takes.
                told.insert(job.id, job.clone());
                self.queue.remove(job.id).await;
                Err(e.into())
            }
        }
    }

    async fn job(&self, id: ExportId) -> Result<Option<ExportJob>, PortError> {
        self.settle().await.map_err(PortError::new)?;
        self.jobs.get(id).await.map_err(PortError::new)
    }

    async fn jobs(&self) -> Result<Vec<ExportJob>, PortError> {
        self.settle().await.map_err(PortError::new)?;
        self.jobs.list().await.map_err(PortError::new)
    }

    fn download(&self, id: ExportId) -> Option<Arc<dyn ClipBody>> {
        self.queue.download(id)
    }

    fn manifest(&self, id: ExportId) -> Option<SignedManifest> {
        self.queue.manifest(id)
    }

    async fn signing_key(&self) -> Result<String, PortError> {
        self.queue.signing_key().await
    }

    async fn remove(&self, id: ExportId) -> Result<Option<ExportJob>, PortError> {
        let mut told = self.told.lock().await;
        let job = self.jobs.delete(id).await.map_err(PortError::new)?;
        // Another server's stops when that server finds the row gone.
        if told.remove(&id).is_some() {
            self.queue.remove(id).await;
        }
        Ok(job)
    }
}

#[cfg(test)]
mod tests;
