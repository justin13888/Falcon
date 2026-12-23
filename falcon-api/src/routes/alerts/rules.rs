//! `/api/alerts/rules`: the caller's alert rules.

use std::collections::HashSet;
use std::ops::RangeInclusive;
use std::sync::Arc;

use falcon_core::{
    AlertRuleId, CameraGroupId, CameraId, MIN_CAMERA_OFFLINE_SECONDS, MIN_REPLICATION_LAG_SECONDS,
    UserId,
};
use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use super::{minute, name, names, offset};
use crate::auth::Principal;
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::routes::camera_groups::{load_visible, visible};
use crate::routes::me::account;
use crate::routes::{PREFIX, record_audit, require_camera};
use crate::security::{Caller, View, principal};
use crate::types::{AlertRule, AlertRuleInput, AlertTrigger, ArmingMode, ReviewSeverity};

/// The most rules one account holds: the engine reads them all for every
/// review item.
pub(crate) const MAX_RULES: usize = 64;

/// The longest cooldown, a day.
const MAX_COOLDOWN_SECONDS: u32 = 86_400;

/// The cooldown a rule that names none gets.
const DEFAULT_COOLDOWN_SECONDS: u32 = 60;

/// The most camera groups one rule names.
const MAX_GROUPS: usize = 32;

/// How long a camera may be silent before it is offline. A shorter silence
/// is a reconnect.
const CAMERA_OFFLINE_SECONDS: RangeInclusive<u32> = MIN_CAMERA_OFFLINE_SECONDS..=86_400;
const DEFAULT_CAMERA_OFFLINE_SECONDS: u32 = 30;

/// How far behind an off-site copy may be. Footage is sent a chunk at a
/// time, so a healthy copy is up to a minute or so behind.
const REPLICATION_LAG_SECONDS: RangeInclusive<u32> = MIN_REPLICATION_LAG_SECONDS..=30 * 86_400;
const DEFAULT_REPLICATION_LAG_SECONDS: u32 = 3_600;

/// `given`, or `default` when absent, if it is in `allowed`.
fn threshold(
    field: &str,
    given: Option<u32>,
    allowed: RangeInclusive<u32>,
    default: u32,
) -> Result<u32, ApiError> {
    let seconds = given.unwrap_or(default);
    if allowed.contains(&seconds) {
        return Ok(seconds);
    }
    Err(ApiError::BadRequest(format!(
        "{field} must be between {} and {}",
        allowed.start(),
        allowed.end()
    )))
}

/// What `/alerts/rules/{rule_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct RulePath {
    pub rule_id: Uuid,
}

/// `input` checked and filled in with its defaults, as the fields of a rule
/// owned by `caller`.
async fn validate(
    api: &ApiContext,
    caller: &Principal,
    input: AlertRuleInput,
) -> Result<falcon_core::AlertRule, ApiError> {
    let mut cameras: Vec<CameraId> = input
        .cameras
        .unwrap_or_default()
        .into_iter()
        .map(CameraId::from_uuid)
        .collect();
    cameras.sort();
    cameras.dedup();
    for &camera in &cameras {
        require_camera(caller, camera)?;
        if api.repositories.cameras.get(camera).await?.is_none() {
            return Err(ApiError::NotFound("camera not found".into()));
        }
    }
    let mut camera_groups: Vec<CameraGroupId> = input
        .camera_groups
        .unwrap_or_default()
        .into_iter()
        .map(CameraGroupId::from_uuid)
        .collect();
    camera_groups.sort();
    camera_groups.dedup();
    if camera_groups.len() > MAX_GROUPS {
        return Err(ApiError::BadRequest(format!(
            "camera_groups holds at most {MAX_GROUPS} groups"
        )));
    }
    for &group in &camera_groups {
        load_visible(api, caller, group).await?;
    }
    let mut triggers: Vec<falcon_core::AlertTrigger> = input
        .triggers
        .unwrap_or_else(|| vec![AlertTrigger::ReviewItem])
        .into_iter()
        .map(Into::into)
        .collect();
    triggers.sort();
    triggers.dedup();
    if triggers.is_empty() {
        return Err(ApiError::BadRequest(
            "triggers needs at least one value".into(),
        ));
    }
    let camera_offline_seconds = threshold(
        "camera_offline_seconds",
        input.camera_offline_seconds,
        CAMERA_OFFLINE_SECONDS,
        DEFAULT_CAMERA_OFFLINE_SECONDS,
    )?;
    let replication_lag_seconds = threshold(
        "replication_lag_seconds",
        input.replication_lag_seconds,
        REPLICATION_LAG_SECONDS,
        DEFAULT_REPLICATION_LAG_SECONDS,
    )?;
    let mut severities: Vec<falcon_core::ReviewSeverity> = input
        .severities
        .unwrap_or_else(|| vec![ReviewSeverity::Alert])
        .into_iter()
        .map(Into::into)
        .collect();
    severities.sort_by_key(|s| s.as_str());
    severities.dedup();
    if severities.is_empty() {
        return Err(ApiError::BadRequest(
            "severities needs at least one value".into(),
        ));
    }
    let mut modes: Vec<falcon_core::ArmingMode> = input
        .arming_modes
        .unwrap_or_else(|| vec![ArmingMode::Away])
        .into_iter()
        .map(Into::into)
        .collect();
    modes.sort();
    modes.dedup();
    if modes.is_empty() || modes.contains(&falcon_core::ArmingMode::Off) {
        return Err(ApiError::BadRequest(
            "arming_modes needs home, away or both; a rule is not armed for off".into(),
        ));
    }
    let cooldown_seconds = input.cooldown_seconds.unwrap_or(DEFAULT_COOLDOWN_SECONDS);
    if cooldown_seconds > MAX_COOLDOWN_SECONDS {
        return Err(ApiError::BadRequest(format!(
            "cooldown_seconds must be at most {MAX_COOLDOWN_SECONDS}"
        )));
    }
    let quiet_hours = match input.quiet_hours {
        Some(q) => Some(falcon_core::QuietHours {
            start_minute: minute("quiet_hours.start_minute", q.start_minute)?,
            end_minute: minute("quiet_hours.end_minute", q.end_minute)?,
            utc_offset_minutes: offset(q.utc_offset_minutes)?,
        }),
        None => None,
    };
    let now = Timestamp::now();
    Ok(falcon_core::AlertRule {
        id: AlertRuleId::new(),
        user_id: account(caller)?,
        name: name("name", &input.name)?,
        enabled: input.enabled.unwrap_or(true),
        triggers,
        cameras,
        camera_groups,
        labels: names("labels", input.labels)?,
        zones: names("zones", input.zones)?,
        severities,
        arming_modes: modes,
        faults_follow_arming: input.faults_follow_arming.unwrap_or(false),
        camera_offline_seconds,
        replication_lag_seconds,
        cooldown_seconds,
        quiet_hours,
        created_at: now,
        updated_at: now,
    })
}

/// The caller's rule `id`; any other answers 404.
async fn owned(
    api: &ApiContext,
    user: UserId,
    id: Uuid,
) -> Result<falcon_core::AlertRule, ApiError> {
    api.repositories
        .alert_rules
        .get(AlertRuleId::from_uuid(id))
        .await?
        .filter(|r| r.user_id == user)
        .ok_or_else(|| ApiError::NotFound("alert rule not found".into()))
}

/// Lists the caller's alert rules, oldest first: the order in which they
/// are tried, the first match deciding.
#[kynos::get("/alerts/rules")]
pub(crate) async fn list_alert_rules(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<Vec<AlertRule>>, ApiError> {
    let caller = principal(caller.into_inner());
    let rules = api
        .repositories
        .alert_rules
        .list_for_user(account(&caller)?)
        .await?;
    let groups = visible_groups(&api, &caller).await?;
    Ok(Json(
        rules
            .into_iter()
            .map(|r| present(&caller, &groups, r))
            .collect(),
    ))
}

/// The camera groups `caller` may see now: those that exist and, for a
/// caller restricted to its grants, hold a camera it is granted.
async fn visible_groups(
    api: &ApiContext,
    caller: &Principal,
) -> Result<HashSet<CameraGroupId>, ApiError> {
    Ok(api
        .repositories
        .camera_groups
        .list()
        .await?
        .into_iter()
        .filter_map(|g| visible(caller, g))
        .map(|g| g.id)
        .collect())
}

/// `rule` as `caller` may see it: only the cameras they are granted now
/// (adr/0039) and the groups in `groups`, from [`visible_groups`].
fn present(
    caller: &Principal,
    groups: &HashSet<CameraGroupId>,
    rule: falcon_core::AlertRule,
) -> AlertRule {
    AlertRule::present(rule, |c| caller.cameras.allows(c), |g| groups.contains(&g))
}

/// Creates an alert rule for the caller.
#[kynos::post("/alerts/rules")]
pub(crate) async fn create_alert_rule(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(body): Json<AlertRuleInput>,
) -> Result<Created<Json<AlertRule>>, ApiError> {
    let caller = principal(caller.into_inner());
    let rule = validate(&api, &caller, body).await?;
    let held = api
        .repositories
        .alert_rules
        .list_for_user(rule.user_id)
        .await?
        .len();
    if held >= MAX_RULES {
        return Err(ApiError::Conflict(format!(
            "an account holds at most {MAX_RULES} alert rules"
        )));
    }
    api.repositories.alert_rules.create(&rule).await?;
    record_audit(
        &api,
        &caller,
        "alert_rule.create",
        "alert_rule",
        Some(rule.id.to_string()),
    )
    .await;
    let location = format!(
        "{PREFIX}{}",
        get_alert_rule::relative_uri(RulePath {
            rule_id: rule.id.as_uuid(),
        })
    )
    .parse::<http::Uri>()
    .map_err(|e| ApiError::internal("alert rule location", &e))?;
    let groups = visible_groups(&api, &caller).await?;
    Ok(Created::at(location, Json(present(&caller, &groups, rule))))
}

/// One of the caller's alert rules.
#[kynos::get("/alerts/rules/{rule_id}")]
pub(crate) async fn get_alert_rule(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<RulePath>,
) -> Result<Json<AlertRule>, ApiError> {
    let caller = principal(caller.into_inner());
    let rule = owned(&api, account(&caller)?, path.rule_id).await?;
    let groups = visible_groups(&api, &caller).await?;
    Ok(Json(present(&caller, &groups, rule)))
}

/// Replaces one of the caller's alert rules. Its cooldown carries on from
/// the notifications it already raised.
#[kynos::put("/alerts/rules/{rule_id}")]
pub(crate) async fn update_alert_rule(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<RulePath>,
    Json(body): Json<AlertRuleInput>,
) -> Result<Json<AlertRule>, ApiError> {
    let caller = principal(caller.into_inner());
    let existing = owned(&api, account(&caller)?, path.rule_id).await?;
    let rule = falcon_core::AlertRule {
        id: existing.id,
        created_at: existing.created_at,
        ..validate(&api, &caller, body).await?
    };
    api.repositories.alert_rules.update(&rule).await?;
    record_audit(
        &api,
        &caller,
        "alert_rule.update",
        "alert_rule",
        Some(rule.id.to_string()),
    )
    .await;
    let groups = visible_groups(&api, &caller).await?;
    Ok(Json(present(&caller, &groups, rule)))
}

/// Deletes one of the caller's alert rules. The notifications it raised
/// stay.
#[kynos::delete("/alerts/rules/{rule_id}")]
pub(crate) async fn delete_alert_rule(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<RulePath>,
) -> Result<NoContent, ApiError> {
    let caller = principal(caller.into_inner());
    let rule = owned(&api, account(&caller)?, path.rule_id).await?;
    api.repositories.alert_rules.delete(rule.id).await?;
    record_audit(
        &api,
        &caller,
        "alert_rule.delete",
        "alert_rule",
        Some(rule.id.to_string()),
    )
    .await;
    Ok(NoContent)
}
