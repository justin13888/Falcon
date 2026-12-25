//! Camera leases (migration 0030, adr/0075): which of the servers sharing a
//! PostgreSQL database records each camera.
//!
//! Every instant here is the database's own, in milliseconds since the Unix
//! epoch, so servers whose clocks disagree still agree on who holds what. A
//! server that wants to know how long its lease lasts counts from the moment
//! before it asked, which is never later than the database did.

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use falcon_core::{CameraId, ReplicaId};
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Inner, Pool, on_pool};
use crate::row::DbRow;
use crate::signals::Signal;

/// Run `$body` with `$p` bound to the pool, and `now!()` naming, as a
/// string literal, the expression by which that backend reads its clock.
///
/// PostgreSQL's is `clock_timestamp()`, not `now()`: a statement that waited
/// for a row judges it by the time it got it, not by when it began.
///
/// `for_update!()` is likewise the clause that locks the rows a `SELECT`
/// returns, in the order it returns them. SQLite has none and needs none:
/// it has one writer at a time.
macro_rules! on_clock {
    ($pool:expr, |$p:ident| $body:expr) => {
        match $pool.inner() {
            $crate::pool::Inner::Sqlite($p) => {
                #[allow(unused_macros, reason = "not every body reads the clock")]
                macro_rules! now {
                    () => {
                        "CAST(unixepoch('subsec') * 1000 AS INTEGER)"
                    };
                }
                #[allow(unused_macros, reason = "not every body locks rows")]
                macro_rules! for_update {
                    () => {
                        ""
                    };
                }
                $body
            }
            $crate::pool::Inner::Postgres($p) => {
                #[allow(unused_macros, reason = "not every body reads the clock")]
                macro_rules! now {
                    () => {
                        "CAST(EXTRACT(EPOCH FROM clock_timestamp()) * 1000 AS BIGINT)"
                    };
                }
                #[allow(unused_macros, reason = "not every body locks rows")]
                macro_rules! for_update {
                    () => {
                        " FOR UPDATE"
                    };
                }
                $body
            }
        }
    };
}
pub(crate) use on_clock;

/// How long a server's row outlives its last heartbeat. Long gone is long
/// gone: the row only has to outlive every reader that may still look.
const FORGET_REPLICA_MS: i64 = 3_600_000;

/// Who shares the database, as one replica sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterView {
    /// Cameras stored.
    pub cameras: u32,
    /// Replicas running, this one included once it has beaten.
    pub replicas: u32,
    /// The running replica that does what only one of them should: the one
    /// whose id sorts first.
    pub leader: Option<ReplicaId>,
    /// Cameras no replica holds.
    pub unowned: u32,
    /// How soon the first lease another replica holds ends, unless renewed.
    pub next_expiry: Option<Duration>,
    /// The cameras other replicas hold, and where each such replica says it
    /// is reached.
    pub elsewhere: HashMap<CameraId, Option<String>>,
}

/// Leases on cameras. No two replicas ever hold one camera's at once: every
/// method that takes or extends one does so in a statement that locks its
/// row and judges it by the database's clock.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait CameraLeaseRepo: Send + Sync + 'static {
    /// Say `replica` is running and reached at `address`, and extend every
    /// lease it still holds to `ttl` from now. Returns the cameras it holds:
    /// one missing was lost, and is not `replica`'s to record any more.
    async fn heartbeat(
        &self,
        replica: ReplicaId,
        address: Option<String>,
        ttl: Duration,
    ) -> Result<Vec<CameraId>, DbError>;

    /// Take up to `limit` cameras nobody holds, for `ttl`. Returns the ones
    /// taken; none may also mean another replica was quicker.
    async fn acquire(
        &self,
        replica: ReplicaId,
        ttl: Duration,
        limit: u32,
    ) -> Result<Vec<CameraId>, DbError>;

    /// Take one camera for `ttl`, unless another replica holds it. Returns
    /// whether `replica` holds it now.
    async fn claim(
        &self,
        replica: ReplicaId,
        ttl: Duration,
        camera_id: CameraId,
    ) -> Result<bool, DbError>;

    /// Give a camera up, and tell the other replicas. One `replica` does not
    /// hold is left alone.
    async fn release(&self, replica: ReplicaId, camera_id: CameraId) -> Result<(), DbError>;

    /// Give every camera up and be gone, and tell the other replicas.
    async fn leave(&self, replica: ReplicaId) -> Result<(), DbError>;

    /// The cluster as `replica` sees it.
    async fn view(&self, replica: ReplicaId) -> Result<ClusterView, DbError>;

    /// Tell the other replicas that a stored camera changed.
    async fn announce_cameras(&self) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxCameraLeaseRepo {
    pool: Pool,
}

impl SqlxCameraLeaseRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    async fn signal(&self, signal: Signal) -> Result<(), DbError> {
        // On SQLite there is nobody else to tell.
        if let Inner::Postgres(p) = self.pool.inner() {
            sqlx::query(NOTIFY_SQL)
                .bind(signal.channel())
                .execute(p)
                .await?;
        }
        Ok(())
    }
}

/// Queue a signal; within a transaction, PostgreSQL sends it on commit.
pub(crate) const NOTIFY_SQL: &str = "SELECT pg_notify($1, '')";

fn millis(ttl: Duration) -> i64 {
    i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX)
}

fn invalid(entity: &'static str, what: &str, raw: &str) -> DbError {
    DbError::InvalidRow {
        entity,
        source: format!("invalid {what} {raw:?}").into(),
    }
}

fn camera(raw: &str) -> Result<CameraId, DbError> {
    Uuid::parse_str(raw)
        .map(CameraId::from_uuid)
        .map_err(|_| invalid("camera_lease", "camera_id", raw))
}

fn cameras(raw: Vec<String>) -> Result<Vec<CameraId>, DbError> {
    raw.iter().map(|id| camera(id)).collect()
}

/// A count or a span the database computed; never negative.
fn unsigned<T: TryFrom<i64> + Default>(raw: i64) -> T {
    T::try_from(raw.max(0)).unwrap_or_default()
}

#[async_trait]
impl CameraLeaseRepo for SqlxCameraLeaseRepo {
    #[instrument(skip(self), fields(replica = %replica))]
    async fn heartbeat(
        &self,
        replica: ReplicaId,
        address: Option<String>,
        ttl: Duration,
    ) -> Result<Vec<CameraId>, DbError> {
        let id = replica.to_string();
        let held: Vec<String> = on_clock!(self.pool, |p| {
            let mut tx = p.begin().await?;
            // The presence first: it then ends no later than the leases, so
            // whoever sees a lease end also counts its holder as gone.
            sqlx::query(concat!(
                "INSERT INTO replicas (id, address, expires_at) VALUES ($1, $2, $3 + ",
                now!(),
                ") ON CONFLICT (id) DO UPDATE SET address = excluded.address, \
                   expires_at = excluded.expires_at"
            ))
            .bind(&id)
            .bind(&address)
            .bind(millis(ttl))
            .execute(&mut *tx)
            .await?;
            sqlx::query(concat!(
                "DELETE FROM replicas WHERE expires_at < ",
                now!(),
                " - $1"
            ))
            .bind(FORGET_REPLICA_MS)
            .execute(&mut *tx)
            .await?;
            // Locked in id order, as `acquire` does, so neither ever waits
            // for the other while holding what it wants. An UPDATE alone
            // locks rows in whatever order it finds them. `locked` counts
            // them, so it reads the clock once every lock is held: a lease
            // that ended during the wait is lost, whichever row the UPDATE
            // comes to first.
            let held = sqlx::query_scalar(concat!(
                "WITH mine AS MATERIALIZED (
                     SELECT camera_id FROM camera_leases
                     WHERE holder = $2 AND expires_at > ",
                now!(),
                " ORDER BY camera_id",
                for_update!(),
                "), locked AS MATERIALIZED (
                     SELECT COUNT(*) AS leases, ",
                now!(),
                " AS at FROM mine
                 )
                 UPDATE camera_leases SET expires_at = $1 + ",
                now!(),
                " WHERE camera_id IN (SELECT camera_id FROM mine)
                 AND holder = $2 AND expires_at > (SELECT at FROM locked)
                 RETURNING camera_id"
            ))
            .bind(millis(ttl))
            .bind(&id)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            held
        });
        cameras(held)
    }

    #[instrument(skip(self), fields(replica = %replica))]
    async fn acquire(
        &self,
        replica: ReplicaId,
        ttl: Duration,
        limit: u32,
    ) -> Result<Vec<CameraId>, DbError> {
        // The conflict clause judges the row again once it holds its lock,
        // so of two replicas that both saw it end, one takes it. In id
        // order, so two of them never wait for each other.
        let taken: Vec<String> = on_clock!(self.pool, |p| sqlx::query_scalar(concat!(
            "INSERT INTO camera_leases (camera_id, holder, expires_at)
             SELECT c.id, $1, $2 + ",
            now!(),
            " FROM cameras c LEFT JOIN camera_leases l ON l.camera_id = c.id
             WHERE l.camera_id IS NULL OR l.expires_at <= ",
            now!(),
            " ORDER BY c.id LIMIT $3
             ON CONFLICT (camera_id) DO UPDATE
             SET holder = excluded.holder, expires_at = excluded.expires_at
             WHERE camera_leases.expires_at <= ",
            now!(),
            " RETURNING camera_id"
        ))
        .bind(replica.to_string())
        .bind(millis(ttl))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?);
        cameras(taken)
    }

    #[instrument(skip(self), fields(replica = %replica, camera_id = %camera_id))]
    async fn claim(
        &self,
        replica: ReplicaId,
        ttl: Duration,
        camera_id: CameraId,
    ) -> Result<bool, DbError> {
        // From the camera's row, so one that is not stored is not claimed.
        let taken: Option<String> = on_clock!(self.pool, |p| sqlx::query_scalar(concat!(
            "INSERT INTO camera_leases (camera_id, holder, expires_at)
             SELECT c.id, $1, $2 + ",
            now!(),
            " FROM cameras c WHERE c.id = $3
             ON CONFLICT (camera_id) DO UPDATE
             SET holder = excluded.holder, expires_at = excluded.expires_at
             WHERE camera_leases.holder = excluded.holder OR camera_leases.expires_at <= ",
            now!(),
            " RETURNING camera_id"
        ))
        .bind(replica.to_string())
        .bind(millis(ttl))
        .bind(camera_id.to_string())
        .fetch_optional(p)
        .await?);
        Ok(taken.is_some())
    }

    #[instrument(skip(self), fields(replica = %replica, camera_id = %camera_id))]
    async fn release(&self, replica: ReplicaId, camera_id: CameraId) -> Result<(), DbError> {
        on_pool!(self.pool, |p| {
            sqlx::query("DELETE FROM camera_leases WHERE camera_id = $1 AND holder = $2")
                .bind(camera_id.to_string())
                .bind(replica.to_string())
                .execute(p)
                .await?
                .rows_affected()
        });
        self.signal(Signal::Leases).await
    }

    #[instrument(skip(self), fields(replica = %replica))]
    async fn leave(&self, replica: ReplicaId) -> Result<(), DbError> {
        let id = replica.to_string();
        on_clock!(self.pool, |p| {
            let mut tx = p.begin().await?;
            for gone in [
                // In id order, as in `heartbeat`.
                concat!(
                    "WITH mine AS MATERIALIZED (
                         SELECT camera_id FROM camera_leases WHERE holder = $1
                         ORDER BY camera_id",
                    for_update!(),
                    ")
                     DELETE FROM camera_leases
                     WHERE camera_id IN (SELECT camera_id FROM mine) AND holder = $1"
                ),
                "DELETE FROM replicas WHERE id = $1",
            ] {
                sqlx::query(gone).bind(&id).execute(&mut *tx).await?;
            }
            tx.commit().await?;
        });
        self.signal(Signal::Leases).await
    }

    #[instrument(skip(self), fields(replica = %replica))]
    async fn view(&self, replica: ReplicaId) -> Result<ClusterView, DbError> {
        let id = replica.to_string();
        on_clock!(self.pool, |p| {
            let row = sqlx::query(concat!(
                "SELECT (SELECT COUNT(*) FROM cameras) AS cameras,
                        (SELECT COUNT(*) FROM replicas WHERE expires_at > ",
                now!(),
                ") AS replicas,
                        (SELECT MIN(id) FROM replicas WHERE expires_at > ",
                now!(),
                ") AS leader,
                        (SELECT COUNT(*) FROM cameras c WHERE NOT EXISTS
                            (SELECT 1 FROM camera_leases l
                             WHERE l.camera_id = c.id AND l.expires_at > ",
                now!(),
                ")) AS unowned,
                        (SELECT MIN(expires_at) FROM camera_leases
                         WHERE holder <> $1 AND expires_at > ",
                now!(),
                ") - ",
                now!(),
                " AS next_expiry"
            ))
            .bind(&id)
            .fetch_one(p)
            .await?;
            let leader: Option<String> = row.column("leader")?;
            let next_expiry: Option<i64> = row.column("next_expiry")?;
            let held = sqlx::query(concat!(
                "SELECT l.camera_id AS camera_id, r.address AS address
                 FROM camera_leases l LEFT JOIN replicas r ON r.id = l.holder
                 WHERE l.holder <> $1 AND l.expires_at > ",
                now!()
            ))
            .bind(&id)
            .fetch_all(p)
            .await?;
            let mut elsewhere = HashMap::with_capacity(held.len());
            for row in &held {
                let raw: String = row.column("camera_id")?;
                elsewhere.insert(camera(&raw)?, row.column("address")?);
            }
            Ok(ClusterView {
                cameras: unsigned(row.column("cameras")?),
                replicas: unsigned(row.column("replicas")?),
                leader: leader
                    .map(|raw| raw.parse().map_err(|_| invalid("replica", "id", &raw)))
                    .transpose()?,
                unowned: unsigned(row.column("unowned")?),
                next_expiry: next_expiry.map(|ms| Duration::from_millis(unsigned(ms))),
                elsewhere,
            })
        })
    }

    async fn announce_cameras(&self) -> Result<(), DbError> {
        self.signal(Signal::Cameras).await
    }
}

#[cfg(test)]
mod tests;
