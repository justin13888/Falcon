//! Accounts (adr/0005): local users with an argon2id password hash, and
//! accounts linked to an OIDC subject.

mod changes;
mod rows;

use async_trait::async_trait;
use falcon_core::UserId;
use jiff::Timestamp;
use tracing::instrument;

use crate::error::DbError;
use crate::pool::{Inner, Pool, on_pool};
use crate::time::SqlTimestamp;
use crate::types::{Role, User};

pub use changes::{AdminGuarded, UserChanges};
use rows::{not_found, row_to_user};

/// The `users` columns every query reads, in the order `create` binds them.
/// A macro so the query texts stay `&'static str` (sqlx refuses dynamic SQL).
macro_rules! columns {
    () => {
        "id, username, display_name, password_hash, role, all_cameras, disabled, \
         oidc_issuer, oidc_subject, created_at, updated_at"
    };
}

/// Insert `$user` through `$executor`, of either backend: the result, with a
/// taken name as `Conflict`.
macro_rules! insert_user {
    ($executor:expr, $user:expr) => {
        sqlx::query($crate::repositories::user::INSERT)
            .bind($user.id.to_string())
            .bind(&$user.username)
            .bind($user.display_name.as_deref())
            .bind($user.password_hash.as_deref())
            .bind($user.role.as_str())
            .bind($user.all_cameras)
            .bind($user.disabled)
            .bind($user.oidc.as_ref().map(|o| o.issuer.as_str()))
            .bind($user.oidc.as_ref().map(|o| o.subject.as_str()))
            .bind($crate::time::SqlTimestamp($user.created_at))
            .bind($crate::time::SqlTimestamp($user.updated_at))
            .execute($executor)
            .await
            .map_err(|e| $crate::error::DbError::from_sqlx("user", &$user.username, e))
    };
}
pub(super) use insert_user;

/// What [`insert_user!`] runs.
pub(super) const INSERT: &str = concat!(
    "INSERT INTO users (",
    columns!(),
    ") VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)"
);

/// The `SET` list of a column-scoped update and the parameters it binds:
/// `$1` whether to set `display_name`, `$2` its value, `$3` to `$6` the
/// new `password_hash`, `role`, `all_cameras` and `disabled` or NULL to
/// keep them, `$7` `updated_at`, `$8` the id.
macro_rules! update_changes {
    () => {
        "UPDATE users SET display_name = CASE WHEN $1 THEN $2 ELSE display_name END,
                password_hash = COALESCE($3, password_hash), role = COALESCE($4, role),
                all_cameras = COALESCE($5, all_cameras), disabled = COALESCE($6, disabled),
                updated_at = $7
         WHERE id = $8"
    };
}

/// `$sql` (an [`update_changes!`] statement) with `changes` bound.
macro_rules! bind_changes {
    ($sql:expr, $id:expr, $changes:expr, $updated_at:expr) => {
        sqlx::query($sql)
            .bind($changes.display_name.is_some())
            .bind($changes.display_name.as_ref().and_then(|n| n.as_deref()))
            .bind($changes.password_hash.as_deref())
            .bind($changes.role.map(Role::as_str))
            .bind($changes.all_cameras)
            .bind($changes.disabled)
            .bind(SqlTimestamp($updated_at))
            .bind($id.to_string())
    };
}

/// `pg_advisory_xact_lock` key that serializes writes which must keep an
/// active admin: "fadmins" as a big-endian integer.
const LAST_ADMIN_LOCK: i64 = i64::from_be_bytes(*b"\0fadmins");

/// The condition a guarded write adds to `WHERE id = <id>`: the row is not
/// an active admin now, or stays one (`keeps`), or another active admin
/// exists. `$id` and `$keeps` are the placeholders the caller binds.
macro_rules! keeps_an_admin {
    ($id:literal, $keeps:literal) => {
        concat!(
            " AND (",
            $keeps,
            " OR NOT (role = 'admin' AND disabled = FALSE)",
            " OR EXISTS (SELECT 1 FROM users other WHERE other.role = 'admin'",
            " AND other.disabled = FALSE AND other.id <> ",
            $id,
            "))"
        )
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
    /// Write only the columns `changes` sets, and `updated_at`, in one
    /// statement, and return the row as written. A missing row is
    /// `NotFound`.
    async fn update(
        &self,
        id: UserId,
        changes: &UserChanges,
        updated_at: Timestamp,
    ) -> Result<User, DbError>;
    /// Delete an account with its grants, sessions and tokens. A missing
    /// row is `NotFound`.
    async fn delete(&self, id: UserId) -> Result<(), DbError>;
    /// Every account, disabled ones included: zero means first run.
    async fn count(&self) -> Result<u64, DbError>;
    /// Admins that are not disabled: the system must never drop to zero.
    async fn count_active_admins(&self) -> Result<u64, DbError>;
    /// [`Self::update`], unless the row is the only active admin and the
    /// changes applied to its stored role and state would leave it none.
    /// The check and the write are one atomic step, so concurrent guarded
    /// writes cannot together remove every admin.
    async fn update_keeping_an_admin(
        &self,
        id: UserId,
        changes: &UserChanges,
        updated_at: Timestamp,
    ) -> Result<AdminGuarded<User>, DbError>;
    /// [`Self::delete`], unless the row is the only active admin; atomic as
    /// [`Self::update_keeping_an_admin`] is.
    async fn delete_keeping_an_admin(&self, id: UserId) -> Result<AdminGuarded, DbError>;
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
        on_pool!(self.pool, |p| insert_user!(p, user)?.rows_affected());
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

    #[instrument(skip(self, changes), fields(user_id = %id))]
    async fn update(
        &self,
        id: UserId,
        changes: &UserChanges,
        updated_at: Timestamp,
    ) -> Result<User, DbError> {
        const SQL: &str = concat!(update_changes!(), " RETURNING ", columns!());
        on_pool!(self.pool, |p| bind_changes!(SQL, id, changes, updated_at)
            .fetch_optional(p)
            .await?
            .as_ref()
            .map(row_to_user)
            .transpose())?
        .ok_or_else(|| not_found(id))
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

    #[instrument(skip(self, changes), fields(user_id = %id))]
    async fn update_keeping_an_admin(
        &self,
        id: UserId,
        changes: &UserChanges,
        updated_at: Timestamp,
    ) -> Result<AdminGuarded<User>, DbError> {
        // Whether the row stays an active admin is judged on the stored
        // role and state with the changes applied, inside the statement.
        const SQL: &str = concat!(
            update_changes!(),
            keeps_an_admin!(
                "$8",
                "(COALESCE($4, role) = 'admin' AND COALESCE($6, disabled) = FALSE)"
            ),
            " RETURNING ",
            columns!()
        );
        let row = match self.pool.inner() {
            // One writer at a time: the statement's check and write are
            // already atomic.
            Inner::Sqlite(p) => bind_changes!(SQL, id, changes, updated_at)
                .fetch_optional(p)
                .await?
                .as_ref()
                .map(row_to_user)
                .transpose()?,
            // Read committed: without the lock, two statements could each
            // see the other's admin before either commits.
            Inner::Postgres(p) => {
                let mut tx = p.begin().await?;
                lock_admins(&mut tx).await?;
                let row = bind_changes!(SQL, id, changes, updated_at)
                    .fetch_optional(&mut *tx)
                    .await?
                    .as_ref()
                    .map(row_to_user)
                    .transpose()?;
                tx.commit().await?;
                row
            }
        };
        match row {
            Some(user) => Ok(AdminGuarded::Written(user)),
            None => self.refused(id).await,
        }
    }

    #[instrument(skip(self), fields(user_id = %id))]
    async fn delete_keeping_an_admin(&self, id: UserId) -> Result<AdminGuarded, DbError> {
        const SQL: &str = concat!(
            "DELETE FROM users WHERE id = $1",
            keeps_an_admin!("$1", "$2")
        );
        let affected = match self.pool.inner() {
            Inner::Sqlite(p) => sqlx::query(SQL)
                .bind(id.to_string())
                .bind(false)
                .execute(p)
                .await?
                .rows_affected(),
            Inner::Postgres(p) => {
                let mut tx = p.begin().await?;
                lock_admins(&mut tx).await?;
                let n = sqlx::query(SQL)
                    .bind(id.to_string())
                    .bind(false)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                tx.commit().await?;
                n
            }
        };
        if affected > 0 {
            return Ok(AdminGuarded::Written(()));
        }
        self.refused(id).await
    }
}

impl SqlxUserRepo {
    /// A guarded write that touched no row was refused if the row exists.
    async fn refused<T>(&self, id: UserId) -> Result<AdminGuarded<T>, DbError> {
        match self.get(id).await? {
            Some(_) => Ok(AdminGuarded::LastAdmin),
            None => Err(not_found(id)),
        }
    }
}

/// Serialize PostgreSQL writes that must keep an admin, until `tx` ends.
async fn lock_admins(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<(), DbError> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LAST_ADMIN_LOCK)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests;
