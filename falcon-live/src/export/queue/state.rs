//! What the queue remembers between jobs.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use falcon_core::{ClipRange, ExportId, ExportJob, ExportState, SignedManifest};
use jiff::{SignedDuration, Timestamp};
use metrics::counter;

use super::HOLD_LEASE;
use crate::export::ClipFile;

/// When a hold taken or renewed now lapses.
pub(super) fn lease_end() -> Timestamp {
    Timestamp::now()
        .checked_add(HOLD_LEASE)
        .unwrap_or(Timestamp::MAX)
}

/// An inline clip's layout, kept for reuse.
#[derive(Debug)]
pub(super) struct Recent {
    pub(super) range: ClipRange,
    pub(super) scanned_at: Timestamp,
    pub(super) file: Arc<ClipFile>,
}

#[derive(Debug)]
pub(super) struct Entry {
    pub(super) job: ExportJob,
    pub(super) clip: Option<Arc<ClipFile>>,
    pub(super) manifest: Option<SignedManifest>,
    pub(super) cancelled: Arc<AtomicBool>,
}

impl Entry {
    /// Record that the job ended as `state`, to be kept for `ttl`, and
    /// count it under `outcome`.
    pub(super) fn close(&mut self, state: ExportState, outcome: &'static str, ttl: SignedDuration) {
        let now = Timestamp::now();
        counter!("falcon_export_jobs_total", "outcome" => outcome).increment(1);
        self.job.state = state;
        self.job.finished_at = Some(now);
        self.job.expires_at = now.checked_add(ttl).ok();
    }
}

#[derive(Debug, Default)]
pub(super) struct State {
    /// Every known job; ids are UUIDv7, so this is submission order.
    pub(super) jobs: BTreeMap<ExportId, Entry>,
    pub(super) waiting: VecDeque<ExportId>,
}

impl State {
    /// Forget finished jobs past their expiry, then the oldest finished
    /// ones beyond `retained`.
    pub(super) fn prune(&mut self, now: Timestamp, retained: usize) {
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
