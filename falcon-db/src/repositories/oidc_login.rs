//! Sign-ins under way at the OIDC issuer (adr/0103, migration 0040), so any
//! server sharing the database finishes one that another started.

use async_trait::async_trait;
use jiff::Timestamp;
use tracing::instrument;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

/// A sign-in the browser was sent to the issuer for (`oidc_logins` row).
#[derive(Clone, PartialEq, Eq)]
pub struct OidcLogin {
    /// Hex SHA-256 of the `state` the browser holds.
    pub state_hash: String,
    /// What the ID token must repeat.
    pub nonce: String,
    /// The PKCE verifier.
    pub code_verifier: String,
    /// The page of the web app to end at.
    pub return_to: String,
    pub expires_at: Timestamp,
}

impl std::fmt::Debug for OidcLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcLogin")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

#[async_trait]
pub trait OidcLoginRepo: Send + Sync + 'static {
    /// Store a sign-in that starts now, and drop those that ended at `now`.
    async fn begin(&self, login: &OidcLogin, now: Timestamp) -> Result<(), DbError>;
    /// Take the sign-in out: only one caller ever gets it. One that ended at
    /// `now` is gone.
    async fn take(&self, state_hash: &str, now: Timestamp) -> Result<Option<OidcLogin>, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxOidcLoginRepo {
    pool: Pool,
}

impl SqlxOidcLoginRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl OidcLoginRepo for SqlxOidcLoginRepo {
    #[instrument(skip_all)]
    async fn begin(&self, login: &OidcLogin, now: Timestamp) -> Result<(), DbError> {
        on_pool!(self.pool, |p| {
            sqlx::query("DELETE FROM oidc_logins WHERE expires_at <= $1")
                .bind(SqlTimestamp(now))
                .execute(p)
                .await?;
            sqlx::query(
                "INSERT INTO oidc_logins
                     (state_hash, nonce, code_verifier, return_to, expires_at)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(&login.state_hash)
            .bind(&login.nonce)
            .bind(&login.code_verifier)
            .bind(&login.return_to)
            .bind(SqlTimestamp(login.expires_at))
            .execute(p)
            .await?;
        });
        Ok(())
    }

    #[instrument(skip_all)]
    async fn take(&self, state_hash: &str, now: Timestamp) -> Result<Option<OidcLogin>, DbError> {
        let login = on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM oidc_logins WHERE state_hash = $1
             RETURNING state_hash, nonce, code_verifier, return_to, expires_at"
        )
        .bind(state_hash)
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_login)
        .transpose())?;
        Ok(login.filter(|login| login.expires_at > now))
    }
}

fn row_to_login(row: &impl DbRow) -> Result<OidcLogin, DbError> {
    Ok(OidcLogin {
        state_hash: row.column("state_hash")?,
        nonce: row.column("nonce")?,
        code_verifier: row.column("code_verifier")?,
        return_to: row.column("return_to")?,
        expires_at: row.column::<SqlTimestamp>("expires_at")?.0,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use futures::future::join_all;
    use jiff::SignedDuration;

    use super::*;
    use crate::testing::contract_tests;

    contract_tests!(
        a_sign_in_is_taken_once_by_any_server,
        an_old_sign_in_is_gone,
    );

    fn login(state: &str, expires_at: Timestamp) -> OidcLogin {
        OidcLogin {
            state_hash: state.into(),
            nonce: "n".into(),
            code_verifier: "v".into(),
            return_to: "/ui/review".into(),
            expires_at,
        }
    }

    async fn a_sign_in_is_taken_once_by_any_server(pool: Pool) {
        let now = Timestamp::now();
        let started = login("s", now + SignedDuration::from_mins(10));
        let repo = SqlxOidcLoginRepo::new(pool.clone());
        repo.begin(&started, now).await.unwrap();
        assert_eq!(repo.take("other", now).await.unwrap(), None);
        let taken = join_all((0..4).map(|_| {
            let server = SqlxOidcLoginRepo::new(pool.clone());
            async move { server.take("s", now).await.unwrap() }
        }))
        .await;
        let taken: Vec<_> = taken.into_iter().flatten().collect();
        assert_eq!(taken, [started]);
    }

    async fn an_old_sign_in_is_gone(pool: Pool) {
        let now = Timestamp::now();
        let end = now + SignedDuration::from_mins(10);
        let repo = SqlxOidcLoginRepo::new(pool);
        for state in ["a", "b"] {
            repo.begin(&login(state, end), now).await.unwrap();
        }
        assert_eq!(repo.take("a", end).await.unwrap(), None);
        // Starting another drops it, so it is not there for an earlier clock.
        let later = login("c", end + SignedDuration::from_mins(10));
        repo.begin(&later, end).await.unwrap();
        assert_eq!(repo.take("b", now).await.unwrap(), None);
        assert_eq!(repo.take("c", end).await.unwrap(), Some(later));
    }
}
