//! Accounts (adr/0005): local users with an argon2id password hash, and
//! accounts linked to an OIDC subject.

use async_trait::async_trait;
use falcon_core::UserId;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{OidcLink, Role, User};

/// The `users` columns every query reads, in the order `create` binds them.
/// A macro so the query texts stay `&'static str` (sqlx refuses dynamic SQL).
macro_rules! columns {
    () => {
        "id, username, display_name, password_hash, role, all_cameras, disabled, \
         oidc_issuer, oidc_subject, created_at, updated_at"
    };
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait UserRepo: Send + Sync + 'static {
    /// Insert an account. A taken username, or an OIDC subject already
    /// linked, is `Conflict`.
    async fn create(&self, user: &User) -> Result<(), DbError>;
    async fn get(&self, id: UserId) -> Result<Option<User>, DbError>;
    /// `username` must already be lowercased, as it is stored.
    async fn get_by_username(&self, username: &str) -> Result<Option<User>, DbError>;
    async fn get_by_oidc(&self, issuer: &str, subject: &str) -> Result<Option<User>, DbError>;
    /// Accounts ordered by username.
    async fn list(&self, limit: u32, offset: u32) -> Result<Vec<User>, DbError>;
    /// Rewrite every mutable column of `user.id`'s row. A missing row is
    /// `NotFound`; a taken username is `Conflict`.
    async fn update(&self, user: &User) -> Result<(), DbError>;
    /// Delete an account with its grants, sessions and tokens. A missing
    /// row is `NotFound`.
    async fn delete(&self, id: UserId) -> Result<(), DbError>;
    /// Every account, disabled ones included: zero means first run.
    async fn count(&self) -> Result<u64, DbError>;
    /// Admins that are not disabled: the system must never drop to zero.
    async fn count_active_admins(&self) -> Result<u64, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxUserRepo {
    pool: Pool,
}

impl SqlxUserRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl UserRepo for SqlxUserRepo {
    #[instrument(skip(self, user), fields(user_id = %user.id))]
    async fn create(&self, user: &User) -> Result<(), DbError> {
        let sql = concat!(
            "INSERT INTO users (",
            columns!(),
            ") VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)"
        );
        on_pool!(self.pool, |p| sqlx::query(sql)
            .bind(user.id.to_string())
            .bind(&user.username)
            .bind(user.display_name.as_deref())
            .bind(user.password_hash.as_deref())
            .bind(user.role.as_str())
            .bind(user.all_cameras)
            .bind(user.disabled)
            .bind(user.oidc.as_ref().map(|o| o.issuer.as_str()))
            .bind(user.oidc.as_ref().map(|o| o.subject.as_str()))
            .bind(SqlTimestamp(user.created_at))
            .bind(SqlTimestamp(user.updated_at))
            .execute(p)
            .await
            .map_err(|e| DbError::from_sqlx("user", &user.username, e))?
            .rows_affected());
        Ok(())
    }

    #[instrument(skip(self), fields(user_id = %id))]
    async fn get(&self, id: UserId) -> Result<Option<User>, DbError> {
        let sql = concat!("SELECT ", columns!(), " FROM users WHERE id = $1");
        on_pool!(self.pool, |p| sqlx::query(sql)
            .bind(id.to_string())
            .fetch_optional(p)
            .await?
            .as_ref()
            .map(row_to_user)
            .transpose())
    }

    #[instrument(skip(self))]
    async fn get_by_username(&self, username: &str) -> Result<Option<User>, DbError> {
        let sql = concat!("SELECT ", columns!(), " FROM users WHERE username = $1");
        on_pool!(self.pool, |p| sqlx::query(sql)
            .bind(username)
            .fetch_optional(p)
            .await?
            .as_ref()
            .map(row_to_user)
            .transpose())
    }

    #[instrument(skip(self, subject))]
    async fn get_by_oidc(&self, issuer: &str, subject: &str) -> Result<Option<User>, DbError> {
        let sql = concat!(
            "SELECT ",
            columns!(),
            " FROM users WHERE oidc_issuer = $1 AND oidc_subject = $2"
        );
        on_pool!(self.pool, |p| sqlx::query(sql)
            .bind(issuer)
            .bind(subject)
            .fetch_optional(p)
            .await?
            .as_ref()
            .map(row_to_user)
            .transpose())
    }

    #[instrument(skip(self))]
    async fn list(&self, limit: u32, offset: u32) -> Result<Vec<User>, DbError> {
        let sql = concat!(
            "SELECT ",
            columns!(),
            " FROM users ORDER BY username ASC LIMIT $1 OFFSET $2"
        );
        on_pool!(self.pool, |p| sqlx::query(sql)
            .bind(i64::from(limit))
            .bind(i64::from(offset))
            .fetch_all(p)
            .await?
            .iter()
            .map(row_to_user)
            .collect())
    }

    #[instrument(skip(self, user), fields(user_id = %user.id))]
    async fn update(&self, user: &User) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE users SET username = $1, display_name = $2, password_hash = $3, role = $4,
                    all_cameras = $5, disabled = $6, oidc_issuer = $7, oidc_subject = $8,
                    updated_at = $9
             WHERE id = $10",
        )
        .bind(&user.username)
        .bind(user.display_name.as_deref())
        .bind(user.password_hash.as_deref())
        .bind(user.role.as_str())
        .bind(user.all_cameras)
        .bind(user.disabled)
        .bind(user.oidc.as_ref().map(|o| o.issuer.as_str()))
        .bind(user.oidc.as_ref().map(|o| o.subject.as_str()))
        .bind(SqlTimestamp(user.updated_at))
        .bind(user.id.to_string())
        .execute(p)
        .await
        .map_err(|e| DbError::from_sqlx("user", &user.username, e))?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "user",
                id: user.id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(user_id = %id))]
    async fn delete(&self, id: UserId) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM users WHERE id = $1"
        )
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "user",
                id: id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self))]
    async fn count(&self) -> Result<u64, DbError> {
        let n: i64 = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT COUNT(*) FROM users"
        )
        .fetch_one(p)
        .await?);
        Ok(u64::try_from(n).unwrap_or(0))
    }

    #[instrument(skip(self))]
    async fn count_active_admins(&self) -> Result<u64, DbError> {
        let n: i64 = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT COUNT(*) FROM users WHERE role = 'admin' AND disabled = FALSE"
        )
        .fetch_one(p)
        .await?);
        Ok(u64::try_from(n).unwrap_or(0))
    }
}

fn invalid(what: &str, e: impl std::fmt::Display) -> DbError {
    DbError::InvalidRow {
        entity: "user",
        source: format!("invalid {what}: {e}").into(),
    }
}

fn row_to_user(row: &impl DbRow) -> Result<User, DbError> {
    let id: String = row.column("id")?;
    let role: String = row.column("role")?;
    let issuer: Option<String> = row.column("oidc_issuer")?;
    let subject: Option<String> = row.column("oidc_subject")?;
    let oidc = match (issuer, subject) {
        (Some(issuer), Some(subject)) => Some(OidcLink { issuer, subject }),
        (None, None) => None,
        _ => return Err(invalid("oidc link", "issuer and subject must both be set")),
    };
    Ok(User {
        id: UserId::from_uuid(Uuid::parse_str(&id).map_err(|e| invalid("id", e))?),
        username: row.column("username")?,
        display_name: row.column("display_name")?,
        password_hash: row.column("password_hash")?,
        role: Role::parse(&role).ok_or_else(|| invalid("role", &role))?,
        all_cameras: row.column("all_cameras")?,
        disabled: row.column("disabled")?,
        oidc,
        created_at: row.column::<SqlTimestamp>("created_at")?.0,
        updated_at: row.column::<SqlTimestamp>("updated_at")?.0,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use assert_matches::assert_matches;
    use jiff::Timestamp;

    use super::*;
    use crate::testing::contract_tests;

    /// A local viewer named `username`.
    pub(crate) fn user(username: &str) -> User {
        let now = Timestamp::now();
        User {
            id: UserId::new(),
            username: username.into(),
            display_name: None,
            password_hash: Some("$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA".into()),
            role: Role::Viewer,
            all_cameras: false,
            disabled: false,
            oidc: None,
            created_at: now,
            updated_at: now,
        }
    }

    contract_tests!(
        create_get_and_lookups_round_trip,
        usernames_and_oidc_subjects_are_unique,
        list_orders_by_username_and_paginates,
        update_rewrites_and_missing_is_not_found,
        delete_removes_and_missing_is_not_found,
        counts_track_accounts_and_active_admins,
    );

    async fn create_get_and_lookups_round_trip(pool: Pool) {
        let repo = SqlxUserRepo::new(pool);
        let mut u = user("alice");
        u.display_name = Some("Alice".into());
        u.role = Role::Operator;
        u.all_cameras = true;
        u.oidc = Some(OidcLink {
            issuer: "https://idp.example".into(),
            subject: "sub-1".into(),
        });
        repo.create(&u).await.unwrap();
        assert_eq!(repo.get(u.id).await.unwrap().as_ref(), Some(&u));
        assert_eq!(
            repo.get_by_username("alice").await.unwrap().as_ref(),
            Some(&u)
        );
        assert_eq!(
            repo.get_by_oidc("https://idp.example", "sub-1")
                .await
                .unwrap()
                .as_ref(),
            Some(&u)
        );
        assert_eq!(repo.get_by_username("bob").await.unwrap(), None);
        assert_eq!(repo.get(UserId::new()).await.unwrap(), None);
    }

    async fn usernames_and_oidc_subjects_are_unique(pool: Pool) {
        let repo = SqlxUserRepo::new(pool);
        repo.create(&user("alice")).await.unwrap();
        assert_matches!(
            repo.create(&user("alice")).await,
            Err(DbError::Conflict { entity: "user", .. })
        );
        let link = OidcLink {
            issuer: "https://idp.example".into(),
            subject: "s".into(),
        };
        let mut a = user("a");
        a.oidc = Some(link.clone());
        repo.create(&a).await.unwrap();
        let mut b = user("b");
        b.oidc = Some(link);
        assert_matches!(repo.create(&b).await, Err(DbError::Conflict { .. }));
    }

    async fn list_orders_by_username_and_paginates(pool: Pool) {
        let repo = SqlxUserRepo::new(pool);
        for name in ["carol", "alice", "bob"] {
            repo.create(&user(name)).await.unwrap();
        }
        let names = |v: Vec<User>| v.into_iter().map(|u| u.username).collect::<Vec<_>>();
        assert_eq!(names(repo.list(2, 0).await.unwrap()), ["alice", "bob"]);
        assert_eq!(names(repo.list(2, 2).await.unwrap()), ["carol"]);
    }

    async fn update_rewrites_and_missing_is_not_found(pool: Pool) {
        let repo = SqlxUserRepo::new(pool);
        let mut u = user("alice");
        repo.create(&u).await.unwrap();
        repo.create(&user("bob")).await.unwrap();
        u.role = Role::Admin;
        u.disabled = true;
        u.password_hash = None;
        u.updated_at = Timestamp::now();
        repo.update(&u).await.unwrap();
        assert_eq!(repo.get(u.id).await.unwrap().as_ref(), Some(&u));
        u.username = "bob".into();
        assert_matches!(repo.update(&u).await, Err(DbError::Conflict { .. }));
        assert_matches!(
            repo.update(&user("ghost")).await,
            Err(DbError::NotFound { entity: "user", .. })
        );
    }

    async fn delete_removes_and_missing_is_not_found(pool: Pool) {
        let repo = SqlxUserRepo::new(pool);
        let u = user("alice");
        repo.create(&u).await.unwrap();
        repo.delete(u.id).await.unwrap();
        assert_eq!(repo.get(u.id).await.unwrap(), None);
        assert_matches!(repo.delete(u.id).await, Err(DbError::NotFound { .. }));
    }

    async fn counts_track_accounts_and_active_admins(pool: Pool) {
        let repo = SqlxUserRepo::new(pool);
        assert_eq!(repo.count().await.unwrap(), 0);
        let mut admin = user("root");
        admin.role = Role::Admin;
        repo.create(&admin).await.unwrap();
        let mut off = user("old");
        off.role = Role::Admin;
        off.disabled = true;
        repo.create(&off).await.unwrap();
        repo.create(&user("viewer")).await.unwrap();
        assert_eq!(repo.count().await.unwrap(), 3);
        assert_eq!(repo.count_active_admins().await.unwrap(), 1);
    }
}
