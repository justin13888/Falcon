//! Per-camera and per-group grants (adr/0005, adr/0049): which cameras an
//! account without `all_cameras` may see. Deleting the account, the camera
//! or the group deletes the grant.
//!
//! A grant on a group is never copied into camera grants: it resolves to
//! the group's members when access is checked, so adding a camera to the
//! group grants it and removing one withdraws it.

use async_trait::async_trait;
use falcon_core::{CameraGroupId, CameraId, UserId};
use jiff::Timestamp;
use tracing::instrument;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::time::SqlTimestamp;

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait GrantRepo: Send + Sync + 'static {
    /// The cameras `user` is granted, ordered by camera id.
    async fn list_for_user(&self, user: UserId) -> Result<Vec<CameraId>, DbError>;
    /// Replace `user`'s grants with `cameras`, atomically. A camera or a
    /// user that does not exist is `NotFound`.
    async fn replace(&self, user: UserId, cameras: &[CameraId]) -> Result<(), DbError>;
    /// The camera groups `user` is granted, ordered by group id.
    async fn list_groups_for_user(&self, user: UserId) -> Result<Vec<CameraGroupId>, DbError>;
    /// Replace `user`'s group grants with `groups`, atomically. A group or a
    /// user that does not exist is `NotFound`.
    async fn replace_groups(&self, user: UserId, groups: &[CameraGroupId]) -> Result<(), DbError>;
    /// The cameras `user` may see now: its camera grants and the current
    /// members of every group it is granted, ordered by camera id, without
    /// duplicates.
    async fn cameras_for_user(&self, user: UserId) -> Result<Vec<CameraId>, DbError>;
}

/// Parse id columns of `entity`'s rows.
fn parse_ids<T>(entity: &'static str, ids: &[String]) -> Result<Vec<T>, DbError>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    ids.iter()
        .map(|s| {
            s.parse().map_err(|e| DbError::InvalidRow {
                entity,
                source: format!("invalid id {s:?}: {e}").into(),
            })
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct SqlxGrantRepo {
    pool: Pool,
}

impl SqlxGrantRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl GrantRepo for SqlxGrantRepo {
    #[instrument(skip(self), fields(user_id = %user))]
    async fn list_for_user(&self, user: UserId) -> Result<Vec<CameraId>, DbError> {
        let ids: Vec<String> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT camera_id FROM camera_grants WHERE user_id = $1 ORDER BY camera_id"
        )
        .bind(user.to_string())
        .fetch_all(p)
        .await?);
        parse_ids("camera_grant", &ids)
    }

    #[instrument(skip(self, cameras), fields(user_id = %user, grants = cameras.len()))]
    async fn replace(&self, user: UserId, cameras: &[CameraId]) -> Result<(), DbError> {
        let now = SqlTimestamp(Timestamp::now());
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            sqlx::query("DELETE FROM camera_grants WHERE user_id = $1")
                .bind(user.to_string())
                .execute(&mut *tx)
                .await?;
            for camera in cameras {
                sqlx::query(
                    "INSERT INTO camera_grants (user_id, camera_id, created_at)
                     VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                )
                .bind(user.to_string())
                .bind(camera.to_string())
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|e| match &e {
                    sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
                        DbError::NotFound {
                            entity: "camera",
                            id: camera.to_string(),
                        }
                    }
                    _ => DbError::Sqlx(e),
                })?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip(self), fields(user_id = %user))]
    async fn list_groups_for_user(&self, user: UserId) -> Result<Vec<CameraGroupId>, DbError> {
        let ids: Vec<String> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT group_id FROM camera_group_grants WHERE user_id = $1 ORDER BY group_id"
        )
        .bind(user.to_string())
        .fetch_all(p)
        .await?);
        parse_ids("camera_group_grant", &ids)
    }

    #[instrument(skip(self, groups), fields(user_id = %user, grants = groups.len()))]
    async fn replace_groups(&self, user: UserId, groups: &[CameraGroupId]) -> Result<(), DbError> {
        let now = SqlTimestamp(Timestamp::now());
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            sqlx::query("DELETE FROM camera_group_grants WHERE user_id = $1")
                .bind(user.to_string())
                .execute(&mut *tx)
                .await?;
            for group in groups {
                sqlx::query(
                    "INSERT INTO camera_group_grants (user_id, group_id, created_at)
                     VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                )
                .bind(user.to_string())
                .bind(group.to_string())
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|e| match &e {
                    sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
                        DbError::NotFound {
                            entity: "camera_group",
                            id: group.to_string(),
                        }
                    }
                    _ => DbError::Sqlx(e),
                })?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip(self), fields(user_id = %user))]
    async fn cameras_for_user(&self, user: UserId) -> Result<Vec<CameraId>, DbError> {
        let ids: Vec<String> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT camera_id FROM camera_grants WHERE user_id = $1
             UNION
             SELECT m.camera_id FROM camera_group_members m
             JOIN camera_group_grants g ON g.group_id = m.group_id
             WHERE g.user_id = $1
             ORDER BY camera_id"
        )
        .bind(user.to_string())
        .fetch_all(p)
        .await?);
        parse_ids("camera_grant", &ids)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeSet;

    use assert_matches::assert_matches;
    use proptest::prelude::*;

    use super::*;
    use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
    use crate::repositories::camera_group::tests::group;
    use crate::repositories::camera_group::{CameraGroup, CameraGroupRepo, SqlxCameraGroupRepo};
    use crate::repositories::user::{SqlxUserRepo, UserRepo, tests::user};
    use crate::types::Camera;

    contract_tests!(
        replace_sets_exactly_the_given_cameras,
        unknown_camera_is_not_found_and_changes_nothing,
        deleting_a_camera_or_user_drops_its_grants,
        group_grants_replace_and_unknown_group_is_not_found,
        group_grants_resolve_to_current_members,
    );
    use crate::testing::contract_tests;

    async fn group_grants_replace_and_unknown_group_is_not_found(pool: Pool) {
        let u = user("alice");
        SqlxUserRepo::new(pool.clone()).create(&u).await.unwrap();
        let groups = SqlxCameraGroupRepo::new(pool.clone());
        let (g, h) = (group("Outside", 0, vec![]), group("Garage", 1, vec![]));
        groups.create(&g).await.unwrap();
        groups.create(&h).await.unwrap();
        let repo = SqlxGrantRepo::new(pool);
        repo.replace_groups(u.id, &[h.id, g.id, h.id])
            .await
            .unwrap();
        let mut want = vec![g.id, h.id];
        want.sort_by_key(ToString::to_string);
        assert_eq!(repo.list_groups_for_user(u.id).await.unwrap(), want);
        assert_matches!(
            repo.replace_groups(u.id, &[CameraGroupId::new()]).await,
            Err(DbError::NotFound {
                entity: "camera_group",
                ..
            })
        );
        assert_eq!(repo.list_groups_for_user(u.id).await.unwrap(), want);
        groups.delete(g.id).await.unwrap();
        assert_eq!(repo.list_groups_for_user(u.id).await.unwrap(), vec![h.id]);
        repo.replace_groups(u.id, &[]).await.unwrap();
        assert!(repo.list_groups_for_user(u.id).await.unwrap().is_empty());
    }

    async fn group_grants_resolve_to_current_members(pool: Pool) {
        let u = user("alice");
        SqlxUserRepo::new(pool.clone()).create(&u).await.unwrap();
        let (a, b, c) = (
            camera(&pool, "a").await,
            camera(&pool, "b").await,
            camera(&pool, "c").await,
        );
        let groups = SqlxCameraGroupRepo::new(pool.clone());
        let g = group("Outside", 0, vec![a, b]);
        groups.create(&g).await.unwrap();
        let repo = SqlxGrantRepo::new(pool.clone());
        repo.replace(u.id, &[b]).await.unwrap();
        repo.replace_groups(u.id, &[g.id]).await.unwrap();
        let sorted = |mut v: Vec<CameraId>| {
            v.sort_by_key(ToString::to_string);
            v
        };
        // A camera granted both ways is listed once.
        assert_eq!(
            repo.cameras_for_user(u.id).await.unwrap(),
            sorted(vec![a, b])
        );
        // The camera grants alone are unchanged by the group grant.
        assert_eq!(repo.list_for_user(u.id).await.unwrap(), vec![b]);
        groups
            .update(&CameraGroup {
                cameras: vec![c],
                ..g.clone()
            })
            .await
            .unwrap();
        assert_eq!(
            repo.cameras_for_user(u.id).await.unwrap(),
            sorted(vec![b, c])
        );
        SqlxCameraRepo::new(pool).delete(c).await.unwrap();
        assert_eq!(repo.cameras_for_user(u.id).await.unwrap(), vec![b]);
    }

    /// Membership as a bit matrix: `rows[g][c]` puts camera `c` in group
    /// `g`.
    type Matrix = [[bool; CAMERAS]; GROUPS];
    const CAMERAS: usize = 4;
    const GROUPS: usize = 3;

    fn members(row: &[bool; CAMERAS], cameras: &[CameraId]) -> Vec<CameraId> {
        row.iter()
            .zip(cameras)
            .filter(|(on, _)| **on)
            .map(|(_, c)| *c)
            .collect()
    }

    /// What a user granted `direct` cameras and `granted` groups may see
    /// under `matrix`, with `deleted` groups gone.
    fn expected(
        cameras: &[CameraId],
        direct: &[bool; CAMERAS],
        granted: &[bool; GROUPS],
        matrix: &Matrix,
        deleted: Option<usize>,
    ) -> BTreeSet<CameraId> {
        let mut want: BTreeSet<CameraId> = members(direct, cameras).into_iter().collect();
        for (g, row) in matrix.iter().enumerate() {
            if granted.get(g).copied().unwrap_or(false) && deleted != Some(g) {
                want.extend(members(row, cameras));
            }
        }
        want
    }

    /// The acceptance property of adr/0049: a grant on a group allows
    /// exactly the group's members as they are when access is read,
    /// through any change of membership and the group's deletion, and
    /// never a camera that is neither granted nor a current member.
    async fn group_grants_allow_exactly_current_members(
        direct: [bool; CAMERAS],
        granted: [bool; GROUPS],
        before: Matrix,
        after: Matrix,
        deleted: Option<usize>,
    ) {
        let db = crate::testing::TestDb::sqlite().await;
        let pool = db.pool.clone();
        let u = user("alice");
        SqlxUserRepo::new(pool.clone()).create(&u).await.unwrap();
        let mut cameras = Vec::new();
        for i in 0..CAMERAS {
            cameras.push(camera(&pool, &format!("c{i}")).await);
        }
        let repo_groups = SqlxCameraGroupRepo::new(pool.clone());
        let mut groups = Vec::new();
        for (i, row) in before.iter().enumerate() {
            let g = group(&format!("g{i}"), 0, members(row, &cameras));
            repo_groups.create(&g).await.unwrap();
            groups.push(g);
        }
        let repo = SqlxGrantRepo::new(pool);
        repo.replace(u.id, &members(&direct, &cameras))
            .await
            .unwrap();
        let granted_ids: Vec<CameraGroupId> = granted
            .iter()
            .zip(&groups)
            .filter(|(on, _)| **on)
            .map(|(_, g)| g.id)
            .collect();
        repo.replace_groups(u.id, &granted_ids).await.unwrap();
        let seen = |v: Vec<CameraId>| v.into_iter().collect::<BTreeSet<_>>();
        assert_eq!(
            seen(repo.cameras_for_user(u.id).await.unwrap()),
            expected(&cameras, &direct, &granted, &before, None)
        );
        for (g, row) in groups.iter().zip(&after) {
            repo_groups
                .update(&CameraGroup {
                    cameras: members(row, &cameras),
                    ..g.clone()
                })
                .await
                .unwrap();
        }
        assert_eq!(
            seen(repo.cameras_for_user(u.id).await.unwrap()),
            expected(&cameras, &direct, &granted, &after, None)
        );
        if let Some(g) = deleted.and_then(|i| groups.get(i)) {
            repo_groups.delete(g.id).await.unwrap();
        }
        assert_eq!(
            seen(repo.cameras_for_user(u.id).await.unwrap()),
            expected(&cameras, &direct, &granted, &after, deleted)
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn a_group_grant_allows_exactly_its_current_members(
            direct in any::<[bool; CAMERAS]>(),
            granted in any::<[bool; GROUPS]>(),
            before in any::<Matrix>(),
            after in any::<Matrix>(),
            deleted in proptest::option::of(0..GROUPS),
        ) {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(group_grants_allow_exactly_current_members(
                    direct, granted, before, after, deleted,
                ));
        }
    }

    async fn camera(pool: &Pool, name: &str) -> CameraId {
        let now = Timestamp::now();
        let c = Camera {
            id: CameraId::new(),
            name: name.into(),
            url: "synthetic://x".into(),
            transport: "tcp".into(),
            state: falcon_core::CameraState::Disabled,
            state_detail: None,
            created_at: now,
            updated_at: now,
        };
        SqlxCameraRepo::new(pool.clone()).create(&c).await.unwrap();
        c.id
    }

    async fn replace_sets_exactly_the_given_cameras(pool: Pool) {
        let u = user("alice");
        SqlxUserRepo::new(pool.clone()).create(&u).await.unwrap();
        let (a, b, c) = (
            camera(&pool, "a").await,
            camera(&pool, "b").await,
            camera(&pool, "c").await,
        );
        let repo = SqlxGrantRepo::new(pool);
        repo.replace(u.id, &[a, b, a]).await.unwrap();
        let mut want = vec![a, b];
        want.sort_by_key(ToString::to_string);
        assert_eq!(repo.list_for_user(u.id).await.unwrap(), want);
        repo.replace(u.id, &[c]).await.unwrap();
        assert_eq!(repo.list_for_user(u.id).await.unwrap(), vec![c]);
        repo.replace(u.id, &[]).await.unwrap();
        assert!(repo.list_for_user(u.id).await.unwrap().is_empty());
    }

    async fn unknown_camera_is_not_found_and_changes_nothing(pool: Pool) {
        let u = user("alice");
        SqlxUserRepo::new(pool.clone()).create(&u).await.unwrap();
        let a = camera(&pool, "a").await;
        let repo = SqlxGrantRepo::new(pool);
        repo.replace(u.id, &[a]).await.unwrap();
        assert_matches!(
            repo.replace(u.id, &[CameraId::new()]).await,
            Err(DbError::NotFound {
                entity: "camera",
                ..
            })
        );
        assert_eq!(repo.list_for_user(u.id).await.unwrap(), vec![a]);
    }

    async fn deleting_a_camera_or_user_drops_its_grants(pool: Pool) {
        let users = SqlxUserRepo::new(pool.clone());
        let (u, v) = (user("alice"), user("bob"));
        users.create(&u).await.unwrap();
        users.create(&v).await.unwrap();
        let (a, b) = (camera(&pool, "a").await, camera(&pool, "b").await);
        let repo = SqlxGrantRepo::new(pool.clone());
        repo.replace(u.id, &[a, b]).await.unwrap();
        repo.replace(v.id, &[a]).await.unwrap();
        SqlxCameraRepo::new(pool).delete(a).await.unwrap();
        assert_eq!(repo.list_for_user(u.id).await.unwrap(), vec![b]);
        users.delete(v.id).await.unwrap();
        assert!(repo.list_for_user(v.id).await.unwrap().is_empty());
    }
}
