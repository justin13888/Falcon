//! The event journal (adr/0033): the durable, ordered record of every domain
//! event, which the API's event stream replays from after a reconnect.
//!
//! `seq` is assigned by the database at append time, so the journal's order
//! is the order events were appended in, and a client can resume from any
//! `seq` it was handed.

use async_trait::async_trait;
use falcon_core::Event;
use jiff::Timestamp;
use tracing::{instrument, warn};

use crate::error::DbError;
use crate::pool::{Backend, Inner, Pool, on_pool};
use crate::repositories::camera_lease::NOTIFY_SQL;
use crate::signals::Signal;
use crate::time::SqlTimestamp;

/// One journaled event and the position it was appended at.
#[derive(Debug, Clone, PartialEq)]
pub struct JournalEntry {
    /// Strictly increasing, never reused, starting at 1.
    pub seq: u64,
    pub event: Event,
}

/// One page of the journal, as [`EventJournalRepo::list_after`] read it.
///
/// A row whose payload this release cannot decode (one written by a release
/// whose `Event` shape differs) is skipped, not returned: it counts in
/// `rows` and `scanned_to` but is absent from `entries`. Failing the page
/// instead would end every replay that reaches the row, and the client's
/// reconnect would hit it again until it is pruned.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JournalPage {
    /// The decodable entries, oldest first.
    pub entries: Vec<JournalEntry>,
    /// Rows read, decodable or not. A page with fewer rows than the limit
    /// is the journal's end; a full page may have more after it.
    pub rows: u32,
    /// The highest `seq` read, decodable or not, or the `after` the page
    /// was asked for when it read nothing. The next page starts after it.
    pub scanned_to: u64,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait EventJournalRepo: Send + Sync + 'static {
    /// Append `event` and return its `seq`. Appending an event whose id is
    /// already journaled returns the existing `seq` and writes nothing.
    async fn append(&self, event: &Event) -> Result<u64, DbError>;

    /// Up to `limit` rows with `seq > after`, oldest first; rows that no
    /// longer decode are skipped (see [`JournalPage`]).
    async fn list_after(&self, after: u64, limit: u32) -> Result<JournalPage, DbError>;

    /// The journal's high-water mark, 0 when nothing was appended: at least
    /// the newest `seq` ever appended, and below the `seq` of every append
    /// that starts after it returns. A refused duplicate append may raise it
    /// past the newest row; pruning never lowers it.
    async fn latest_seq(&self) -> Result<u64, DbError>;

    /// Delete entries that occurred before `before`; returns how many.
    async fn prune_before(&self, before: Timestamp) -> Result<u64, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxEventJournalRepo {
    pool: Pool,
}

impl SqlxEventJournalRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

const APPEND_SQL: &str = "INSERT INTO event_journal (event_id, occurred_at, payload_json)
     VALUES ($1, $2, $3)
     ON CONFLICT (event_id) DO NOTHING
     RETURNING seq";

/// The PostgreSQL advisory-lock key that serializes journal appends: the
/// ASCII bytes of `fjournal`, so it cannot collide by accident with another
/// lock this database's clients take.
const JOURNAL_APPEND_LOCK: i64 = i64::from_be_bytes(*b"fjournal");

fn invalid(source: String) -> DbError {
    DbError::InvalidRow {
        entity: "event_journal",
        source: source.into(),
    }
}

/// Both backends hand `seq` back as `i64`; it is assigned upward from 1, so
/// a negative one is a corrupt row, not a value to wrap.
fn seq_from_db(raw: i64) -> Result<u64, DbError> {
    u64::try_from(raw).map_err(|_| invalid(format!("negative seq {raw}")))
}

/// The bound side of the same conversion: a `seq` past `i64::MAX` was never
/// minted, so it is clamped rather than wrapped into a negative bound.
fn seq_to_db(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

#[async_trait]
impl EventJournalRepo for SqlxEventJournalRepo {
    #[instrument(skip(self, event), fields(event_id = %event.id))]
    async fn append(&self, event: &Event) -> Result<u64, DbError> {
        let payload = serde_json::to_string(event)
            .map_err(|e| invalid(format!("failed to serialize event: {e}")))?;
        // A refused duplicate still consumes a number on both backends, so
        // `seq` can skip; it never repeats or decreases, which is all a
        // resuming reader relies on.
        let event_id = event.id.to_string();
        let at = SqlTimestamp(event.at);
        let inserted: Option<i64> = match self.pool.inner() {
            // SQLite has one writer at a time, so appends commit in `seq`
            // order by construction.
            Inner::Sqlite(p) => {
                sqlx::query_scalar(APPEND_SQL)
                    .bind(&event_id)
                    .bind(at)
                    .bind(&payload)
                    .fetch_optional(p)
                    .await?
            }
            // PostgreSQL draws identity values outside any lock, so two
            // concurrent appends (two replicas, or two pooled connections)
            // could commit `seq` 6 before 5, and a reader paging `seq > 5`
            // in between would never see 5. Holding a transaction-scoped
            // advisory lock from draw to commit makes commit order `seq`
            // order. The one multi-statement transaction in the crate.
            Inner::Postgres(p) => {
                let mut tx = p.begin().await?;
                sqlx::query("SELECT pg_advisory_xact_lock($1)")
                    .bind(JOURNAL_APPEND_LOCK)
                    .execute(&mut *tx)
                    .await?;
                let inserted = sqlx::query_scalar(APPEND_SQL)
                    .bind(&event_id)
                    .bind(at)
                    .bind(&payload)
                    .fetch_optional(&mut *tx)
                    .await?;
                // Sent when the row is there to read, to every replica's
                // event streams (adr/0075).
                sqlx::query(NOTIFY_SQL)
                    .bind(Signal::Journal.channel())
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                inserted
            }
        };
        let raw = match inserted {
            Some(seq) => seq,
            None => on_pool!(self.pool, |p| sqlx::query_scalar(
                "SELECT seq FROM event_journal WHERE event_id = $1"
            )
            .bind(event.id.to_string())
            .fetch_one(p)
            .await?),
        };
        seq_from_db(raw)
    }

    #[instrument(skip(self))]
    async fn list_after(&self, after: u64, limit: u32) -> Result<JournalPage, DbError> {
        let rows: Vec<(i64, String)> = on_pool!(self.pool, |p| sqlx::query_as(
            "SELECT seq, payload_json FROM event_journal
             WHERE seq > $1 ORDER BY seq ASC LIMIT $2",
        )
        .bind(seq_to_db(after))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?);
        let mut page = JournalPage {
            entries: Vec::with_capacity(rows.len()),
            rows: 0,
            scanned_to: after,
        };
        for (seq, payload) in rows {
            let seq = seq_from_db(seq)?;
            page.rows = page.rows.saturating_add(1);
            page.scanned_to = seq;
            match serde_json::from_str(&payload) {
                Ok(event) => page.entries.push(JournalEntry { seq, event }),
                Err(error) => {
                    warn!(seq, %error, "skipping a journal entry this release cannot decode");
                    metrics::counter!("falcon_db_journal_undecodable_total").increment(1);
                }
            }
        }
        Ok(page)
    }

    async fn latest_seq(&self) -> Result<u64, DbError> {
        // A prune of the newest rows must not lower the high-water mark, so
        // neither backend reads it as `MAX(seq)` alone. SQLite's
        // `sqlite_sequence` keeps AUTOINCREMENT's mark. PostgreSQL's identity
        // sequence would count a value an in-flight or conflicting insert
        // drew and never committed, so it takes the committed maximum and the
        // mark `prune_before` recorded (migrations/postgres/0009).
        let sql = match self.pool.backend() {
            Backend::Sqlite => "SELECT seq FROM sqlite_sequence WHERE name = 'event_journal'",
            Backend::Postgres => {
                "SELECT GREATEST(
                     (SELECT COALESCE(MAX(seq), 0) FROM event_journal),
                     (SELECT pruned_seq FROM event_journal_high_water))"
            }
        };
        let raw: Option<i64> = on_pool!(self.pool, |p| sqlx::query_scalar(sql)
            .fetch_optional(p)
            .await?);
        raw.map_or(Ok(0), seq_from_db)
    }

    #[instrument(skip(self))]
    async fn prune_before(&self, before: Timestamp) -> Result<u64, DbError> {
        let before = SqlTimestamp(before);
        let pruned = match self.pool.inner() {
            Inner::Sqlite(p) => sqlx::query("DELETE FROM event_journal WHERE occurred_at < $1")
                .bind(before)
                .execute(p)
                .await?
                .rows_affected(),
            // One statement, so the delete and the mark `latest_seq` reads
            // commit together: a reader never sees the newest rows gone with
            // the mark not yet raised.
            Inner::Postgres(p) => {
                let count: i64 = sqlx::query_scalar(
                    "WITH pruned AS (
                         DELETE FROM event_journal WHERE occurred_at < $1 RETURNING seq
                     ), mark AS (
                         UPDATE event_journal_high_water
                         SET pruned_seq = GREATEST(
                             pruned_seq, (SELECT COALESCE(MAX(seq), 0) FROM pruned))
                     )
                     SELECT COUNT(*) FROM pruned",
                )
                .bind(before)
                .fetch_one(p)
                .await?;
                u64::try_from(count).unwrap_or(0)
            }
        };
        Ok(pruned)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use falcon_core::{
        CameraId, CameraState, CameraStateChangedEvent, EventId, EventPayload, HealthStatus,
        SystemHealthEvent,
    };
    use jiff::SignedDuration;

    use super::*;
    use crate::testing::contract_tests;

    fn state_event(at: Timestamp) -> Event {
        Event::with_identity(
            EventId::new(),
            at,
            EventPayload::CameraStateChanged(CameraStateChangedEvent {
                camera_id: CameraId::new(),
                state: CameraState::Healthy,
                detail: None,
            }),
        )
    }

    contract_tests!(
        append_assigns_increasing_seqs_and_round_trips_the_event,
        appending_the_same_event_twice_keeps_one_row,
        list_after_honours_the_limit_in_seq_order,
        an_undecodable_row_is_skipped_not_fatal,
        pruning_never_lowers_or_reuses_seq,
        concurrent_appends_get_distinct_seqs_in_order,
    );

    /// Appends racing on several pooled connections, as several replicas
    /// would, each get their own `seq`, and a reader paging from 0 sees all
    /// of them in `seq` order.
    async fn concurrent_appends_get_distinct_seqs_in_order(pool: Pool) {
        let repo = repo(pool);
        let appends: Vec<_> = (0..16)
            .map(|_| {
                let repo = repo.clone();
                tokio::spawn(
                    async move { repo.append(&state_event(Timestamp::now())).await.unwrap() },
                )
            })
            .collect();
        let mut seqs = Vec::new();
        for append in appends {
            seqs.push(append.await.unwrap());
        }
        seqs.sort_unstable();
        seqs.dedup();
        assert_eq!(seqs.len(), 16, "every append got its own seq");
        let listed: Vec<u64> = repo
            .list_after(0, 100)
            .await
            .unwrap()
            .entries
            .iter()
            .map(|e| e.seq)
            .collect();
        assert_eq!(listed, seqs);
    }

    fn repo(pool: Pool) -> SqlxEventJournalRepo {
        SqlxEventJournalRepo::new(pool)
    }

    async fn append_assigns_increasing_seqs_and_round_trips_the_event(pool: Pool) {
        let repo = repo(pool);
        assert_eq!(repo.latest_seq().await.unwrap(), 0);
        let first = state_event(Timestamp::now());
        let second = Event::new(EventPayload::SystemHealth(SystemHealthEvent {
            component: "storage".into(),
            status: HealthStatus::Degraded,
            detail: Some("slow".into()),
        }));
        assert_eq!(repo.append(&first).await.unwrap(), 1);
        assert_eq!(repo.append(&second).await.unwrap(), 2);
        assert_eq!(repo.latest_seq().await.unwrap(), 2);

        let all = repo.list_after(0, 10).await.unwrap().entries;
        assert_eq!(
            all,
            vec![
                JournalEntry {
                    seq: 1,
                    event: first
                },
                JournalEntry {
                    seq: 2,
                    event: second
                },
            ]
        );
        let tail = repo.list_after(1, 10).await.unwrap().entries;
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].seq, 2);
        assert!(repo.list_after(2, 10).await.unwrap().entries.is_empty());
    }

    async fn appending_the_same_event_twice_keeps_one_row(pool: Pool) {
        let repo = repo(pool);
        let event = state_event(Timestamp::now());
        let seq = repo.append(&event).await.unwrap();
        assert_eq!(repo.append(&event).await.unwrap(), seq);
        assert_eq!(repo.list_after(0, 10).await.unwrap().entries.len(), 1);
        // The refused append still consumed a number on both backends
        // (SQLite's AUTOINCREMENT counter, PostgreSQL's identity), so the
        // mark may sit past the one row, but never below it, and the next
        // append lands past the mark: a reader that resumes from it misses
        // nothing.
        let latest = repo.latest_seq().await.unwrap();
        assert!(latest >= seq, "latest {latest} < appended {seq}");
        let next = repo.append(&state_event(Timestamp::now())).await.unwrap();
        assert!(next > latest, "next {next} <= latest {latest}");
        assert_eq!(repo.latest_seq().await.unwrap(), next);
    }

    async fn list_after_honours_the_limit_in_seq_order(pool: Pool) {
        let repo = repo(pool);
        for _ in 0..5 {
            repo.append(&state_event(Timestamp::now())).await.unwrap();
        }
        let page = repo.list_after(1, 2).await.unwrap();
        let seqs: Vec<_> = page.entries.iter().map(|e| e.seq).collect();
        assert_eq!((seqs, page.rows, page.scanned_to), (vec![2, 3], 2, 3));
        // A cursor nobody minted, even one past i64::MAX, is an empty page
        // that read nothing and leaves the cursor where it was.
        let empty = repo.list_after(u64::MAX, 10).await.unwrap();
        assert_eq!(
            (empty.entries.len(), empty.rows, empty.scanned_to),
            (0, 0, u64::MAX)
        );
    }

    /// Journal a row this release cannot decode, as an older or newer
    /// release's `Event` shape would leave behind.
    async fn append_undecodable(repo: &SqlxEventJournalRepo, at: Timestamp) {
        on_pool!(repo.pool, |p| sqlx::query(
            "INSERT INTO event_journal (event_id, occurred_at, payload_json)
             VALUES ($1, $2, $3)",
        )
        .bind(EventId::new().to_string())
        .bind(SqlTimestamp(at))
        .bind(r#"{"id":"not-an-event","payload":{"type":"from_the_future"}}"#)
        .execute(p)
        .await
        .unwrap()
        .rows_affected());
    }

    /// A row that no longer decodes is skipped, not fatal: failing the
    /// page would end every replay that reaches it, and a reconnect with
    /// the same `Last-Event-ID` would hit it again until it is pruned.
    async fn an_undecodable_row_is_skipped_not_fatal(pool: Pool) {
        let repo = repo(pool);
        let now = Timestamp::now();
        let first = state_event(now);
        let third = state_event(now);
        repo.append(&first).await.unwrap();
        append_undecodable(&repo, now).await;
        repo.append(&third).await.unwrap();

        let page = repo.list_after(0, 10).await.unwrap();
        let seqs: Vec<_> = page.entries.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![1, 3]);
        // The skipped row still counts as read, so a reader advances past
        // it and a full page of them is not mistaken for the journal's end.
        assert_eq!((page.rows, page.scanned_to), (3, 3));
        let only_bad = repo.list_after(1, 1).await.unwrap();
        assert!(only_bad.entries.is_empty());
        assert_eq!((only_bad.rows, only_bad.scanned_to), (1, 2));
    }

    /// Pruning removes old rows, and a `seq` is never handed out again even
    /// when the newest rows were the ones pruned — a reused `seq` would make
    /// a reconnecting client skip the event that reused it.
    async fn pruning_never_lowers_or_reuses_seq(pool: Pool) {
        let repo = repo(pool);
        let now = Timestamp::now();
        let old = now - SignedDuration::from_hours(48);
        repo.append(&state_event(old)).await.unwrap();
        repo.append(&state_event(old)).await.unwrap();
        repo.append(&state_event(now)).await.unwrap();

        let cutoff = now - SignedDuration::from_hours(24);
        assert_eq!(repo.prune_before(cutoff).await.unwrap(), 2);
        let left = repo.list_after(0, 10).await.unwrap().entries;
        assert_eq!(left.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![3]);

        assert_eq!(
            repo.prune_before(now + SignedDuration::from_secs(1))
                .await
                .unwrap(),
            1
        );
        assert_eq!(repo.latest_seq().await.unwrap(), 3);
        assert_eq!(repo.append(&state_event(now)).await.unwrap(), 4);
    }
}
