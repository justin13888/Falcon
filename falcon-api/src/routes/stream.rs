//! `GET /api/events/stream`: every domain event as Server-Sent Events,
//! resumable with `Last-Event-ID` (adr/0033).
//!
//! An event's SSE `id` is its journal `seq`. A client that reconnects with
//! the last id it saw receives everything appended after it, replayed from
//! the journal, and then the live tail, with no event twice and none
//! skipped. A connection without a usable id starts at the live tail.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use falcon_core::UserId;
use falcon_db::{DbError, EventJournalRepo, JournalEntry};
use futures::Stream;
use kynos::extract::sse::LastEventId;
use kynos::prelude::*;
use kynos::response::stream::sse::{Event, KeepAlive, Sse};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::auth::CameraAccess;
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Caller, View, principal};
use crate::types::StreamEvent;

/// Journal entries read per replay query.
const REPLAY_PAGE: u32 = 500;

/// Below the idle timeout of the proxies Falcon sits behind (Caddy,
/// Kubernetes ingress), so an idle stream is not reaped.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// How long a client waits before reconnecting, sent once.
const RETRY: Duration = Duration::from_secs(2);

/// Which events to stream.
#[derive(Debug, Default, Schema, QueryParams)]
pub(crate) struct StreamQuery {
    /// Only events about this camera. Events about no camera
    /// (`system_health`) are always sent.
    pub camera_id: Option<Uuid>,
}

/// Where a stream starts: after the `Last-Event-ID` the client sent, when
/// it names a `seq` the journal has minted, else at the live tail.
///
/// The header is the client's to write, so an id never minted (garbage, or
/// one past `latest`) is treated as no id at all rather than trusted.
/// Returns the cursor and whether there is a backlog to replay.
#[must_use]
pub(crate) fn resume_point(last_event_id: Option<&str>, latest: u64) -> (u64, bool) {
    match last_event_id.and_then(|id| id.trim().parse::<u64>().ok()) {
        Some(id) if id <= latest => (id, id < latest),
        _ => (latest, false),
    }
}

/// The stream's state: the replay backlog, then the live feed.
struct Tail {
    journal: Arc<dyn EventJournalRepo>,
    live: broadcast::Receiver<JournalEntry>,
    /// The last `seq` handed on, sent, filtered out, or skipped as
    /// undecodable.
    cursor: u64,
    backlog: VecDeque<JournalEntry>,
    /// The highest `seq` the journal reads have covered, decodable or not;
    /// the cursor reaches it once the backlog read with it is drained.
    scanned: u64,
    /// The journal holds entries after `cursor` the backlog does not.
    fill: bool,
    camera: Option<Uuid>,
    /// The caller's cameras: events about any other are never sent.
    access: CameraAccess,
    /// The caller's account: another user's notifications are never sent.
    /// `None` is the development principal, which has no account and sees
    /// them all.
    user: Option<UserId>,
    advised: bool,
    shutdown: CancellationToken,
}

impl Tail {
    async fn next(&mut self) -> Option<Result<Event<StreamEvent>, DbError>> {
        loop {
            if let Some(entry) = self.backlog.pop_front() {
                if let Some(event) = self.admit(entry) {
                    return Some(Ok(event));
                }
                continue;
            }
            // The backlog is drained, so every row up to `scanned` was
            // handed on or skipped: the rows the journal could not decode
            // are passed over, not read again.
            self.cursor = self.cursor.max(self.scanned);
            if self.fill {
                match self.journal.list_after(self.cursor, REPLAY_PAGE).await {
                    Ok(page) => {
                        // A full page counts undecodable rows too, so a
                        // page of only those is not taken for the end.
                        self.fill = page.rows == REPLAY_PAGE;
                        self.scanned = page.scanned_to;
                        self.backlog.extend(page.entries);
                        continue;
                    }
                    // Ends the stream; the client reconnects with the last
                    // id it saw and the replay resumes from there.
                    Err(e) => return Some(Err(e)),
                }
            }
            // Caught up. Shutdown ends the stream only here: what was
            // already owed (the replay, and entries the feed holds) is
            // delivered first, and the client resumes after the last one.
            let received = tokio::select! {
                biased;
                received = self.live.recv() => received,
                () = self.shutdown.cancelled() => return None,
            };
            match received {
                Ok(entry) if entry.seq <= self.cursor => {}
                // Contiguous: the next entry, straight from the feed.
                Ok(entry) if entry.seq == self.cursor.saturating_add(1) => {
                    self.backlog.push_back(entry);
                }
                // A gap, or the feed overran this reader: the journal has
                // what was missed, in order.
                Ok(_) | Err(RecvError::Lagged(_)) => self.fill = true,
                Err(RecvError::Closed) => return None,
            }
        }
    }

    /// Advance past `entry`, and present it unless the filter drops it.
    fn admit(&mut self, entry: JournalEntry) -> Option<Event<StreamEvent>> {
        if entry.seq <= self.cursor {
            return None;
        }
        self.cursor = entry.seq;
        let event = StreamEvent::from_bus(entry.event)?;
        if let Some(camera) = event.camera_id()
            && (self.camera.is_some_and(|wanted| wanted != camera)
                || !self.access.allows(camera.into()))
        {
            return None;
        }
        if let (Some(owner), Some(user)) = (event.user_id(), self.user)
            && owner != user.as_uuid()
        {
            return None;
        }
        let name = event.name();
        let mut sse = Event::new(event).event(name).id(entry.seq.to_string());
        if !self.advised {
            self.advised = true;
            sse = sse.retry(RETRY);
        }
        Some(sse)
    }
}

/// Streams domain events: detections, sound events, face matches, camera
/// state changes, written segments, system health, review items, and the
/// caller's own alert notifications.
///
/// Reconnect with `Last-Event-ID` set to the last `id` received to resume
/// without loss; the journal keeps 24 hours. The stream ends when the
/// server shuts down, and the client reconnects to whichever instance
/// serves next.
#[kynos::get("/events/stream")]
pub(crate) async fn event_stream(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    LastEventId(resume): LastEventId,
    Query(query): Query<StreamQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event<StreamEvent>, DbError>> + Send + 'static>, ApiError>
{
    // Subscribe before reading the journal's high-water mark: an entry
    // appended in between then arrives on the feed instead of being lost.
    let live = api.feed.subscribe();
    let latest = api.repositories.journal.latest_seq().await?;
    let (cursor, fill) = resume_point(resume.as_deref(), latest);
    let caller = principal(caller.into_inner());
    let events = feed(
        api.repositories.journal.clone(),
        live,
        cursor,
        fill,
        query.camera_id,
        Audience {
            cameras: caller.cameras,
            user: caller.user_id,
        },
        api.shutdown.clone(),
    );
    Ok(Sse::new(events).keep_alive(KeepAlive::new().interval(KEEP_ALIVE)))
}

/// Whose stream it is: the cameras it may see, and the account whose
/// notifications it carries.
struct Audience {
    cameras: CameraAccess,
    user: Option<UserId>,
}

impl From<CameraAccess> for Audience {
    /// Every user's notifications, as the development principal sees them.
    fn from(cameras: CameraAccess) -> Self {
        Self {
            cameras,
            user: None,
        }
    }
}

/// The events after `cursor`: the journal's backlog when `fill`, then the
/// `live` feed, ending at `shutdown` once caught up.
fn feed(
    journal: Arc<dyn EventJournalRepo>,
    live: broadcast::Receiver<JournalEntry>,
    cursor: u64,
    fill: bool,
    camera: Option<Uuid>,
    audience: impl Into<Audience>,
    shutdown: CancellationToken,
) -> impl Stream<Item = Result<Event<StreamEvent>, DbError>> + Send + 'static {
    let audience = audience.into();
    let tail = Tail {
        journal,
        live,
        cursor,
        backlog: VecDeque::new(),
        scanned: cursor,
        fill,
        camera,
        access: audience.cameras,
        user: audience.user,
        advised: false,
        shutdown,
    };
    futures::stream::unfold(tail, |mut tail| async move {
        tail.next().await.map(|item| (item, tail))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use falcon_core::{CameraId, DetectionEvent, EventPayload, HealthStatus, SystemHealthEvent};
    use falcon_db::{JournalPage, Pool, SqlxEventJournalRepo};
    use futures::StreamExt as _;

    use super::*;

    fn health() -> falcon_core::Event {
        falcon_core::Event::new(EventPayload::SystemHealth(SystemHealthEvent {
            component: "storage".into(),
            status: HealthStatus::Up,
            detail: None,
        }))
    }

    fn detection(camera: CameraId) -> falcon_core::Event {
        falcon_core::Event::new(EventPayload::DetectionEvent(DetectionEvent {
            camera_id: camera,
            recording_id: None,
            segment_id: None,
            label: "person".into(),
            confidence: 0.9,
            bbox: [0.0, 0.0, 1.0, 1.0],
            review_item_id: None,
        }))
    }

    async fn journal() -> Arc<dyn EventJournalRepo> {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        Arc::new(SqlxEventJournalRepo::new(pool))
    }

    /// Append to the journal as the writer does, returning the entry.
    async fn append(journal: &dyn EventJournalRepo, event: falcon_core::Event) -> JournalEntry {
        let seq = journal.append(&event).await.unwrap();
        JournalEntry { seq, event }
    }

    async fn ids<S>(stream: S) -> Vec<String>
    where
        S: Stream<Item = Result<Event<StreamEvent>, DbError>>,
    {
        stream.map(|item| item.unwrap().id.unwrap()).collect().await
    }

    /// The live feed is read in order; an entry the feed skipped (a gap)
    /// or that this reader lagged past is recovered from the journal, and
    /// an entry already replayed is not sent twice.
    #[tokio::test]
    async fn gaps_and_lag_are_refilled_from_the_journal_without_duplicates() {
        let journal = journal().await;
        let (tx, live) = broadcast::channel(2);
        let shutdown = CancellationToken::new();
        let one = append(&*journal, health()).await;
        let two = append(&*journal, health()).await;
        let three = append(&*journal, health()).await;
        let four = append(&*journal, health()).await;
        // Replaying from 0 already reads 1..=4; the feed repeats 1 and
        // then skips 2 (a gap), and overruns its capacity of 2 (lag).
        tx.send(one).unwrap();
        tx.send(three).unwrap();
        tx.send(four).unwrap();
        drop(two);
        shutdown.cancel();
        let got = ids(feed(
            journal,
            live,
            0,
            true,
            None,
            CameraAccess::All,
            shutdown,
        ))
        .await;
        assert_eq!(got, ["1", "2", "3", "4"]);
    }

    /// Starting at the live tail, a gap on the feed fetches the missed
    /// entries from the journal before the one that revealed the gap.
    #[tokio::test]
    async fn a_live_gap_is_filled_in_order() {
        let journal = journal().await;
        let (tx, live) = broadcast::channel(8);
        let shutdown = CancellationToken::new();
        append(&*journal, health()).await;
        let _missed = append(&*journal, health()).await;
        let three = append(&*journal, health()).await;
        tx.send(three).unwrap();
        shutdown.cancel();
        let got = ids(feed(
            journal,
            live,
            1,
            false,
            None,
            CameraAccess::All,
            shutdown,
        ))
        .await;
        assert_eq!(got, ["2", "3"]);
    }

    /// The camera filter drops other cameras' events, keeps camera-less
    /// ones, and still advances past what it dropped.
    #[tokio::test]
    async fn the_camera_filter_keeps_camera_less_events() {
        let journal = journal().await;
        let (_tx, live) = broadcast::channel(8);
        let shutdown = CancellationToken::new();
        let (mine, other) = (CameraId::new(), CameraId::new());
        append(&*journal, detection(other)).await;
        append(&*journal, detection(mine)).await;
        append(&*journal, health()).await;
        shutdown.cancel();
        let events: Vec<_> = feed(
            journal,
            live,
            0,
            true,
            Some(mine.as_uuid()),
            CameraAccess::All,
            shutdown,
        )
        .map(Result::unwrap)
        .collect()
        .await;
        let got: Vec<_> = events
            .iter()
            .map(|e| (e.id.as_deref().unwrap(), e.event.as_deref().unwrap()))
            .collect();
        assert_eq!(got, [("2", "detection"), ("3", "system_health")]);
        // Reconnection advice rides on the first event only.
        assert_eq!(events[0].retry, Some(RETRY));
        assert_eq!(events[1].retry, None);
    }

    /// A caller's grants filter the stream even when it asks for no camera,
    /// and camera-less events still reach it.
    #[tokio::test]
    async fn ungranted_cameras_never_stream() {
        let journal = journal().await;
        let (_tx, live) = broadcast::channel(8);
        let shutdown = CancellationToken::new();
        let (mine, other) = (CameraId::new(), CameraId::new());
        append(&*journal, detection(other)).await;
        append(&*journal, detection(mine)).await;
        append(&*journal, health()).await;
        shutdown.cancel();
        let access = CameraAccess::Only([mine].into_iter().collect());
        let got = ids(feed(journal, live, 0, true, None, access, shutdown)).await;
        assert_eq!(got, ["2", "3"]);
    }

    fn alert(user: UserId) -> falcon_core::Event {
        falcon_core::Event::new(EventPayload::AlertNotification(
            falcon_core::AlertNotification {
                id: falcon_core::AlertNotificationId::new(),
                user_id: user,
                rule_id: None,
                trigger: None,
                camera_id: None,
                review_item_id: None,
                fault_key: None,
                title: "Test notification".into(),
                body: String::new(),
                labels: Vec::new(),
                zones: Vec::new(),
                quiet: false,
                test: true,
                created_at: jiff::Timestamp::now(),
            },
        ))
    }

    /// A user's stream carries their own notifications and no one
    /// else's; the development principal, with no account, sees them all.
    #[tokio::test]
    async fn notifications_stream_only_to_their_owner() {
        let journal = journal().await;
        let (me, them) = (UserId::new(), UserId::new());
        append(&*journal, alert(them)).await;
        append(&*journal, alert(me)).await;
        append(&*journal, health()).await;
        for (user, expected) in [
            (Some(me), &["2", "3"][..]),
            (Some(them), &["1", "3"][..]),
            (None, &["1", "2", "3"][..]),
        ] {
            let (_tx, live) = broadcast::channel(8);
            let shutdown = CancellationToken::new();
            shutdown.cancel();
            let audience = Audience {
                cameras: CameraAccess::All,
                user,
            };
            let got = ids(feed(
                journal.clone(),
                live,
                0,
                true,
                None,
                audience,
                shutdown,
            ))
            .await;
            assert_eq!(got, expected, "{user:?}");
        }
    }

    /// A journal whose rows are `None` where the stored payload no longer
    /// decodes, paging the way `SqlxEventJournalRepo` does.
    struct Undecodable(Vec<Option<falcon_core::Event>>);

    #[async_trait::async_trait]
    impl EventJournalRepo for Undecodable {
        async fn append(&self, _: &falcon_core::Event) -> Result<u64, DbError> {
            unreachable!("the stream only reads")
        }

        async fn list_after(&self, after: u64, limit: u32) -> Result<JournalPage, DbError> {
            let mut page = JournalPage {
                scanned_to: after,
                ..JournalPage::default()
            };
            let rows = (1u64..).zip(&self.0).filter(|(seq, _)| *seq > after);
            for (seq, row) in rows.take(limit as usize) {
                page.rows += 1;
                page.scanned_to = seq;
                if let Some(event) = row {
                    page.entries.push(JournalEntry {
                        seq,
                        event: event.clone(),
                    });
                }
            }
            Ok(page)
        }

        async fn latest_seq(&self) -> Result<u64, DbError> {
            Ok(self.0.len() as u64)
        }

        async fn prune_before(&self, _: jiff::Timestamp) -> Result<u64, DbError> {
            unreachable!("the stream only reads")
        }
    }

    /// Rows that no longer decode are passed over: the replay carries on
    /// past them instead of ending, even across more than a full page of
    /// them, and the live feed's next entry is not taken for a gap.
    #[tokio::test]
    async fn undecodable_rows_are_skipped_without_ending_the_replay() {
        let mut rows = vec![Some(health()), None];
        rows.extend((0..REPLAY_PAGE + 10).map(|_| None));
        rows.push(Some(health()));
        let good = rows.len() as u64;
        // The newest row is undecodable too, so the live entry after it is
        // contiguous only if the stream passed over it.
        rows.push(None);
        let next = rows.len() as u64 + 1;
        let (tx, live) = broadcast::channel(8);
        let shutdown = CancellationToken::new();
        tx.send(JournalEntry {
            seq: next,
            event: health(),
        })
        .unwrap();
        shutdown.cancel();
        let journal: Arc<dyn EventJournalRepo> = Arc::new(Undecodable(rows));
        let got = ids(feed(
            journal,
            live,
            0,
            true,
            None,
            CameraAccess::All,
            shutdown,
        ))
        .await;
        assert_eq!(got, ["1".to_owned(), good.to_string(), next.to_string()]);
    }

    #[test]
    fn resume_point_trusts_only_minted_ids() {
        // A minted id resumes after itself, replaying when it is behind.
        assert_eq!(resume_point(Some("3"), 10), (3, true));
        assert_eq!(resume_point(Some(" 7 "), 10), (7, true));
        // The newest id is caught up: nothing to replay.
        assert_eq!(resume_point(Some("10"), 10), (10, false));
        // No id, garbage, or an id never minted: the live tail.
        for unminted in [None, Some(""), Some("seven"), Some("11"), Some("-1")] {
            assert_eq!(resume_point(unminted, 10), (10, false), "{unminted:?}");
        }
        assert_eq!(resume_point(Some("18446744073709551615"), 10), (10, false));
        // Zero is minted-by-definition (before the first event) and
        // replays everything.
        assert_eq!(resume_point(Some("0"), 10), (0, true));
    }
}
