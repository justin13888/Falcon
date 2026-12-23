//! Row codecs shared by the alerting repositories (adr/0071): JSON list
//! columns, ids, and the channel, notification and delivery rows the
//! notification repository and the outbox both read.

use std::str::FromStr;

use falcon_core::{
    AlertChannel, AlertChannelKind, AlertDelivery, AlertNotification, AlertTrigger, DeliveryState,
};
use jiff::Timestamp;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::DbError;
use crate::row::DbRow;
use crate::time::SqlTimestamp;

/// The `alert_channels` columns, in the order `create` binds them.
macro_rules! channel_columns {
    () => {
        "id, user_id, name, kind, url, secret, created_at"
    };
}
pub(crate) use channel_columns;

/// The `alert_notifications` columns, in the order `record` binds them.
macro_rules! notification_columns {
    () => {
        "id, user_id, rule_id, camera_id, review_item_id, title, body, labels_json, \
         zones_json, quiet, test, created_at, trigger_kind, fault_key"
    };
}
pub(crate) use notification_columns;

/// The `alert_deliveries` columns, in the order `record` binds them.
macro_rules! delivery_columns {
    () => {
        "id, notification_id, channel_id, state, attempts, next_attempt_at, last_error, \
         created_at, delivered_at"
    };
}
pub(crate) use delivery_columns;

pub(crate) fn invalid(entity: &'static str, what: &str, e: impl std::fmt::Display) -> DbError {
    DbError::InvalidRow {
        entity,
        source: format!("invalid {what}: {e}").into(),
    }
}

pub(crate) fn to_json<T: Serialize + ?Sized>(
    entity: &'static str,
    value: &T,
) -> Result<String, DbError> {
    serde_json::to_string(value).map_err(|e| invalid(entity, "list", e))
}

pub(crate) fn from_json<T: DeserializeOwned>(
    entity: &'static str,
    row: &impl DbRow,
    column: &str,
) -> Result<T, DbError> {
    let text: String = row.column(column)?;
    serde_json::from_str(&text).map_err(|e| invalid(entity, column, e))
}

/// Parse an id column.
pub(crate) fn id<T>(entity: &'static str, row: &impl DbRow, column: &str) -> Result<T, DbError>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    let text: String = row.column(column)?;
    text.parse().map_err(|e| invalid(entity, column, e))
}

/// Parse a nullable id column.
pub(crate) fn opt_id<T>(
    entity: &'static str,
    row: &impl DbRow,
    column: &str,
) -> Result<Option<T>, DbError>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    row.column::<Option<String>>(column)?
        .map(|text| text.parse().map_err(|e| invalid(entity, column, e)))
        .transpose()
}

pub(crate) fn ts(row: &impl DbRow, column: &str) -> Result<Timestamp, DbError> {
    Ok(row.column::<SqlTimestamp>(column)?.0)
}

pub(crate) fn opt_ts(row: &impl DbRow, column: &str) -> Result<Option<Timestamp>, DbError> {
    Ok(row.column::<Option<SqlTimestamp>>(column)?.map(|t| t.0))
}

/// A non-negative integer column that fits a `u32`.
pub(crate) fn count(entity: &'static str, row: &impl DbRow, column: &str) -> Result<u32, DbError> {
    let n: i64 = row.column(column)?;
    u32::try_from(n).map_err(|e| invalid(entity, column, e))
}

pub(crate) fn row_to_channel(row: &impl DbRow) -> Result<AlertChannel, DbError> {
    const E: &str = "alert_channel";
    let kind: String = row.column("kind")?;
    Ok(AlertChannel {
        id: id(E, row, "id")?,
        user_id: id(E, row, "user_id")?,
        name: row.column("name")?,
        kind: AlertChannelKind::parse(&kind).ok_or_else(|| invalid(E, "kind", &kind))?,
        url: row.column("url")?,
        secret: row.column("secret")?,
        created_at: ts(row, "created_at")?,
    })
}

pub(crate) fn row_to_notification(row: &impl DbRow) -> Result<AlertNotification, DbError> {
    const E: &str = "alert_notification";
    let trigger = row
        .column::<Option<String>>("trigger_kind")?
        .map(|t| AlertTrigger::parse(&t).ok_or_else(|| invalid(E, "trigger_kind", &t)))
        .transpose()?;
    Ok(AlertNotification {
        id: id(E, row, "id")?,
        user_id: id(E, row, "user_id")?,
        rule_id: opt_id(E, row, "rule_id")?,
        trigger,
        camera_id: opt_id(E, row, "camera_id")?,
        review_item_id: opt_id(E, row, "review_item_id")?,
        fault_key: row.column("fault_key")?,
        title: row.column("title")?,
        body: row.column("body")?,
        labels: from_json(E, row, "labels_json")?,
        zones: from_json(E, row, "zones_json")?,
        quiet: row.column("quiet")?,
        test: row.column("test")?,
        created_at: ts(row, "created_at")?,
    })
}

pub(crate) fn row_to_delivery(row: &impl DbRow) -> Result<AlertDelivery, DbError> {
    const E: &str = "alert_delivery";
    let state: String = row.column("state")?;
    Ok(AlertDelivery {
        id: id(E, row, "id")?,
        notification_id: id(E, row, "notification_id")?,
        channel_id: id(E, row, "channel_id")?,
        state: DeliveryState::parse(&state).ok_or_else(|| invalid(E, "state", &state))?,
        attempts: count(E, row, "attempts")?,
        next_attempt_at: ts(row, "next_attempt_at")?,
        last_error: row.column("last_error")?,
        created_at: ts(row, "created_at")?,
        delivered_at: opt_ts(row, "delivered_at")?,
    })
}
