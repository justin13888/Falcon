//! A task that makes something of every thumbnail, newest first, on the
//! server that leads: what [event search](crate::event_search) ranks, and the
//! [descriptions](crate::event_descriptions) of events.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{GracefulShutdown, PortError, StillId, StillRow, StillStore, spawn_supervised};
use falcon_db::{DbError, ThumbnailCursor};
use falcon_storage::Envelope;
use metrics::counter;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::cluster::Cluster;

/// How often new thumbnails are looked for once all others are done.
const POLL: Duration = Duration::from_secs(15);
/// Thumbnails worked on before the newest are looked for again.
const PAGE: u32 = 32;
/// The worker rests this many times as long as it worked, so it uses at most
/// a quarter of one core (adr/0081).
pub(crate) const REST: u32 = 3;
/// How long one that failed waits, doubled at every failure up to the most.
const RETRY_FIRST: Duration = Duration::from_secs(10);
const RETRY_MOST: Duration = Duration::from_secs(60 * 60);

/// What became of one thumbnail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// It is not tried again. The text says what came of it, for the counter.
    Stored(&'static str),
    /// It was deleted meanwhile.
    Gone,
}

/// The thumbnails that failed, and when each is tried again.
#[derive(Default)]
pub(crate) struct Retries(HashMap<StillId, Retry>);

struct Retry {
    wait: Duration,
    due: Instant,
}

impl Retries {
    fn is_due(&self, still: StillId, now: Instant) -> bool {
        self.0.get(&still).is_none_or(|retry| retry.due <= now)
    }

    fn failed(&mut self, still: StillId, now: Instant) {
        let wait = self.0.get(&still).map_or(RETRY_FIRST, |retry| {
            retry.wait.saturating_mul(2).min(RETRY_MOST)
        });
        let due = now + wait;
        self.0.insert(still, Retry { wait, due });
    }

    /// Forget those deleted since: one that is still stored is tried, and
    /// so renewed, soon after it is due.
    fn prune(&mut self, now: Instant) {
        self.0.retain(|_, retry| now < retry.due + RETRY_MOST);
    }
}

/// Something made of every thumbnail, once.
#[async_trait]
pub(crate) trait ThumbnailWork: Send + Sync + Sized + 'static {
    /// Names the task in logs.
    const TASK: &'static str;
    /// Counts thumbnails by `outcome`.
    const COUNTER: &'static str;

    fn stills(&self) -> &dyn StillStore;

    /// Thumbnails nothing was made of yet, newest first, from `after` on.
    async fn list_missing(
        &self,
        after: Option<ThumbnailCursor>,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError>;

    /// Make it of `still`, whose picture is `jpeg`, and store what came of
    /// it. An error is tried again later.
    async fn make(&self, still: &StillRow, jpeg: Bytes) -> Result<Outcome, PortError>;

    /// Work on what is missing, until shutdown, while `cluster` has this
    /// server lead.
    fn spawn_worker(
        self: &Arc<Self>,
        cluster: &Arc<Cluster>,
        shutdown: &GracefulShutdown,
    ) -> JoinHandle<()> {
        let (work, cluster) = (Arc::clone(self), Arc::clone(cluster));
        let cancel = shutdown.child_token();
        spawn_supervised(Self::TASK, shutdown.clone(), move || {
            let (work, cluster, cancel) = (work.clone(), cluster.clone(), cancel.clone());
            async move {
                cancel.run_until_cancelled(work.keep_up(&cluster)).await;
            }
        })
    }

    async fn keep_up(&self, cluster: &Cluster) {
        let mut retries = Retries::default();
        loop {
            // Every server can read the results, and one makes them for all.
            let leads = cluster.share().leads;
            let started = Instant::now();
            let worked = if leads {
                self.work_page(&mut retries).await.unwrap_or_else(|e| {
                    warn!(task = Self::TASK, error = %e, "thumbnails not listed; retrying");
                    0
                })
            } else {
                0
            };
            if worked == 0 {
                // Looking through many finished thumbnails is work too.
                tokio::time::sleep(POLL.max(started.elapsed() * REST)).await;
            }
        }
    }

    /// Work on the newest missing thumbnails that are not waiting to be
    /// retried, one page of them at most. Returns how many were tried.
    async fn work_page(&self, retries: &mut Retries) -> Result<usize, DbError> {
        retries.prune(Instant::now());
        let mut after = None;
        let due = loop {
            let page = self.list_missing(after, PAGE).await?;
            let Some(last) = page.last() else {
                return Ok(0);
            };
            after = Some(last.into());
            let now = Instant::now();
            let due: Vec<StillRow> = page
                .into_iter()
                .filter(|still| retries.is_due(still.id, now))
                .collect();
            if !due.is_empty() {
                break due;
            }
        };
        let (mut stored, mut failed, mut last_error) = (0_u32, 0_u32, None);
        for still in &due {
            let started = Instant::now();
            let outcome = match self.work(still).await {
                Ok(outcome) => {
                    retries.0.remove(&still.id);
                    match outcome {
                        Outcome::Stored(what) => {
                            stored += 1;
                            Some(what)
                        }
                        Outcome::Gone => None,
                    }
                }
                Err(e) => {
                    retries.failed(still.id, Instant::now());
                    failed += 1;
                    last_error = Some(e);
                    Some("failed")
                }
            };
            if let Some(outcome) = outcome {
                counter!(Self::COUNTER, "outcome" => outcome).increment(1);
            }
            tokio::time::sleep(started.elapsed() * REST).await;
        }
        if let Some(e) = last_error {
            warn!(task = Self::TASK, failed, error = %e, "thumbnails failed; they are retried later");
        }
        if stored > 0 {
            info!(task = Self::TASK, stored, "thumbnails worked on");
        }
        Ok(due.len())
    }

    /// Work on one thumbnail.
    async fn work(&self, still: &StillRow) -> Result<Outcome, PortError> {
        let Some(jpeg) = self.stills().open(still).await? else {
            // Its row comes before its object, and goes after it.
            return Err(PortError::new(std::io::Error::other(
                "the thumbnail's picture is not stored",
            )));
        };
        if Envelope::is_sealed(&jpeg) {
            // Stored before encryption was turned off. It can be read again
            // once that is back on, so this is no picture to give up on.
            return Err(PortError::new(std::io::Error::other(
                "the thumbnail is sealed, and storage encryption is off",
            )));
        }
        self.make(still, jpeg).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failure is tried again after 10 s, then ever later up to an hour,
    /// and is forgotten once nothing renews it.
    #[tokio::test(start_paused = true)]
    async fn failures_wait_longer_each_time() {
        let (mut retries, still) = (Retries::default(), StillId::new());
        assert!(retries.is_due(still, Instant::now()));
        for wait in [10, 20, 40, 80, 160, 320, 640, 1280, 2560, 3600, 3600] {
            let now = Instant::now();
            retries.failed(still, now);
            let due = now + Duration::from_secs(wait);
            assert!(!retries.is_due(still, due - Duration::from_millis(1)));
            assert!(retries.is_due(still, due), "not due after {wait} s");
            retries.prune(due);
            assert_eq!(retries.0.len(), 1, "forgotten when due");
        }
        retries.prune(Instant::now() + 2 * RETRY_MOST);
        assert!(retries.0.is_empty());
    }
}
