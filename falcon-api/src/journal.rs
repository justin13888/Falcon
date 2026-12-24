//! The event journal's writer and its live feed (adr/0033).
//!
//! [`run_journal_writer`] is the bus's one durable subscriber: it appends
//! every domain event to the journal, then publishes the appended entry on
//! the [`JournalFeed`]. Appending before publishing is what makes the event
//! stream's replay complete: anything a client could have seen live is
//! already in the database when it reconnects.

use std::sync::Arc;
use std::time::Duration;

use falcon_core::{EventPayload, EventStream};
use falcon_db::{DbError, EventJournalRepo, JournalEntry};
use jiff::{SignedDuration, Timestamp};
use tokio::sync::{Mutex, Notify, broadcast};
use tokio::time::MissedTickBehavior;
use tokio_stream::StreamExt as _;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// How long the journal keeps an event. A client reconnecting after a gap
/// longer than this resumes from the oldest event still kept.
pub const JOURNAL_RETENTION: SignedDuration = SignedDuration::from_hours(24);

/// How often the writer prunes entries older than [`JOURNAL_RETENTION`].
const PRUNE_INTERVAL: Duration = Duration::from_secs(3600);

/// How often the journal is read for other servers' events when no signal
/// says there are any.
const TAIL_INTERVAL: Duration = Duration::from_secs(5);

/// Rows of the journal read at once.
const TAIL_PAGE: u32 = 500;

/// Per-subscriber backlog of the live feed. A stream that falls this far
/// behind reads the gap back from the journal instead.
pub const FEED_CAPACITY: usize = 1024;

/// Journal entries as they are appended, for open event streams.
#[derive(Debug, Clone)]
pub struct JournalFeed {
    sender: broadcast::Sender<JournalEntry>,
}

impl JournalFeed {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (sender, _receiver) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    /// Entries appended from now on.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<JournalEntry> {
        self.sender.subscribe()
    }

    /// Announce an entry already appended to the journal. Nobody listening is
    /// not an error.
    pub fn publish(&self, entry: JournalEntry) {
        let _ = self.sender.send(entry);
    }
}

impl Default for JournalFeed {
    fn default() -> Self {
        Self::new(FEED_CAPACITY)
    }
}

/// Journal every event `events` carries until `cancel` fires, publishing each
/// appended entry on `feed` and pruning entries older than
/// [`JOURNAL_RETENTION`] once an hour.
///
/// Takes a subscription rather than the bus, so the caller subscribes before
/// spawning this and no event published in between is missed.
///
/// The bus's own `Lagged` marker is not journaled: it describes this
/// subscriber, not the system. A lag or a failed append loses those events
/// from the journal, so both are logged and counted
/// (`falcon_event_journal_dropped_total{reason}`).
pub async fn run_journal_writer(
    mut events: EventStream,
    journal: Arc<dyn EventJournalRepo>,
    feed: JournalFeed,
    cancel: CancellationToken,
) {
    let mut prune = tokio::time::interval(PRUNE_INTERVAL);
    info!("event journal writer started");
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            _ = prune.tick() => prune_expired(journal.as_ref()).await,
            next = events.next() => {
                let Some(event) = next else { break };
                if let EventPayload::Lagged { lost } = event.payload {
                    warn!(lost, "event journal writer lagged the bus; events lost");
                    metrics::counter!("falcon_event_journal_dropped_total", "reason" => "lagged")
                        .increment(lost);
                    continue;
                }
                match journal.append(&event).await {
                    Ok(seq) => feed.publish(JournalEntry { seq, event }),
                    Err(e) => {
                        warn!(error = %e, event_id = %event.id, "event journal append failed");
                        metrics::counter!("falcon_event_journal_dropped_total", "reason" => "append_failed")
                            .increment(1);
                    }
                }
            }
        }
    }
    info!("event journal writer stopped");
}

/// Publish on `feed` every event other servers journal, from after `seen`
/// on, until `cancel` fires (adr/0075). `wake` says there may be more; the
/// journal is also read every [`TAIL_INTERVAL`], so a lost wake-up delays an
/// event and loses none.
///
/// This server's own events come by twice, once from
/// [`run_journal_writer`]: an event stream passes over what it has sent.
///
/// # Errors
///
/// The journal could not be read. `seen` tells where to go on from.
pub async fn tail_journal(
    journal: Arc<dyn EventJournalRepo>,
    feed: JournalFeed,
    wake: Arc<Notify>,
    seen: Arc<Mutex<Option<u64>>>,
    cancel: CancellationToken,
) -> Result<(), DbError> {
    let mut seen = seen.lock().await;
    let mut cursor = match *seen {
        Some(cursor) => cursor,
        None => journal.latest_seq().await?,
    };
    *seen = Some(cursor);
    let mut poll = tokio::time::interval(TAIL_INTERVAL);
    poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return Ok(()),
            () = wake.notified() => {}
            _ = poll.tick() => {}
        }
        loop {
            let page = journal.list_after(cursor, TAIL_PAGE).await?;
            for entry in page.entries {
                feed.publish(entry);
            }
            cursor = page.scanned_to;
            *seen = Some(cursor);
            if page.rows < TAIL_PAGE {
                break;
            }
        }
    }
}

async fn prune_expired(journal: &dyn EventJournalRepo) {
    let Ok(cutoff) = Timestamp::now().checked_sub(JOURNAL_RETENTION) else {
        return;
    };
    match journal.prune_before(cutoff).await {
        Ok(0) => {}
        Ok(pruned) => info!(pruned, "pruned expired event journal entries"),
        Err(e) => warn!(error = %e, "event journal prune failed"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::{BroadcastEventBus, Event, EventBus, HealthStatus, SystemHealthEvent};
    use falcon_db::{Pool, SqlxEventJournalRepo};

    use super::*;

    fn health(component: &str) -> Event {
        Event::new(EventPayload::SystemHealth(SystemHealthEvent {
            component: component.into(),
            status: HealthStatus::Up,
            detail: None,
        }))
    }

    /// Issue #46: what another server journals reaches this one's streams,
    /// in order, also after the tail failed and started again.
    #[tokio::test]
    async fn another_servers_events_reach_the_feed() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let journal: Arc<dyn EventJournalRepo> = Arc::new(SqlxEventJournalRepo::new(pool));
        journal.append(&health("before")).await.unwrap();
        let feed = JournalFeed::new(16);
        let mut live = feed.subscribe();
        let wake = Arc::new(Notify::new());
        let seen = Arc::new(Mutex::new(Some(journal.latest_seq().await.unwrap())));
        for round in ["first", "second"] {
            // The first is journaled while nobody tails.
            let missed = health(round);
            journal.append(&missed).await.unwrap();
            let cancel = CancellationToken::new();
            let tail = tokio::spawn(tail_journal(
                journal.clone(),
                feed.clone(),
                wake.clone(),
                seen.clone(),
                cancel.clone(),
            ));
            assert_eq!(live.recv().await.unwrap().event.id, missed.id);
            for _ in 0..2 {
                let event = health(round);
                let seq = journal.append(&event).await.unwrap();
                wake.notify_one();
                let entry = live.recv().await.unwrap();
                assert_eq!((entry.seq, entry.event.id), (seq, event.id));
            }
            cancel.cancel();
            tail.await.unwrap().unwrap();
        }
    }

    /// Each event is appended, then published with the `seq` it was
    /// appended at, so the feed never announces what the journal lacks.
    #[tokio::test]
    async fn appends_then_publishes_in_order() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let journal: Arc<dyn EventJournalRepo> = Arc::new(SqlxEventJournalRepo::new(pool));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
        let feed = JournalFeed::new(16);
        let mut live = feed.subscribe();
        let cancel = CancellationToken::new();
        let writer = tokio::spawn(run_journal_writer(
            bus.subscribe(),
            journal.clone(),
            feed,
            cancel.clone(),
        ));

        let (a, b) = (health("a"), health("b"));
        bus.publish(a.clone());
        bus.publish(Event::new(EventPayload::Lagged { lost: 3 }));
        bus.publish(b.clone());

        let first = live.recv().await.unwrap();
        let second = live.recv().await.unwrap();
        assert_eq!((first.seq, &first.event), (1, &a));
        assert_eq!((second.seq, &second.event), (2, &b));
        let stored = journal.list_after(0, 10).await.unwrap().entries;
        assert_eq!(stored, vec![first, second]);

        cancel.cancel();
        writer.await.unwrap();
    }
}
