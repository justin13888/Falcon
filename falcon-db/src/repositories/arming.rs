//! The household's arming (adr/0071): one row, absent until first set.

use async_trait::async_trait;
use falcon_core::{ArmingMode, ArmingState};
use tracing::instrument;

use super::alert_row::{from_json, invalid, to_json, ts};
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

const E: &str = "alert_arming";

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait ArmingRepo: Send + Sync + 'static {
    /// The stored arming, or [`ArmingState::default`] when never set.
    async fn get(&self) -> Result<ArmingState, DbError>;
    /// Replace the stored arming.
    async fn set(&self, state: &ArmingState) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxArmingRepo {
    pool: Pool,
}

impl SqlxArmingRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl ArmingRepo for SqlxArmingRepo {
    #[instrument(skip(self))]
    async fn get(&self) -> Result<ArmingState, DbError> {
        let state = on_pool!(self.pool, |p| sqlx::query(
            "SELECT mode, set_at, utc_offset_minutes, schedule_json
             FROM alert_arming WHERE id = 1"
        )
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_state)
        .transpose())?;
        Ok(state.unwrap_or_default())
    }

    #[instrument(skip(self, state), fields(mode = state.mode.as_str()))]
    async fn set(&self, state: &ArmingState) -> Result<(), DbError> {
        let schedule = to_json(E, &state.schedule)?;
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO alert_arming (id, mode, set_at, utc_offset_minutes, schedule_json)
             VALUES (1, $1, $2, $3, $4)
             ON CONFLICT(id) DO UPDATE SET
               mode = excluded.mode,
               set_at = excluded.set_at,
               utc_offset_minutes = excluded.utc_offset_minutes,
               schedule_json = excluded.schedule_json"
        )
        .bind(state.mode.as_str())
        .bind(SqlTimestamp(state.set_at))
        .bind(i64::from(state.utc_offset_minutes))
        .bind(schedule)
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }
}

fn row_to_state(row: &impl DbRow) -> Result<ArmingState, DbError> {
    let mode: String = row.column("mode")?;
    let offset: i64 = row.column("utc_offset_minutes")?;
    Ok(ArmingState {
        mode: ArmingMode::parse(&mode).ok_or_else(|| invalid(E, "mode", &mode))?,
        set_at: ts(row, "set_at")?,
        utc_offset_minutes: i32::try_from(offset)
            .map_err(|e| invalid(E, "utc_offset_minutes", e))?,
        schedule: from_json(E, row, "schedule_json")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::{ArmingTransition, Weekday};
    use jiff::Timestamp;

    use super::*;
    use crate::testing::contract_tests;

    contract_tests!(defaults_until_set_then_replaces,);

    async fn defaults_until_set_then_replaces(pool: Pool) {
        let repo = SqlxArmingRepo::new(pool);
        assert_eq!(repo.get().await.unwrap(), ArmingState::default());
        let mut state = ArmingState {
            mode: ArmingMode::Home,
            set_at: Timestamp::from_second(1_800_000_000).unwrap(),
            utc_offset_minutes: 120,
            schedule: vec![ArmingTransition {
                days: [Weekday::Monday, Weekday::Friday].into_iter().collect(),
                minute: 8 * 60 + 30,
                mode: ArmingMode::Away,
            }],
        };
        repo.set(&state).await.unwrap();
        assert_eq!(repo.get().await.unwrap(), state);
        state.mode = ArmingMode::Off;
        state.schedule.clear();
        repo.set(&state).await.unwrap();
        assert_eq!(repo.get().await.unwrap(), state);
    }
}
