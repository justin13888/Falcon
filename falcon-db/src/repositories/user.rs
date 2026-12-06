//! Accounts (adr/0005): local users with an argon2id password hash, and
//! accounts linked to an OIDC subject.

use async_trait::async_trait;
use falcon_core::UserId;
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Inner, Pool, on_pool};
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

/// The columns an account update changes. A `None` leaves its column as
/// stored, so a concurrent write to that column survives this one.
///
/// Username and OIDC link are fixed at creation: nothing changes them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserChanges {
    /// `Some(None)` clears the display name.
    pub display_name: Option<Option<String>>,
    pub password_hash: Option<String>,
    pub role: Option<Role>,
    pub all_cameras: Option<bool>,
    pub disabled: Option<bool>,
}

/// What a write that must keep an active admin did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminGuarded<T = ()> {
    /// The row was written; an update carries the row as written.
    Written(T),
    /// Refused: the row is the only active admin and the write would leave
    /// none. Nothing was written.
    LastAdmin,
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

fn not_found(id: UserId) -> DbError {
    DbError::NotFound {
        entity: "user",
        id: id.to_string(),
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
        update_writes_only_the_changed_columns,
        update_missing_is_not_found,
        delete_removes_and_missing_is_not_found,
        counts_track_accounts_and_active_admins,
        guarded_writes_keep_the_last_active_admin,
        concurrent_guarded_writes_leave_an_admin,
        a_password_change_keeps_a_concurrent_disable,
        an_admin_update_keeps_a_concurrent_password_change,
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

    /// Every subset of the columns: each set one takes its new value, each
    /// unset one keeps the stored value, and the row is returned as stored.
    async fn update_writes_only_the_changed_columns(pool: Pool) {
        let repo = SqlxUserRepo::new(pool);
        for mask in 0u8..32 {
            let set = |bit: u8| mask & (1 << bit) != 0;
            let mut before = user(&format!("u{mask}"));
            before.display_name = Some("Before".into());
            repo.create(&before).await.unwrap();
            let changes = UserChanges {
                // Cleared, or set when bit 1 is too.
                display_name: set(0).then(|| set(1).then(|| "After".into())),
                password_hash: set(1).then(|| "new hash".into()),
                role: set(2).then_some(Role::Operator),
                all_cameras: set(3).then_some(true),
                disabled: set(4).then_some(true),
            };
            let at = Timestamp::now();
            let expected = User {
                display_name: changes
                    .display_name
                    .clone()
                    .unwrap_or_else(|| before.display_name.clone()),
                password_hash: changes
                    .password_hash
                    .clone()
                    .or_else(|| before.password_hash.clone()),
                role: changes.role.unwrap_or(before.role),
                all_cameras: changes.all_cameras.unwrap_or(before.all_cameras),
                disabled: changes.disabled.unwrap_or(before.disabled),
                updated_at: at,
                ..before.clone()
            };
            let written = repo.update(before.id, &changes, at).await.unwrap();
            assert_eq!(written, expected, "mask {mask:05b}");
            assert_eq!(repo.get(before.id).await.unwrap(), Some(expected));
        }
    }

    async fn update_missing_is_not_found(pool: Pool) {
        let repo = SqlxUserRepo::new(pool);
        assert_matches!(
            repo.update(UserId::new(), &UserChanges::default(), Timestamp::now())
                .await,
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

    fn admin(username: &str) -> User {
        User {
            role: Role::Admin,
            ..user(username)
        }
    }

    async fn guarded_writes_keep_the_last_active_admin(pool: Pool) {
        let repo = SqlxUserRepo::new(pool);
        let root = admin("root");
        repo.create(&root).await.unwrap();
        let mut off = admin("old");
        off.disabled = true;
        repo.create(&off).await.unwrap();
        let viewer = user("viewer");
        repo.create(&viewer).await.unwrap();

        // A disabled admin does not count as the other admin.
        let now = Timestamp::now();
        for change in [
            UserChanges {
                role: Some(Role::Operator),
                ..UserChanges::default()
            },
            UserChanges {
                disabled: Some(true),
                ..UserChanges::default()
            },
        ] {
            assert_eq!(
                repo.update_keeping_an_admin(root.id, &change, now)
                    .await
                    .unwrap(),
                AdminGuarded::LastAdmin
            );
        }
        assert_eq!(
            repo.delete_keeping_an_admin(root.id).await.unwrap(),
            AdminGuarded::LastAdmin
        );
        assert_eq!(repo.get(root.id).await.unwrap().as_ref(), Some(&root));

        // Writes that keep it an admin, judged on the stored role and state
        // with the changes applied, or touch another row, go through.
        for change in [
            UserChanges {
                display_name: Some(Some("Root".into())),
                password_hash: Some("new hash".into()),
                all_cameras: Some(true),
                ..UserChanges::default()
            },
            UserChanges {
                role: Some(Role::Admin),
                disabled: Some(false),
                ..UserChanges::default()
            },
        ] {
            assert_matches!(
                repo.update_keeping_an_admin(root.id, &change, now)
                    .await
                    .unwrap(),
                AdminGuarded::Written(User {
                    role: Role::Admin,
                    disabled: false,
                    ..
                })
            );
        }
        assert_eq!(
            repo.delete_keeping_an_admin(off.id).await.unwrap(),
            AdminGuarded::Written(())
        );
        assert_eq!(
            repo.delete_keeping_an_admin(viewer.id).await.unwrap(),
            AdminGuarded::Written(())
        );

        // With a second active admin either may go.
        let second = admin("second");
        repo.create(&second).await.unwrap();
        assert_eq!(
            repo.delete_keeping_an_admin(root.id).await.unwrap(),
            AdminGuarded::Written(())
        );
        assert_matches!(
            repo.delete_keeping_an_admin(root.id).await,
            Err(DbError::NotFound { entity: "user", .. })
        );
        assert_matches!(
            repo.update_keeping_an_admin(UserId::new(), &UserChanges::default(), now)
                .await,
            Err(DbError::NotFound { entity: "user", .. })
        );
        assert_eq!(repo.count_active_admins().await.unwrap(), 1);
    }

    async fn concurrent_guarded_writes_leave_an_admin(pool: Pool) {
        let repo = SqlxUserRepo::new(pool);
        for round in 0..8 {
            let (a, b) = (admin(&format!("a{round}")), admin(&format!("b{round}")));
            repo.create(&a).await.unwrap();
            repo.create(&b).await.unwrap();
            let demoted = UserChanges {
                role: Some(Role::Viewer),
                ..UserChanges::default()
            };
            let (ra, rb) = tokio::join!(
                repo.delete_keeping_an_admin(a.id),
                repo.update_keeping_an_admin(b.id, &demoted, Timestamp::now())
            );
            let rb = match rb.unwrap() {
                AdminGuarded::Written(_) => AdminGuarded::Written(()),
                AdminGuarded::LastAdmin => AdminGuarded::LastAdmin,
            };
            let mut outcomes = [ra.unwrap(), rb];
            outcomes.sort_by_key(|o| *o == AdminGuarded::LastAdmin);
            assert_eq!(
                outcomes,
                [AdminGuarded::Written(()), AdminGuarded::LastAdmin]
            );
            assert_eq!(repo.count_active_admins().await.unwrap(), 1);
            // Leave no admin behind for the next round.
            for id in [a.id, b.id] {
                if repo.get(id).await.unwrap().is_some() {
                    repo.delete(id).await.unwrap();
                }
            }
        }
    }

    /// `PUT /me/password` reads the row, checks the current password, then
    /// writes the new hash. An admin's disable and role change landing in
    /// between must survive that write.
    async fn a_password_change_keeps_a_concurrent_disable(pool: Pool) {
        let repo = SqlxUserRepo::new(pool);
        repo.create(&admin("root")).await.unwrap();
        let alice = user("alice");
        repo.create(&alice).await.unwrap();

        let read_by_password_change = repo.get(alice.id).await.unwrap().unwrap();
        assert!(!read_by_password_change.disabled);
        let disabled = UserChanges {
            role: Some(Role::Operator),
            disabled: Some(true),
            ..UserChanges::default()
        };
        assert_matches!(
            repo.update_keeping_an_admin(alice.id, &disabled, Timestamp::now())
                .await
                .unwrap(),
            AdminGuarded::Written(_)
        );
        let new_hash = "$argon2id$v=19$m=19456,t=2,p=1$bmV3$bmV3";
        let password_only = UserChanges {
            password_hash: Some(new_hash.into()),
            ..UserChanges::default()
        };
        repo.update(alice.id, &password_only, Timestamp::now())
            .await
            .unwrap();

        let stored = repo.get(alice.id).await.unwrap().unwrap();
        assert!(stored.disabled, "the disable was undone");
        assert_eq!(stored.role, Role::Operator, "the role change was undone");
        assert_eq!(stored.password_hash.as_deref(), Some(new_hash));
    }

    /// The other order: a password change landing between an admin's read
    /// and its write survives an update that sets no password.
    async fn an_admin_update_keeps_a_concurrent_password_change(pool: Pool) {
        let repo = SqlxUserRepo::new(pool);
        repo.create(&admin("root")).await.unwrap();
        let alice = user("alice");
        repo.create(&alice).await.unwrap();

        let new_hash = "$argon2id$v=19$m=19456,t=2,p=1$bmV3$bmV3";
        let password_only = UserChanges {
            password_hash: Some(new_hash.into()),
            ..UserChanges::default()
        };
        repo.update(alice.id, &password_only, Timestamp::now())
            .await
            .unwrap();
        let disabled = UserChanges {
            disabled: Some(true),
            ..UserChanges::default()
        };
        assert_matches!(
            repo.update_keeping_an_admin(alice.id, &disabled, Timestamp::now())
                .await
                .unwrap(),
            AdminGuarded::Written(User { disabled: true, ref password_hash, .. })
                if password_hash.as_deref() == Some(new_hash)
        );
    }
}
