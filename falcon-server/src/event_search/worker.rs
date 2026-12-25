//! The task that embeds every thumbnail the image model has not, newest
//! first, on the server that leads.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use falcon_core::{GracefulShutdown, PortError, StillId, StillRow, spawn_supervised};
use falcon_db::DbError;
use falcon_storage::Envelope;
use falcon_vision::CvError;
use metrics::counter;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{info, warn};

use super::EventSearch;
use crate::cluster::Cluster;

/// How often new thumbnails are looked for once all others are embedded.
const POLL: Duration = Duration::from_secs(15);
/// Thumbnails embedded before the newest are looked for again.
const PAGE: u32 = 32;
/// The worker rests this many times as long as it worked, so it uses at most
/// a quarter of one core (adr/0081).
pub(super) const REST: u32 = 3;
/// How long one that failed waits, doubled at every failure up to the most.
const RETRY_FIRST: Duration = Duration::from_secs(10);
const RETRY_MOST: Duration = Duration::from_secs(60 * 60);

/// What became of one thumbnail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Embedded,
    /// The picture does not decode, and is not tried again.
    Undecodable,
    /// It was deleted meanwhile.
    Gone,
}

/// The thumbnails that failed, and when each is tried again.
#[derive(Default)]
pub(super) struct Retries(HashMap<StillId, Retry>);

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

impl EventSearch {
    /// Embed what has no embedding by this model, until shutdown.
    pub(super) fn spawn_worker(
        self: &Arc<Self>,
        cluster: &Arc<Cluster>,
        shutdown: &GracefulShutdown,
    ) -> JoinHandle<()> {
        let (search, cluster) = (Arc::clone(self), Arc::clone(cluster));
        let cancel = shutdown.child_token();
        spawn_supervised("event-search-embedder", shutdown.clone(), move || {
            let (search, cluster, cancel) = (search.clone(), cluster.clone(), cancel.clone());
            async move {
                cancel.run_until_cancelled(search.keep_up(&cluster)).await;
            }
        })
    }

    async fn keep_up(&self, cluster: &Cluster) {
        let mut retries = Retries::default();
        loop {
            // Every server can search, and one embeds for them all.
            let leads = cluster.share().leads;
            let started = Instant::now();
            let worked = if leads {
                self.embed_page(&mut retries).await.unwrap_or_else(|e| {
                    warn!(error = %e, "thumbnails not read for embedding; retrying");
                    0
                })
            } else {
                0
            };
            if worked == 0 {
                // Looking through many embedded thumbnails is work too.
                tokio::time::sleep(POLL.max(started.elapsed() * REST)).await;
            }
        }
    }

    /// Embed the newest thumbnails that lack an embedding and are not
    /// waiting to be retried, one page of them at most. Returns how many
    /// were tried.
    pub(super) async fn embed_page(&self, retries: &mut Retries) -> Result<usize, DbError> {
        retries.prune(Instant::now());
        let mut after = None;
        let due = loop {
            let page = self
                .embeddings
                .list_missing(self.clip.model_id(), after, PAGE)
                .await?;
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
        let (mut embedded, mut failed, mut last_error) = (0_u32, 0_u32, None);
        for still in &due {
            let started = Instant::now();
            let outcome = match self.embed(still).await {
                Ok(outcome) => {
                    retries.0.remove(&still.id);
                    match outcome {
                        Outcome::Embedded => {
                            embedded += 1;
                            Some("embedded")
                        }
                        Outcome::Undecodable => Some("undecodable"),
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
                counter!("falcon_search_thumbnails_total", "outcome" => outcome).increment(1);
            }
            tokio::time::sleep(started.elapsed() * REST).await;
        }
        if let Some(e) = last_error {
            warn!(failed, error = %e, "thumbnails not embedded; they are retried later");
        }
        if embedded > 0 {
            info!(embedded, "thumbnails embedded for search");
        }
        Ok(due.len())
    }

    /// Embed one thumbnail and store what came of it.
    pub(super) async fn embed(&self, still: &StillRow) -> Result<Outcome, PortError> {
        let Some(jpeg) = self.stills.open(still).await? else {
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
        let (outcome, embedding) = match self.clip.embed_image(jpeg).await {
            Ok(values) => {
                let bytes = self
                    .close(still.id, still.camera_id, &values)
                    .await
                    .map_err(PortError::new)?;
                (Outcome::Embedded, Some(bytes))
            }
            Err(e @ CvError::Image(_)) => {
                warn!(still = %still.id, error = %e,
                    "a thumbnail does not decode, so no search will find it");
                (Outcome::Undecodable, None)
            }
            Err(e) => return Err(PortError::new(e)),
        };
        let stored = self
            .embeddings
            .put(still.id, self.clip.model_id(), embedding)
            .await
            .map_err(PortError::new)?;
        Ok(if stored { outcome } else { Outcome::Gone })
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
