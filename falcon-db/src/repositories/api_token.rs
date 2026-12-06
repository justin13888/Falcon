//! Scoped API tokens (adr/0005): long-lived bearer credentials an account
//! mints for an integration, each narrowed to a set of scopes.

use async_trait::async_trait;
use falcon_core::{ApiTokenId, UserId};
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::ApiToken;

/// The `api_tokens` columns, in the order `create` binds them. A macro so
/// the query texts stay `&'static str` (sqlx refuses dynamic SQL).
macro_rules! columns {
    () => {
        "id, token_hash, user_id, name, scopes, created_at, expires_at"
    };
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait ApiTokenRepo: Send + Sync + 'static {
    async fn create(&self, token: &ApiToken) -> Result<(), DbError>;
    /// The token whose secret hashes to `token_hash`, expired or not.
    async fn get_by_token_hash(&self, token_hash: &str) -> Result<Option<ApiToken>, DbError>;
    async fn get(&self, id: ApiTokenId) -> Result<Option<ApiToken>, DbError>;
    /// `user`'s tokens, newest first.
    async fn list_for_user(&self, user: UserId) -> Result<Vec<ApiToken>, DbError>;
    /// Revoke one token. A missing row is `NotFound`.
    async fn delete(&self, id: ApiTokenId) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxApiTokenRepo {
    pool: Pool,
}

impl SqlxApiTokenRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl ApiTokenRepo for SqlxApiTokenRepo {
    #[instrument(skip(self, token), fields(token_id = %token.id))]
    async fn create(&self, token: &ApiToken) -> Result<(), DbError> {
        let sql = concat!(
            "INSERT INTO api_tokens (",
            columns!(),
            ") VALUES ($1, $2, $3, $4, $5, $6, $7)"
        );
        on_pool!(self.pool, |p| sqlx::query(sql)
            .bind(token.id.to_string())
            .bind(&token.token_hash)
            .bind(token.user_id.to_string())
            .bind(&token.name)
            .bind(token.scopes.join(" "))
            .bind(SqlTimestamp(token.created_at))
            .bind(token.expires_at.map(SqlTimestamp))
            .execute(p)
            .await
            .map_err(|e| DbError::from_sqlx("api_token", token.id.to_string(), e))?
            .rows_affected());
        Ok(())
    }

    #[instrument(skip_all)]
    async fn get_by_token_hash(&self, token_hash: &str) -> Result<Option<ApiToken>, DbError> {
        let sql = concat!(
            "SELECT ",
            columns!(),
            " FROM api_tokens WHERE token_hash = $1"
        );
        on_pool!(self.pool, |p| sqlx::query(sql)
            .bind(token_hash)
            .fetch_optional(p)
            .await?
            .as_ref()
            .map(row_to_token)
            .transpose())
    }

    #[instrument(skip(self), fields(token_id = %id))]
    async fn get(&self, id: ApiTokenId) -> Result<Option<ApiToken>, DbError> {
        let sql = concat!("SELECT ", columns!(), " FROM api_tokens WHERE id = $1");
        on_pool!(self.pool, |p| sqlx::query(sql)
            .bind(id.to_string())
            .fetch_optional(p)
            .await?
            .as_ref()
            .map(row_to_token)
            .transpose())
    }

    #[instrument(skip(self), fields(user_id = %user))]
    async fn list_for_user(&self, user: UserId) -> Result<Vec<ApiToken>, DbError> {
        let sql = concat!(
            "SELECT ",
            columns!(),
            " FROM api_tokens WHERE user_id = $1 ORDER BY created_at DESC, id DESC"
        );
        on_pool!(self.pool, |p| sqlx::query(sql)
            .bind(user.to_string())
            .fetch_all(p)
            .await?
            .iter()
            .map(row_to_token)
            .collect())
    }

    #[instrument(skip(self), fields(token_id = %id))]
    async fn delete(&self, id: ApiTokenId) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM api_tokens WHERE id = $1"
        )
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "api_token",
                id: id.to_string(),
            });
        }
        Ok(())
    }
}

fn invalid(what: &str, e: impl std::fmt::Display) -> DbError {
    DbError::InvalidRow {
        entity: "api_token",
        source: format!("invalid {what}: {e}").into(),
    }
}

fn row_to_token(row: &impl DbRow) -> Result<ApiToken, DbError> {
    let id: String = row.column("id")?;
    let user: String = row.column("user_id")?;
    let scopes: String = row.column("scopes")?;
    Ok(ApiToken {
        id: ApiTokenId::from_uuid(Uuid::parse_str(&id).map_err(|e| invalid("id", e))?),
        token_hash: row.column("token_hash")?,
        user_id: UserId::from_uuid(Uuid::parse_str(&user).map_err(|e| invalid("user_id", e))?),
        name: row.column("name")?,
        scopes: scopes.split_whitespace().map(str::to_owned).collect(),
        created_at: row.column::<SqlTimestamp>("created_at")?.0,
        expires_at: row
            .column::<Option<SqlTimestamp>>("expires_at")?
            .map(|t| t.0),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use assert_matches::assert_matches;
    use jiff::{SignedDuration, Timestamp};

    use super::*;
    use crate::repositories::user::{SqlxUserRepo, UserRepo, tests::user};
    use crate::testing::contract_tests;

    fn token(user: UserId, hash: &str, scopes: &[&str], created_at: Timestamp) -> ApiToken {
        ApiToken {
            id: ApiTokenId::new(),
            token_hash: hash.into(),
            user_id: user,
            name: format!("token {hash}"),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            created_at,
            expires_at: None,
        }
    }

    contract_tests!(
        create_and_look_up_round_trip,
        list_newest_first_and_delete,
        deleting_the_user_revokes_its_tokens,
    );

    async fn create_and_look_up_round_trip(pool: Pool) {
        let u = user("alice");
        SqlxUserRepo::new(pool.clone()).create(&u).await.unwrap();
        let repo = SqlxApiTokenRepo::new(pool);
        let mut t = token(u.id, "h", &["view", "operate"], Timestamp::now());
        t.expires_at = Some(t.created_at + SignedDuration::from_hours(1));
        repo.create(&t).await.unwrap();
        assert_eq!(repo.get_by_token_hash("h").await.unwrap(), Some(t.clone()));
        assert_eq!(repo.get(t.id).await.unwrap(), Some(t));
        assert_eq!(repo.get_by_token_hash("x").await.unwrap(), None);
        let empty = token(u.id, "e", &[], Timestamp::now());
        repo.create(&empty).await.unwrap();
        assert_eq!(
            repo.get(empty.id).await.unwrap().unwrap().scopes,
            Vec::<String>::new()
        );
    }

    async fn list_newest_first_and_delete(pool: Pool) {
        let u = user("alice");
        SqlxUserRepo::new(pool.clone()).create(&u).await.unwrap();
        let repo = SqlxApiTokenRepo::new(pool);
        let t0 = Timestamp::now();
        let a = token(u.id, "a", &["view"], t0);
        let b = token(u.id, "b", &["view"], t0 + SignedDuration::from_secs(1));
        repo.create(&a).await.unwrap();
        repo.create(&b).await.unwrap();
        let ids: Vec<_> = repo
            .list_for_user(u.id)
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, vec![b.id, a.id]);
        repo.delete(a.id).await.unwrap();
        assert_matches!(repo.delete(a.id).await, Err(DbError::NotFound { .. }));
        assert_eq!(repo.list_for_user(u.id).await.unwrap().len(), 1);
    }

    async fn deleting_the_user_revokes_its_tokens(pool: Pool) {
        let users = SqlxUserRepo::new(pool.clone());
        let u = user("alice");
        users.create(&u).await.unwrap();
        let repo = SqlxApiTokenRepo::new(pool);
        repo.create(&token(u.id, "h", &["view"], Timestamp::now()))
            .await
            .unwrap();
        users.delete(u.id).await.unwrap();
        assert_eq!(repo.get_by_token_hash("h").await.unwrap(), None);
    }
}
