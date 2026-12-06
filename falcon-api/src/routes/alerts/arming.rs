//! `/api/alerts/arming`: the household's arming mode and schedule, shared
//! by every user's rules.

use std::sync::Arc;

use falcon_core::ArmingState;
use jiff::Timestamp;
use kynos::prelude::*;

use super::{MAX_ITEMS, minute, offset};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::routes::record_audit;
use crate::security::{Caller, Operate, View, principal};
use crate::types::{Arming, ArmingTransition, SetArming};

/// `state` as the API presents it at `now`.
fn present(state: ArmingState, now: Timestamp) -> Arming {
    Arming {
        effective_mode: state.effective_mode(now).into(),
        mode: state.mode.into(),
        set_at: state.set_at,
        utc_offset_minutes: state.utc_offset_minutes,
        schedule: state
            .schedule
            .into_iter()
            .map(|t| ArmingTransition {
                days: t.days.into_iter().map(Into::into).collect(),
                minute: t.minute,
                mode: t.mode.into(),
            })
            .collect(),
    }
}

/// The arming mode in force, the mode set by hand, and the schedule.
#[kynos::get("/alerts/arming")]
pub(crate) async fn get_arming(
    _caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<Arming>, ApiError> {
    let state = api.repositories.arming.get().await?;
    Ok(Json(present(state, Timestamp::now())))
}

/// Sets the arming mode by hand, in force until the next scheduled
/// transition, and optionally the schedule and its offset.
#[kynos::put("/alerts/arming")]
pub(crate) async fn set_arming(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(body): Json<SetArming>,
) -> Result<Json<Arming>, ApiError> {
    let caller = principal(caller.into_inner());
    let current = api.repositories.arming.get().await?;
    let schedule = match body.schedule {
        None => current.schedule,
        Some(transitions) => {
            if transitions.len() > MAX_ITEMS {
                return Err(ApiError::BadRequest(format!(
                    "schedule holds at most {MAX_ITEMS} transitions"
                )));
            }
            transitions
                .into_iter()
                .map(|t| {
                    if t.days.is_empty() {
                        return Err(ApiError::BadRequest(
                            "a transition needs at least one day".into(),
                        ));
                    }
                    Ok(falcon_core::ArmingTransition {
                        days: t.days.into_iter().map(Into::into).collect(),
                        minute: minute("schedule.minute", t.minute)?,
                        mode: t.mode.into(),
                    })
                })
                .collect::<Result<_, _>>()?
        }
    };
    let now = Timestamp::now();
    let state = ArmingState {
        mode: body.mode.into(),
        set_at: now,
        utc_offset_minutes: match body.utc_offset_minutes {
            Some(o) => offset(o)?,
            None => current.utc_offset_minutes,
        },
        schedule,
    };
    api.repositories.arming.set(&state).await?;
    record_audit(&api, &caller, "arming.set", "arming", None).await;
    Ok(Json(present(state, now)))
}
