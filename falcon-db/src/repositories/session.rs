//! Server-side login sessions (adr/0005): revocable by deleting the row.

use async_trait::async_trait;
use falcon_core::{SessionId, UserId};
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{Session, SessionTransport};

/// The `sessions` columns, in the order `create` binds them. A macro so the
/// query texts stay `&'static str` (sqlx refuses dynamic SQL).
macro_rules! columns {
    () => {
        "id, token_hash, user_id, transport, created_at, expires_at"
    };
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait SessionRepo: Send + Sync + 'static {
    async fn create(&self, session: &Session) -> Result<(), DbError>;
    /// The session whose secret hashes to `token_hash`, expired or not: the
    /// caller decides expiry against its own clock.
    async fn get_by_token_hash(&self, token_hash: &str) -> Result<Option<Session>, DbError>;
    /// `user`'s sessions, newest first.
    async fn list_for_user(&self, user: UserId) -> Result<Vec<Session>, DbError>;
    /// Delete one session. A missing row is `NotFound`.
    async fn delete(&self, id: SessionId) -> Result<(), DbError>;
    /// Delete every session of `user`: a password change or a disabled
    /// account signs it out everywhere. Returns how many were deleted.
    async fn delete_for_user(&self, user: UserId) -> Result<u64, DbError>;
    /// Delete sessions that expired before `now`. Returns how many.
    async fn delete_expired(&self, now: Timestamp) -> Result<u64, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxSessionRepo {
    pool: Pool,
}

impl SqlxSessionRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl SessionRepo for SqlxSessionRepo {
    #[instrument(skip(self, session), fields(session_id = %session.id))]
    async fn create(&self, session: &Session) -> Result<(), DbError> {
        let sql = concat!(
            "INSERT INTO sessions (",
            columns!(),
            ") VALUES ($1, $2, $3, $4, $5, $6)"
        );
        on_pool!(self.pool, |p| sqlx::query(sql)
            .bind(session.id.to_string())
            .bind(&session.token_hash)
            .bind(session.user_id.to_string())
            .bind(session.transport.as_str())
            .bind(SqlTimestamp(session.created_at))
            .bind(SqlTimestamp(session.expires_at))
            .execute(p)
            .await
            .map_err(|e| DbError::from_sqlx("session", session.id.to_string(), e))?
            .rows_affected());
        Ok(())
    }

    #[instrument(skip_all)]
    async fn get_by_token_hash(&self, token_hash: &str) -> Result<Option<Session>, DbError> {
        let sql = concat!(
            "SELECT ",
            columns!(),
            " FROM sessions WHERE token_hash = $1"
        );
        on_pool!(self.pool, |p| sqlx::query(sql)
            .bind(token_hash)
            .fetch_optional(p)
            .await?
            .as_ref()
            .map(row_to_session)
            .transpose())
    }

    #[instrument(skip(self), fields(user_id = %user))]
    async fn list_for_user(&self, user: UserId) -> Result<Vec<Session>, DbError> {
        let sql = concat!(
            "SELECT ",
            columns!(),
            " FROM sessions WHERE user_id = $1 ORDER BY created_at DESC, id DESC"
        );
        on_pool!(self.pool, |p| sqlx::query(sql)
            .bind(user.to_string())
            .fetch_all(p)
            .await?
            .iter()
            .map(row_to_session)
            .collect())
    }

    #[instrument(skip(self), fields(session_id = %id))]
    async fn delete(&self, id: SessionId) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM sessions WHERE id = $1"
        )
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "session",
                id: id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(user_id = %user))]
    async fn delete_for_user(&self, user: UserId) -> Result<u64, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM sessions WHERE user_id = $1"
        )
        .bind(user.to_string())
        .execute(p)
        .await?
        .rows_affected()))
    }

    #[instrument(skip(self))]
    async fn delete_expired(&self, now: Timestamp) -> Result<u64, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM sessions WHERE expires_at <= $1"
        )
        .bind(SqlTimestamp(now))
        .execute(p)
        .await?
        .rows_affected()))
    }
}

fn invalid(what: &str, e: impl std::fmt::Display) -> DbError {
    DbError::InvalidRow {
        entity: "session",
        source: format!("invalid {what}: {e}").into(),
    }
}

fn row_to_session(row: &impl DbRow) -> Result<Session, DbError> {
    let id: String = row.column("id")?;
    let user: String = row.column("user_id")?;
    let transport: String = row.column("transport")?;
    Ok(Session {
        id: SessionId::from_uuid(Uuid::parse_str(&id).map_err(|e| invalid("id", e))?),
        token_hash: row.column("token_hash")?,
        user_id: UserId::from_uuid(Uuid::parse_str(&user).map_err(|e| invalid("user_id", e))?),
        transport: SessionTransport::parse(&transport)
            .ok_or_else(|| invalid("transport", &transport))?,
        created_at: row.column::<SqlTimestamp>("created_at")?.0,
        expires_at: row.column::<SqlTimestamp>("expires_at")?.0,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use assert_matches::assert_matches;
    use jiff::SignedDuration;

    use super::*;
    use crate::repositories::user::{SqlxUserRepo, UserRepo, tests::user};
    use crate::testing::contract_tests;

    fn session(user: UserId, hash: &str, created_at: Timestamp, ttl_secs: i64) -> Session {
        Session {
            id: SessionId::new(),
            token_hash: hash.into(),
            user_id: user,
            transport: SessionTransport::Cookie,
            created_at,
            expires_at: created_at + SignedDuration::from_secs(ttl_secs),
        }
    }

    contract_tests!(
        create_and_look_up_by_hash,
        list_and_delete_for_user,
        delete_expired_keeps_live_sessions,
        deleting_the_user_deletes_its_sessions,
    );

    async fn create_and_look_up_by_hash(pool: Pool) {
        let u = user("alice");
        SqlxUserRepo::new(pool.clone()).create(&u).await.unwrap();
        let repo = SqlxSessionRepo::new(pool);
        let mut s = session(u.id, "h1", Timestamp::now(), 60);
        s.transport = SessionTransport::Bearer;
        repo.create(&s).await.unwrap();
        assert_eq!(repo.get_by_token_hash("h1").await.unwrap(), Some(s.clone()));
        assert_eq!(repo.get_by_token_hash("h2").await.unwrap(), None);
        repo.delete(s.id).await.unwrap();
        assert_eq!(repo.get_by_token_hash("h1").await.unwrap(), None);
        assert_matches!(repo.delete(s.id).await, Err(DbError::NotFound { .. }));
    }

    async fn list_and_delete_for_user(pool: Pool) {
        let users = SqlxUserRepo::new(pool.clone());
        let (u, v) = (user("alice"), user("bob"));
        users.create(&u).await.unwrap();
        users.create(&v).await.unwrap();
        let repo = SqlxSessionRepo::new(pool);
        let t0 = Timestamp::now();
        let older = session(u.id, "a", t0, 60);
        let newer = session(u.id, "b", t0 + SignedDuration::from_secs(1), 60);
        repo.create(&older).await.unwrap();
        repo.create(&newer).await.unwrap();
        repo.create(&session(v.id, "c", t0, 60)).await.unwrap();
        let ids: Vec<_> = repo
            .list_for_user(u.id)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids, vec![newer.id, older.id]);
        assert_eq!(repo.delete_for_user(u.id).await.unwrap(), 2);
        assert!(repo.list_for_user(u.id).await.unwrap().is_empty());
        assert_eq!(repo.list_for_user(v.id).await.unwrap().len(), 1);
    }

    async fn delete_expired_keeps_live_sessions(pool: Pool) {
        let u = user("alice");
        SqlxUserRepo::new(pool.clone()).create(&u).await.unwrap();
        let repo = SqlxSessionRepo::new(pool);
        let now = Timestamp::now();
        repo.create(&session(
            u.id,
            "old",
            now - SignedDuration::from_secs(120),
            60,
        ))
        .await
        .unwrap();
        repo.create(&session(u.id, "live", now, 60)).await.unwrap();
        assert_eq!(repo.delete_expired(now).await.unwrap(), 1);
        assert!(repo.get_by_token_hash("live").await.unwrap().is_some());
        assert!(repo.get_by_token_hash("old").await.unwrap().is_none());
    }

    async fn deleting_the_user_deletes_its_sessions(pool: Pool) {
        let users = SqlxUserRepo::new(pool.clone());
        let u = user("alice");
        users.create(&u).await.unwrap();
        let repo = SqlxSessionRepo::new(pool);
        repo.create(&session(u.id, "h", Timestamp::now(), 60))
            .await
            .unwrap();
        users.delete(u.id).await.unwrap();
        assert_eq!(repo.get_by_token_hash("h").await.unwrap(), None);
    }
}
