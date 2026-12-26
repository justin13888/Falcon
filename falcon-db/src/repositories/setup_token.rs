//! First-run setup tokens (adr/0088, migration 0034): the digest of the one
//! each server logged, so any server sharing the database takes any of them,
//! and the one transaction that turns a token into the first admin.

use async_trait::async_trait;
use falcon_core::ReplicaId;
use jiff::{SignedDuration, Timestamp};
use tracing::instrument;

use super::camera_lease::on_clock;
use super::user::insert_user;
use crate::error::DbError;
use crate::pool::{Inner, Pool, on_pool};
use crate::time::SqlTimestamp;
use crate::types::User;

/// How long the token of a server that is gone is kept when another starts.
/// It bounds what a server that keeps restarting leaves behind.
const KEEP_GONE: SignedDuration = SignedDuration::from_hours(24);

/// What became of an attempt to create the first admin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setup {
    /// The admin exists now, and every setup token is void.
    Done,
    /// An account existed already.
    AccountExists,
    /// No server issued the token, or it is void.
    UnknownToken,
}

/// The tokens are known here only by their digest.
#[async_trait]
pub trait SetupTokenRepo: Send + Sync + 'static {
    /// Store this server's token. A server alone on its database voids
    /// every earlier one, as its restart always did; one of several leaves
    /// the others' in force.
    async fn issue(&self, token_hash: &str) -> Result<(), DbError>;
    /// Whether a server issued the token and setup has not voided it.
    async fn is_issued(&self, token_hash: &str) -> Result<bool, DbError>;
    /// Create `admin` with the token, if there is no account yet, and void
    /// every token: one atomic step, against any other way of creating an
    /// account too. Anything but [`Setup::Done`] changes nothing.
    async fn redeem(&self, token_hash: &str, admin: &User) -> Result<Setup, DbError>;
    /// Void every token.
    async fn clear(&self) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxSetupTokenRepo {
    pool: Pool,
    replica: Option<ReplicaId>,
}

impl SqlxSetupTokenRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self {
            pool,
            replica: None,
        }
    }

    /// Issue tokens as `replica`, one of several servers.
    #[must_use]
    pub fn as_replica(self, replica: Option<ReplicaId>) -> Self {
        Self { replica, ..self }
    }
}

/// Create the admin within `$tx`, which holds off every other account.
/// Writes first: a SQLite transaction that began by reading could not write
/// once another had.
macro_rules! redeem {
    ($tx:ident, $token_hash:expr, $admin:expr) => {{
        let known = sqlx::query("DELETE FROM setup_tokens WHERE token_hash = $1")
            .bind($token_hash)
            .execute(&mut *$tx)
            .await?
            .rows_affected()
            > 0;
        let accounts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&mut *$tx)
            .await?;
        if accounts > 0 || !known {
            $tx.rollback().await?;
            return Ok(if accounts > 0 {
                Setup::AccountExists
            } else {
                Setup::UnknownToken
            });
        }
        insert_user!(&mut *$tx, $admin)?;
        sqlx::query("DELETE FROM setup_tokens")
            .execute(&mut *$tx)
            .await?;
        $tx.commit().await?;
    }};
}

#[async_trait]
impl SetupTokenRepo for SqlxSetupTokenRepo {
    #[instrument(skip_all)]
    async fn issue(&self, token_hash: &str) -> Result<(), DbError> {
        let now = Timestamp::now();
        let old = now.saturating_sub(KEEP_GONE).unwrap_or(now);
        on_clock!(self.pool, |p| {
            let mut tx = p.begin().await?;
            if self.replica.is_some() {
                sqlx::query(concat!(
                    "DELETE FROM setup_tokens WHERE created_at < $1 AND NOT EXISTS
                         (SELECT 1 FROM replicas r
                          WHERE r.id = setup_tokens.replica AND r.expires_at > ",
                    now!(),
                    ")"
                ))
                .bind(SqlTimestamp(old))
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query("DELETE FROM setup_tokens")
                    .execute(&mut *tx)
                    .await?;
            }
            sqlx::query(
                "INSERT INTO setup_tokens (token_hash, replica, created_at) VALUES ($1, $2, $3)",
            )
            .bind(token_hash)
            .bind(self.replica.map(|id| id.to_string()))
            .bind(SqlTimestamp(now))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip_all)]
    async fn is_issued(&self, token_hash: &str) -> Result<bool, DbError> {
        let found: i64 = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT COUNT(*) FROM setup_tokens WHERE token_hash = $1"
        )
        .bind(token_hash)
        .fetch_one(p)
        .await?);
        Ok(found > 0)
    }

    #[instrument(skip_all, fields(user_id = %admin.id))]
    async fn redeem(&self, token_hash: &str, admin: &User) -> Result<Setup, DbError> {
        match self.pool.inner() {
            // One writer at a time.
            Inner::Sqlite(p) => {
                let mut tx = p.begin().await?;
                redeem!(tx, token_hash, admin);
            }
            Inner::Postgres(p) => {
                let mut tx = p.begin().await?;
                // Until the end of the transaction no account is inserted
                // by anybody else, `falcon admin create` and an OIDC
                // sign-in included, and one that was is counted below.
                sqlx::query("LOCK TABLE users IN SHARE ROW EXCLUSIVE MODE")
                    .execute(&mut *tx)
                    .await?;
                redeem!(tx, token_hash, admin);
            }
        }
        Ok(Setup::Done)
    }

    #[instrument(skip_all)]
    async fn clear(&self) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query("DELETE FROM setup_tokens")
            .execute(p)
            .await?
            .rows_affected());
        Ok(())
    }
}

#[cfg(test)]
mod tests;
