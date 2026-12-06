//! The export job queue (adr/0041).
//!
//! One worker scans jobs in submission order; at most
//! [`QueueLimits::waiting`] jobs wait behind it. A finished job is kept,
//! with its laid-out clip when it succeeded, until [`QueueLimits::ttl`]
//! after it finished, and at most [`QueueLimits::retained`] finished jobs
//! are kept at once, the oldest forgotten first. Nothing survives a restart.
//! A job keeps only the layout; each download opens its own reader, so the
//! fragment a download caches is freed when it ends.
//!
//! Expiry is applied on every call rather than by a timer, so an idle queue
//! costs nothing.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use falcon_core::{
    ClipBody, ClipExporter, ClipRange, ExportError, ExportId, ExportJob, ExportState, PortError,
};
use jiff::{SignedDuration, Timestamp};
use metrics::counter;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tracing::{debug, error};

use super::{Clip, ClipFile, Exporter};

/// How many jobs may wait, how many finished jobs are kept, and for how
/// long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueLimits {
    /// Jobs queued behind the running one; one more is refused.
    pub waiting: usize,
    /// Finished jobs kept; past it the oldest finished is forgotten.
    pub retained: usize,
    /// How long a finished job is kept after it finished.
    pub ttl: SignedDuration,
}

impl Default for QueueLimits {
    fn default() -> Self {
        Self {
            waiting: 4,
            retained: 16,
            ttl: SignedDuration::from_hours(1),
        }
    }
}

#[derive(Debug)]
struct Entry {
    job: ExportJob,
    clip: Option<Arc<ClipFile>>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Debug, Default)]
struct State {
    /// Every known job; ids are UUIDv7, so this is submission order.
    jobs: BTreeMap<ExportId, Entry>,
    waiting: VecDeque<ExportId>,
}

impl State {
    /// Forget finished jobs past their expiry, then the oldest finished
    /// ones beyond `retained`.
    fn prune(&mut self, now: Timestamp, retained: usize) {
        self.jobs
            .retain(|_, e| e.job.expires_at.is_none_or(|at| at > now));
        let mut finished: Vec<(Timestamp, ExportId)> = self
            .jobs
            .iter()
            .filter_map(|(id, e)| e.job.finished_at.map(|at| (at, *id)))
            .collect();
        if finished.len() > retained {
            finished.sort_unstable();
            for (_, id) in finished.iter().take(finished.len() - retained) {
                self.jobs.remove(id);
            }
        }
    }
}

/// Runs export jobs; see the module docs. Also serves inline clips.
#[derive(Debug)]
pub struct ExportQueue {
    exporter: Exporter,
    limits: QueueLimits,
    state: Mutex<State>,
    wake: Notify,
}

impl ExportQueue {
    #[must_use]
    pub fn new(exporter: Exporter, limits: QueueLimits) -> Arc<Self> {
        Arc::new(Self {
            exporter,
            limits,
            state: Mutex::new(State::default()),
            wake: Notify::new(),
        })
    }

    /// The worker: runs queued jobs one at a time until `shutdown`
    /// completes, abandoning the job in progress.
    pub async fn run(self: Arc<Self>, shutdown: impl Future<Output = ()>) {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => return,
                () = self.run_next() => {}
            }
        }
    }

    /// Wait for a queued job and run it.
    pub(crate) async fn run_next(&self) {
        loop {
            let next = self.state.lock().waiting.pop_front();
            if let Some(id) = next {
                self.execute(id).await;
                return;
            }
            // `notify_one` stores a permit when no one waits, so a job
            // submitted between the pop and this await is not missed.
            self.wake.notified().await;
        }
    }

    async fn execute(&self, id: ExportId) {
        let (range, cancelled) = {
            let mut state = self.state.lock();
            let Some(entry) = state.jobs.get_mut(&id) else {
                return;
            };
            entry.job.state = ExportState::Running {
                scanned: 0,
                total: 0,
            };
            (entry.job.range, Arc::clone(&entry.cancelled))
        };
        debug!(export_id = %id, camera_id = %range.camera_id, "export job started");
        let progress = |scanned: u64, total: u64| {
            if let Some(entry) = self.state.lock().jobs.get_mut(&id) {
                entry.job.state = ExportState::Running { scanned, total };
            }
        };
        let outcome = self.exporter.scan(range, &progress, &cancelled).await;
        let now = Timestamp::now();
        let mut state = self.state.lock();
        // Removed while it ran: its owner no longer wants it.
        let Some(entry) = state.jobs.get_mut(&id) else {
            return;
        };
        let (job_state, label) = match outcome {
            Ok(Some(clip)) => {
                let size_bytes = clip.len();
                entry.clip = Some(Arc::clone(clip.file()));
                (ExportState::Ready { size_bytes }, "ready")
            }
            Ok(None) => (
                ExportState::Failed {
                    reason: ExportError::NoFootage.to_string(),
                },
                "no_footage",
            ),
            Err(e) => {
                error!(export_id = %id, error = %e, "export job failed");
                (
                    ExportState::Failed {
                        reason: "reading the footage failed".into(),
                    },
                    "failed",
                )
            }
        };
        counter!("falcon_export_jobs_total", "outcome" => label).increment(1);
        entry.job.state = job_state;
        entry.job.finished_at = Some(now);
        entry.job.expires_at = now.checked_add(self.limits.ttl).ok();
    }

    fn pruned(&self) -> parking_lot::MutexGuard<'_, State> {
        let mut state = self.state.lock();
        state.prune(Timestamp::now(), self.limits.retained);
        state
    }
}

#[async_trait::async_trait]
impl ClipExporter for ExportQueue {
    async fn clip(&self, range: ClipRange) -> Result<Arc<dyn ClipBody>, ExportError> {
        let never = AtomicBool::new(false);
        match self.exporter.scan(range, &|_, _| {}, &never).await {
            Ok(Some(clip)) => Ok(Arc::new(clip)),
            Ok(None) => Err(ExportError::NoFootage),
            Err(e) => Err(ExportError::Failed(PortError::new(e))),
        }
    }

    fn submit(&self, owner: String, range: ClipRange) -> Result<ExportJob, ExportError> {
        let mut state = self.pruned();
        if state.waiting.len() >= self.limits.waiting {
            counter!("falcon_export_jobs_total", "outcome" => "refused").increment(1);
            return Err(ExportError::QueueFull);
        }
        let job = ExportJob {
            id: ExportId::new(),
            owner,
            range,
            state: ExportState::Queued,
            created_at: Timestamp::now(),
            finished_at: None,
            expires_at: None,
        };
        state.jobs.insert(
            job.id,
            Entry {
                job: job.clone(),
                clip: None,
                cancelled: Arc::new(AtomicBool::new(false)),
            },
        );
        state.waiting.push_back(job.id);
        drop(state);
        self.wake.notify_one();
        Ok(job)
    }

    fn job(&self, id: ExportId) -> Option<ExportJob> {
        self.pruned().jobs.get(&id).map(|e| e.job.clone())
    }

    fn jobs(&self) -> Vec<ExportJob> {
        self.pruned().jobs.values().map(|e| e.job.clone()).collect()
    }

    fn download(&self, id: ExportId) -> Option<Arc<dyn ClipBody>> {
        let file = self.pruned().jobs.get(&id)?.clip.clone()?;
        Some(Arc::new(Clip::open(file)))
    }

    fn remove(&self, id: ExportId) -> Option<ExportJob> {
        let mut state = self.pruned();
        let entry = state.jobs.remove(&id)?;
        state.waiting.retain(|w| *w != id);
        entry.cancelled.store(true, Ordering::Relaxed);
        if entry.job.finished_at.is_none() {
            counter!("falcon_export_jobs_total", "outcome" => "cancelled").increment(1);
        }
        Some(entry.job)
    }
}
