//! Camera groups (adr/0049): named, ordered sets of cameras. A camera may
//! belong to several groups. Deleting a camera drops its memberships;
//! deleting a group drops its memberships and the grants on it.

use std::collections::HashMap;

use async_trait::async_trait;
use falcon_core::{CameraGroupId, CameraId};
use jiff::Timestamp;
use tracing::instrument;

use super::alert_row::{id, invalid};
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

const E: &str = "camera_group";

/// A camera group with its members, in their order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraGroup {
    pub id: CameraGroupId,
    /// Unique among groups.
    pub name: String,
    /// Where the group sorts among groups, lowest first; ties sort by name.
    pub position: u32,
    /// The members, in the order the group shows them; no duplicates.
    pub cameras: Vec<CameraId>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait CameraGroupRepo: Send + Sync + 'static {
    /// Insert a group with its members, atomically. A taken name is
    /// `Conflict`; a camera that does not exist is `NotFound("camera")`.
    async fn create(&self, group: &CameraGroup) -> Result<(), DbError>;
    async fn get(&self, id: CameraGroupId) -> Result<Option<CameraGroup>, DbError>;
    /// Every group, by position, then name.
    async fn list(&self) -> Result<Vec<CameraGroup>, DbError>;
    /// Replace the name, position, members and `updated_at`, atomically.
    /// A missing group is `NotFound`; a taken name `Conflict`; an unknown
    /// camera `NotFound("camera")`.
    async fn update(&self, group: &CameraGroup) -> Result<(), DbError>;
    /// A missing group is `NotFound`.
    async fn delete(&self, id: CameraGroupId) -> Result<(), DbError>;
    /// One past the highest position held, or 0 with no groups: where a
    /// group that names no position goes. Held at `u32::MAX` once a group
    /// is there, where ties sort by name.
    async fn next_position(&self) -> Result<u32, DbError>;
    /// The groups `camera` belongs to, ordered by id.
    async fn groups_of_camera(&self, camera: CameraId) -> Result<Vec<CameraGroupId>, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxCameraGroupRepo {
    pool: Pool,
}

impl SqlxCameraGroupRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// A write's failure: a unique violation is the name, a foreign key
/// violation the camera.
fn write_error(group: &CameraGroup, camera: Option<CameraId>, e: sqlx::Error) -> DbError {
    match (&e, camera) {
        (sqlx::Error::Database(db), Some(camera)) if db.is_foreign_key_violation() => {
            DbError::NotFound {
                entity: "camera",
                id: camera.to_string(),
            }
        }
        _ => DbError::from_sqlx(E, &group.name, e),
    }
}

fn position(group: &CameraGroup) -> i64 {
    i64::from(group.position)
}

#[async_trait]
impl CameraGroupRepo for SqlxCameraGroupRepo {
    #[instrument(skip(self, group), fields(camera_group_id = %group.id))]
    async fn create(&self, group: &CameraGroup) -> Result<(), DbError> {
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            sqlx::query(
                "INSERT INTO camera_groups (id, name, position, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(group.id.to_string())
            .bind(&group.name)
            .bind(position(group))
            .bind(SqlTimestamp(group.created_at))
            .bind(SqlTimestamp(group.updated_at))
            .execute(&mut *tx)
            .await
            .map_err(|e| write_error(group, None, e))?;
            for (i, camera) in (0_i64..).zip(&group.cameras) {
                sqlx::query(
                    "INSERT INTO camera_group_members (group_id, camera_id, position)
                     VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                )
                .bind(group.id.to_string())
                .bind(camera.to_string())
                .bind(i)
                .execute(&mut *tx)
                .await
                .map_err(|e| write_error(group, Some(*camera), e))?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip(self), fields(camera_group_id = %id))]
    async fn get(&self, id: CameraGroupId) -> Result<Option<CameraGroup>, DbError> {
        let (rows, members) = on_pool!(self.pool, |p| {
            let row = sqlx::query(
                "SELECT id, name, position, created_at, updated_at
                 FROM camera_groups WHERE id = $1",
            )
            .bind(id.to_string())
            .fetch_optional(p)
            .await?;
            let Some(row) = row else {
                return Ok(None);
            };
            let members = sqlx::query(
                "SELECT group_id, camera_id FROM camera_group_members
                 WHERE group_id = $1 ORDER BY position, camera_id",
            )
            .bind(id.to_string())
            .fetch_all(p)
            .await?;
            (
                vec![row_to_group(&row)?],
                members
                    .iter()
                    .map(row_to_member)
                    .collect::<Result<Vec<_>, _>>()?,
            )
        });
        Ok(assemble(rows, members).pop())
    }

    #[instrument(skip(self))]
    async fn list(&self) -> Result<Vec<CameraGroup>, DbError> {
        let (rows, members) = on_pool!(self.pool, |p| {
            let rows = sqlx::query(
                "SELECT id, name, position, created_at, updated_at
                 FROM camera_groups ORDER BY position, name, id",
            )
            .fetch_all(p)
            .await?;
            let members = sqlx::query(
                "SELECT group_id, camera_id FROM camera_group_members
                 ORDER BY group_id, position, camera_id",
            )
            .fetch_all(p)
            .await?;
            (
                rows.iter()
                    .map(row_to_group)
                    .collect::<Result<Vec<_>, _>>()?,
                members
                    .iter()
                    .map(row_to_member)
                    .collect::<Result<Vec<_>, _>>()?,
            )
        });
        Ok(assemble(rows, members))
    }

    #[instrument(skip(self, group), fields(camera_group_id = %group.id))]
    async fn update(&self, group: &CameraGroup) -> Result<(), DbError> {
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            let affected = sqlx::query(
                "UPDATE camera_groups SET name = $1, position = $2, updated_at = $3
                 WHERE id = $4",
            )
            .bind(&group.name)
            .bind(position(group))
            .bind(SqlTimestamp(group.updated_at))
            .bind(group.id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| write_error(group, None, e))?
            .rows_affected();
            if affected == 0 {
                return Err(DbError::NotFound {
                    entity: E,
                    id: group.id.to_string(),
                });
            }
            sqlx::query("DELETE FROM camera_group_members WHERE group_id = $1")
                .bind(group.id.to_string())
                .execute(&mut *tx)
                .await?;
            for (i, camera) in (0_i64..).zip(&group.cameras) {
                sqlx::query(
                    "INSERT INTO camera_group_members (group_id, camera_id, position)
                     VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                )
                .bind(group.id.to_string())
                .bind(camera.to_string())
                .bind(i)
                .execute(&mut *tx)
                .await
                .map_err(|e| write_error(group, Some(*camera), e))?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip(self), fields(camera_group_id = %id))]
    async fn delete(&self, id: CameraGroupId) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM camera_groups WHERE id = $1"
        )
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: E,
                id: id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self))]
    async fn next_position(&self) -> Result<u32, DbError> {
        let max: Option<i64> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT MAX(position) FROM camera_groups"
        )
        .fetch_one(p)
        .await?);
        match max {
            None => Ok(0),
            Some(max) => {
                let max = u32::try_from(max).map_err(|e| invalid(E, "position", e))?;
                Ok(max.saturating_add(1))
            }
        }
    }

    #[instrument(skip(self), fields(camera_id = %camera))]
    async fn groups_of_camera(&self, camera: CameraId) -> Result<Vec<CameraGroupId>, DbError> {
        let ids: Vec<String> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT group_id FROM camera_group_members WHERE camera_id = $1 ORDER BY group_id"
        )
        .bind(camera.to_string())
        .fetch_all(p)
        .await?);
        ids.iter()
            .map(|s| s.parse().map_err(|e| invalid(E, "group_id", e)))
            .collect()
    }
}

fn row_to_group(row: &impl DbRow) -> Result<CameraGroup, DbError> {
    let position: i64 = row.column("position")?;
    Ok(CameraGroup {
        id: id(E, row, "id")?,
        name: row.column("name")?,
        position: u32::try_from(position).map_err(|e| invalid(E, "position", e))?,
        cameras: Vec::new(),
        created_at: row.column::<SqlTimestamp>("created_at")?.0,
        updated_at: row.column::<SqlTimestamp>("updated_at")?.0,
    })
}

fn row_to_member(row: &impl DbRow) -> Result<(CameraGroupId, CameraId), DbError> {
    Ok((id(E, row, "group_id")?, id(E, row, "camera_id")?))
}

/// `groups` with their `members`, which arrive in member order.
fn assemble(
    mut groups: Vec<CameraGroup>,
    members: Vec<(CameraGroupId, CameraId)>,
) -> Vec<CameraGroup> {
    let mut by_group: HashMap<CameraGroupId, Vec<CameraId>> = HashMap::new();
    for (group, camera) in members {
        by_group.entry(group).or_default().push(camera);
    }
    for group in &mut groups {
        group.cameras = by_group.remove(&group.id).unwrap_or_default();
    }
    groups
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use assert_matches::assert_matches;
    use jiff::Timestamp;

    use super::*;
    use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
    use crate::testing::contract_tests;
    use crate::types::Camera;

    contract_tests!(
        create_get_and_list_round_trip_in_order,
        names_are_unique,
        unknown_camera_is_not_found_and_writes_nothing,
        update_replaces_name_position_and_members,
        deleting_a_camera_drops_its_memberships,
        delete_and_next_position,
        next_position_holds_at_the_highest_position,
    );

    pub(crate) async fn camera(pool: &Pool, name: &str) -> CameraId {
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

    pub(crate) fn group(name: &str, position: u32, cameras: Vec<CameraId>) -> CameraGroup {
        let now = Timestamp::now();
        CameraGroup {
            id: CameraGroupId::new(),
            name: name.into(),
            position,
            cameras,
            created_at: now,
            updated_at: now,
        }
    }

    /// Timestamps read back at the stored nanosecond precision.
    fn stored(mut g: CameraGroup) -> CameraGroup {
        g.created_at = SqlTimestamp(g.created_at).to_text().parse().unwrap();
        g.updated_at = SqlTimestamp(g.updated_at).to_text().parse().unwrap();
        g
    }

    async fn create_get_and_list_round_trip_in_order(pool: Pool) {
        let (a, b, c) = (
            camera(&pool, "a").await,
            camera(&pool, "b").await,
            camera(&pool, "c").await,
        );
        let repo = SqlxCameraGroupRepo::new(pool);
        // Members keep the order given, not id order.
        let outside = group("Outside", 1, vec![c, a]);
        let garage = group("Garage", 1, vec![b]);
        let first = group("Zeta", 0, vec![]);
        for g in [&outside, &garage, &first] {
            repo.create(g).await.unwrap();
        }
        assert_eq!(
            repo.get(outside.id).await.unwrap(),
            Some(stored(outside.clone()))
        );
        assert_eq!(repo.get(CameraGroupId::new()).await.unwrap(), None);
        let names: Vec<_> = repo
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|g| (g.name, g.cameras))
            .collect();
        assert_eq!(
            names,
            vec![
                ("Zeta".into(), vec![]),
                ("Garage".into(), vec![b]),
                ("Outside".into(), vec![c, a]),
            ]
        );
        let mut of_a = repo.groups_of_camera(a).await.unwrap();
        of_a.sort();
        assert_eq!(of_a, vec![outside.id]);
    }

    async fn names_are_unique(pool: Pool) {
        let repo = SqlxCameraGroupRepo::new(pool);
        repo.create(&group("Outside", 0, vec![])).await.unwrap();
        assert_matches!(
            repo.create(&group("Outside", 1, vec![])).await,
            Err(DbError::Conflict { entity: E, .. })
        );
        let other = group("Inside", 1, vec![]);
        repo.create(&other).await.unwrap();
        let renamed = CameraGroup {
            name: "Outside".into(),
            ..other
        };
        assert_matches!(
            repo.update(&renamed).await,
            Err(DbError::Conflict { entity: E, .. })
        );
    }

    async fn unknown_camera_is_not_found_and_writes_nothing(pool: Pool) {
        let a = camera(&pool, "a").await;
        let repo = SqlxCameraGroupRepo::new(pool);
        let g = group("Outside", 0, vec![a, CameraId::new()]);
        assert_matches!(
            repo.create(&g).await,
            Err(DbError::NotFound {
                entity: "camera",
                ..
            })
        );
        assert!(repo.list().await.unwrap().is_empty());
        let g = group("Outside", 0, vec![a]);
        repo.create(&g).await.unwrap();
        let bad = CameraGroup {
            name: "Renamed".into(),
            cameras: vec![CameraId::new()],
            ..g.clone()
        };
        assert_matches!(
            repo.update(&bad).await,
            Err(DbError::NotFound {
                entity: "camera",
                ..
            })
        );
        assert_eq!(repo.get(g.id).await.unwrap(), Some(stored(g)));
    }

    async fn update_replaces_name_position_and_members(pool: Pool) {
        let (a, b) = (camera(&pool, "a").await, camera(&pool, "b").await);
        let repo = SqlxCameraGroupRepo::new(pool);
        let g = group("Outside", 0, vec![a]);
        repo.create(&g).await.unwrap();
        let changed = CameraGroup {
            name: "Yard".into(),
            position: 7,
            cameras: vec![b, a],
            updated_at: Timestamp::now(),
            ..g.clone()
        };
        repo.update(&changed).await.unwrap();
        assert_eq!(repo.get(g.id).await.unwrap(), Some(stored(changed)));
        assert_matches!(
            repo.update(&group("Missing", 0, vec![])).await,
            Err(DbError::NotFound { entity: E, .. })
        );
    }

    async fn deleting_a_camera_drops_its_memberships(pool: Pool) {
        let (a, b) = (camera(&pool, "a").await, camera(&pool, "b").await);
        let repo = SqlxCameraGroupRepo::new(pool.clone());
        let g = group("Outside", 0, vec![a, b]);
        repo.create(&g).await.unwrap();
        SqlxCameraRepo::new(pool).delete(a).await.unwrap();
        assert_eq!(repo.get(g.id).await.unwrap().unwrap().cameras, vec![b]);
        assert!(repo.groups_of_camera(a).await.unwrap().is_empty());
    }

    async fn delete_and_next_position(pool: Pool) {
        let repo = SqlxCameraGroupRepo::new(pool);
        assert_eq!(repo.next_position().await.unwrap(), 0);
        let g = group("Outside", 4, vec![]);
        repo.create(&g).await.unwrap();
        assert_eq!(repo.next_position().await.unwrap(), 5);
        repo.delete(g.id).await.unwrap();
        assert_matches!(
            repo.delete(g.id).await,
            Err(DbError::NotFound { entity: E, .. })
        );
        assert!(repo.get(g.id).await.unwrap().is_none());
    }

    async fn next_position_holds_at_the_highest_position(pool: Pool) {
        let repo = SqlxCameraGroupRepo::new(pool);
        repo.create(&group("Last", u32::MAX, vec![])).await.unwrap();
        assert_eq!(repo.next_position().await.unwrap(), u32::MAX);
    }
}
