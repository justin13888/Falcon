//! `/api/alerts` (adr/0004, adr/0072): the caller's alert rules, the
//! channels its notifications go to, the notifications raised, a test
//! notification, and the household's arming mode.
//!
//! Rules, channels and notifications belong to one account: another
//! user's answers 404, whatever the caller's role, and the development
//! principal, which has no account, is refused. A rule may name only
//! cameras its owner is granted (adr/0039) and camera groups its owner may
//! see (adr/0049).

mod arming;
mod channels;
mod notifications;
mod rules;

pub(crate) use arming::{get_arming, set_arming};
pub(crate) use channels::{
    create_alert_channel, delete_alert_channel, get_push_key, list_alert_channels,
};
pub(crate) use notifications::{get_alert_notification, list_alert_notifications, send_test_alert};
pub(crate) use rules::{
    create_alert_rule, delete_alert_rule, get_alert_rule, list_alert_rules, update_alert_rule,
};

use falcon_core::{MAX_UTC_OFFSET_MINUTES, MINUTES_PER_DAY};

use crate::error::ApiError;

/// The longest name, label or zone, in characters.
const MAX_TEXT: usize = 64;

/// The most labels or zones a rule lists, and transitions a schedule holds.
const MAX_ITEMS: usize = 32;

/// A trimmed name of 1 to 64 characters.
fn name(field: &str, value: &str) -> Result<String, ApiError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_TEXT {
        return Err(ApiError::BadRequest(format!(
            "{field} must be 1 to {MAX_TEXT} characters"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Each value trimmed and checked like a name, sorted, duplicates dropped.
fn names(field: &str, values: Option<Vec<String>>) -> Result<Vec<String>, ApiError> {
    let values = values.unwrap_or_default();
    if values.len() > MAX_ITEMS {
        return Err(ApiError::BadRequest(format!(
            "{field} holds at most {MAX_ITEMS} values"
        )));
    }
    let mut out = values
        .iter()
        .map(|v| name(field, v))
        .collect::<Result<Vec<_>, _>>()?;
    out.sort();
    out.dedup();
    Ok(out)
}

/// A minute after local midnight.
fn minute(field: &str, value: u16) -> Result<u16, ApiError> {
    if value < MINUTES_PER_DAY {
        Ok(value)
    } else {
        Err(ApiError::BadRequest(format!(
            "{field} must be 0 to {}",
            MINUTES_PER_DAY - 1
        )))
    }
}

/// An offset from UTC in minutes.
fn offset(value: i32) -> Result<i32, ApiError> {
    if value.abs() <= MAX_UTC_OFFSET_MINUTES {
        Ok(value)
    } else {
        Err(ApiError::BadRequest(format!(
            "utc_offset_minutes must be -{MAX_UTC_OFFSET_MINUTES} to {MAX_UTC_OFFSET_MINUTES}"
        )))
    }
}
