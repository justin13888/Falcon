//! The event journal's writer and its tail.

use std::sync::Arc;

use falcon_api::{JournalFeed, run_journal_writer, tail_journal};
use falcon_core::{EventBus, GracefulShutdown, spawn_supervised};
use falcon_db::Repositories;
use tokio::task::JoinHandle;

use crate::cluster::Cluster;

/// Journal every bus event, supervised, and return the feed the event
/// stream tails (adr/0033). The writer stops when shutdown begins.
pub(in crate::wiring) fn spawn_event_journal(
    event_bus: &Arc<dyn EventBus>,
    repos: &Repositories,
    shutdown: &GracefulShutdown,
) -> (JournalFeed, JoinHandle<()>) {
    let feed = JournalFeed::default();
    let handle = spawn_supervised("event-journal", shutdown.clone(), {
        let (bus, journal, feed) = (event_bus.clone(), repos.journal.clone(), feed.clone());
        let cancel = shutdown.child_token();
        // Subscribed now, so nothing published before the task first runs
        // is missed; a restart subscribes afresh.
        let mut first = Some(bus.subscribe());
        move || {
            run_journal_writer(
                first.take().unwrap_or_else(|| bus.subscribe()),
                journal.clone(),
                feed.clone(),
                cancel.clone(),
            )
        }
    });
    (feed, handle)
}

/// On one of several servers, put the events the others journal on `feed`
/// too, supervised (adr/0075).
pub(in crate::wiring) fn spawn_journal_tail(
    cluster: &Arc<Cluster>,
    feed: &JournalFeed,
    repos: &Repositories,
    shutdown: &GracefulShutdown,
) -> Option<JoinHandle<()>> {
    if !cluster.is_shared() {
        return None;
    }
    let (journal, feed) = (repos.journal.clone(), feed.clone());
    let (wake, seen) = (cluster.journaled(), Arc::default());
    let cancel = shutdown.child_token();
    Some(spawn_supervised(
        "journal-tail",
        shutdown.clone(),
        move || {
            tail_journal(
                journal.clone(),
                feed.clone(),
                wake.clone(),
                Arc::clone(&seen),
                cancel.clone(),
            )
        },
    ))
}
