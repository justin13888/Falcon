//! The export job queue (adr/0042).
//!
//! One worker scans jobs in submission order; at most
//! [`QueueLimits::waiting`] jobs wait behind it. A finished job is kept,
//! with its laid-out clip when it succeeded, until [`QueueLimits::ttl`]
//! after it finished, and at most [`QueueLimits::retained`] finished jobs
//! are kept at once, the oldest forgotten first. Nothing survives a restart.
//! A job keeps only the layout; each download opens its own reader, so the
//! fragment a download caches is freed when it ends.
//!
//! Inline clips are scanned on the request, at most
//! [`QueueLimits::inline`] at once; one more is refused. The last
//! [`QueueLimits::recent`] inline layouts are kept for
//! [`QueueLimits::recent_ttl`], so a player's Range requests for the same
//! range reuse the first scan.
//!
//! A job holds its footage against deletion from its submission until it
//! finishes, fails or is removed (adr/0064). The hold is a lease in the
//! database that [`ExportQueue::run`] renews, so it lapses by itself when
//! the process dies.
//!
//! Expiry is applied on every call rather than by a timer, so an idle queue
//! costs nothing.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use falcon_core::{
    ClipBody, ClipExporter, ClipRange, ExportError, ExportId, ExportJob, ExportState, PortError,
    Timelapse,
};
use falcon_db::{DbError, HoldRepo};
use jiff::{SignedDuration, Timestamp};
use metrics::counter;
use parking_lot::Mutex;
use tokio::sync::{Notify, Semaphore};
use tracing::{debug, error, warn};

use super::{Clip, ClipFile, Exporter};
use crate::error::LiveError;

/// How long a job's hold on its footage lasts unless renewed.
const HOLD_LEASE: SignedDuration = SignedDuration::from_mins(10);
/// How often the holds of unfinished jobs are renewed: a lease survives two
/// failed renewals.
const HOLD_RENEWAL: std::time::Duration = std::time::Duration::from_secs(180);

/// When a hold taken or renewed now lapses.
fn lease_end() -> Timestamp {
    Timestamp::now()
        .checked_add(HOLD_LEASE)
        .unwrap_or(Timestamp::MAX)
}

/// How many jobs may wait, how many finished jobs are kept, and for how
/// long; how many inline clips may be scanned at once, and how many are
/// reused, for how long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueLimits {
    /// Jobs queued behind the running one; one more is refused.
    pub waiting: usize,
    /// Finished jobs kept; past it the oldest finished is forgotten.
    pub retained: usize,
    /// How long a finished job is kept after it finished.
    pub ttl: SignedDuration,
    /// Inline clips scanned at once; one more is refused.
    pub inline: usize,
    /// Inline layouts kept for reuse; past it the oldest is forgotten.
    pub recent: usize,
    /// How long an inline layout is reused after its scan.
    pub recent_ttl: SignedDuration,
}

impl Default for QueueLimits {
    fn default() -> Self {
        Self {
            waiting: 4,
            retained: 16,
            ttl: SignedDuration::from_hours(1),
            inline: 2,
            recent: 4,
            recent_ttl: SignedDuration::from_mins(10),
        }
    }
}

/// An inline clip's layout, kept for reuse.
#[derive(Debug)]
struct Recent {
    range: ClipRange,
    scanned_at: Timestamp,
    file: Arc<ClipFile>,
}

#[derive(Debug)]
struct Entry {
    job: ExportJob,
    clip: Option<Arc<ClipFile>>,
    cancelled: Arc<AtomicBool>,
}

impl Entry {
    /// Record that the job ended as `state`, to be kept for `ttl`, and
    /// count it under `outcome`.
    fn close(&mut self, state: ExportState, outcome: &'static str, ttl: SignedDuration) {
        let now = Timestamp::now();
        counter!("falcon_export_jobs_total", "outcome" => outcome).increment(1);
        self.job.state = state;
        self.job.finished_at = Some(now);
        self.job.expires_at = now.checked_add(ttl).ok();
    }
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
pub struct ExportQueue {
    exporter: Exporter,
    holds: Arc<dyn HoldRepo>,
    limits: QueueLimits,
    state: Mutex<State>,
    wake: Notify,
    /// One permit per inline scan that may run.
    pub(super) inline: Semaphore,
    /// Inline layouts, most recent last.
    recent: Mutex<VecDeque<Recent>>,
}

impl std::fmt::Debug for ExportQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportQueue")
            .field("exporter", &self.exporter)
            .field("limits", &self.limits)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl ExportQueue {
    #[must_use]
    pub fn new(exporter: Exporter, holds: Arc<dyn HoldRepo>, limits: QueueLimits) -> Arc<Self> {
        Arc::new(Self {
            exporter,
            holds,
            limits,
            state: Mutex::new(State::default()),
            wake: Notify::new(),
            inline: Semaphore::new(limits.inline.min(Semaphore::MAX_PERMITS)),
            recent: Mutex::new(VecDeque::new()),
        })
    }

    /// The kept layout of `range`, unless it expired.
    fn recent(&self, range: ClipRange) -> Option<Arc<ClipFile>> {
        let now = Timestamp::now();
        let ttl = self.limits.recent_ttl;
        let mut recent = self.recent.lock();
        recent.retain(|r| r.scanned_at.checked_add(ttl).is_ok_and(|at| at > now));
        recent
            .iter()
            .find(|r| r.range == range)
            .map(|r| Arc::clone(&r.file))
    }

    /// Keep `file` as `range`'s layout, forgetting the oldest past the
    /// limit.
    fn keep_recent(&self, range: ClipRange, file: &Arc<ClipFile>) {
        let mut recent = self.recent.lock();
        recent.retain(|r| r.range != range);
        recent.push_back(Recent {
            range,
            scanned_at: Timestamp::now(),
            file: Arc::clone(file),
        });
        while recent.len() > self.limits.recent {
            recent.pop_front();
        }
    }

    /// The worker: runs queued jobs one at a time, and renews the holds of
    /// the unfinished ones, until `shutdown` completes, abandoning the job
    /// in progress.
    ///
    /// Run it again if it panics: it first fails the job the panic
    /// interrupted, whose footage would otherwise stay held.
    pub async fn run(self: Arc<Self>, shutdown: impl Future<Output = ()>) {
        let jobs = async {
            self.fail_interrupted().await;
            loop {
                self.run_next().await;
            }
        };
        let renewals = async {
            loop {
                tokio::time::sleep(HOLD_RENEWAL).await;
                self.renew_holds().await;
            }
        };
        tokio::select! {
            () = shutdown => {}
            () = jobs => {}
            () = renewals => {}
        }
    }

    /// Extend the hold of every job still queued or running. A failure is
    /// logged and retried at the next renewal.
    pub(super) async fn renew_holds(&self) {
        let unfinished: Vec<ExportId> = self
            .state
            .lock()
            .jobs
            .iter()
            .filter(|(_, e)| e.job.finished_at.is_none())
            .map(|(id, _)| *id)
            .collect();
        if let Err(e) = self.holds.renew_exports(&unfinished, lease_end()).await {
            warn!(error = %e, "could not renew the holds of running exports");
        }
    }

    /// Release a job's hold on its footage. A failure leaves it to lapse.
    async fn release_hold(&self, id: ExportId) {
        if let Err(e) = self.holds.release_export(id).await {
            warn!(export_id = %id, error = %e, "could not release an export's hold; it will lapse");
        }
    }

    /// Whether no more jobs may wait; counts the refusal.
    fn refuses(&self, state: &State) -> bool {
        let full = state.waiting.len() >= self.limits.waiting;
        if full {
            counter!("falcon_export_jobs_total", "outcome" => "refused").increment(1);
        }
        full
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
        let (range, timelapse, cancelled) = {
            let mut state = self.state.lock();
            let Some(entry) = state.jobs.get_mut(&id) else {
                return;
            };
            entry.job.state = ExportState::Running {
                scanned: 0,
                total: 0,
            };
            (
                entry.job.range,
                entry.job.timelapse,
                Arc::clone(&entry.cancelled),
            )
        };
        debug!(export_id = %id, camera_id = %range.camera_id, "export job started");
        let progress = |scanned: u64, total: u64| {
            if let Some(entry) = self.state.lock().jobs.get_mut(&id) {
                entry.job.state = ExportState::Running { scanned, total };
            }
        };
        let outcome = self
            .exporter
            .scan(range, timelapse, &progress, &cancelled)
            .await;
        self.finish(id, outcome);
        self.release_hold(id).await;
    }

    /// Fail every job an earlier [`Self::run`] left running, and let its
    /// footage go. Not tried again: the scan that ended the worker once may
    /// do so each time.
    async fn fail_interrupted(&self) {
        let interrupted: Vec<ExportId> = self
            .state
            .lock()
            .jobs
            .iter_mut()
            .filter(|(_, e)| matches!(e.job.state, ExportState::Running { .. }))
            .map(|(id, e)| {
                error!(export_id = %id, "export job was interrupted");
                let reason = "the export was interrupted".into();
                e.close(ExportState::Failed { reason }, "failed", self.limits.ttl);
                *id
            })
            .collect();
        for id in interrupted {
            self.release_hold(id).await;
        }
    }

    /// Record how job `id`'s scan ended.
    fn finish(&self, id: ExportId, outcome: Result<Option<Clip>, LiveError>) {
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
            Err(LiveError::StillRecording) => (
                ExportState::Failed {
                    reason: ExportError::StillRecording.to_string(),
                },
                "still_recording",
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
        entry.close(job_state, label, self.limits.ttl);
    }

    /// Queue job `id` and wake the worker; `None` when the queue filled up
    /// while its hold was being taken.
    fn enqueue(
        &self,
        id: ExportId,
        owner: String,
        range: ClipRange,
        timelapse: Option<Timelapse>,
    ) -> Option<ExportJob> {
        let mut state = self.pruned();
        if self.refuses(&state) {
            return None;
        }
        let job = ExportJob {
            id,
            owner,
            range,
            timelapse,
            state: ExportState::Queued,
            created_at: Timestamp::now(),
            finished_at: None,
            expires_at: None,
        };
        state.jobs.insert(
            id,
            Entry {
                job: job.clone(),
                clip: None,
                cancelled: Arc::new(AtomicBool::new(false)),
            },
        );
        state.waiting.push_back(id);
        drop(state);
        self.wake.notify_one();
        Some(job)
    }

    /// Forget job `id`, stopping its scan if it runs.
    fn forget(&self, id: ExportId) -> Option<ExportJob> {
        let mut state = self.pruned();
        let entry = state.jobs.remove(&id)?;
        state.waiting.retain(|w| *w != id);
        entry.cancelled.store(true, Ordering::Relaxed);
        if entry.job.finished_at.is_none() {
            counter!("falcon_export_jobs_total", "outcome" => "cancelled").increment(1);
        }
        Some(entry.job)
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
        if let Some(file) = self.recent(range) {
            counter!("falcon_export_inline_total", "outcome" => "reused").increment(1);
            return Ok(Arc::new(Clip::open(file)));
        }
        let Ok(_permit) = self.inline.try_acquire() else {
            counter!("falcon_export_inline_total", "outcome" => "refused").increment(1);
            return Err(ExportError::Busy);
        };
        let never = AtomicBool::new(false);
        match self.exporter.scan(range, None, &|_, _| {}, &never).await {
            Ok(Some(clip)) => {
                counter!("falcon_export_inline_total", "outcome" => "scanned").increment(1);
                self.keep_recent(range, clip.file());
                Ok(Arc::new(clip))
            }
            Ok(None) => Err(ExportError::NoFootage),
            Err(LiveError::StillRecording) => Err(ExportError::StillRecording),
            Err(e) => Err(ExportError::Failed(PortError::new(e))),
        }
    }

    async fn submit(
        &self,
        owner: String,
        range: ClipRange,
        timelapse: Option<Timelapse>,
    ) -> Result<ExportJob, ExportError> {
        if self.refuses(&self.pruned()) {
            return Err(ExportError::QueueFull);
        }
        // Held before it is queued, so the footage stays from here on.
        let id = ExportId::new();
        self.holds
            .hold_export(id, range, &owner, lease_end())
            .await
            .map_err(|e| match e {
                DbError::NotFound { .. } => ExportError::NoFootage,
                e => ExportError::Failed(PortError::new(e)),
            })?;
        let queued = self.enqueue(id, owner, range, timelapse);
        if queued.is_none() {
            self.release_hold(id).await;
        }
        queued.ok_or(ExportError::QueueFull)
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

    async fn remove(&self, id: ExportId) -> Option<ExportJob> {
        let job = self.forget(id)?;
        if job.finished_at.is_none() {
            self.release_hold(id).await;
        }
        Some(job)
    }
}
