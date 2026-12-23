//! `/api/alerts/notifications` and `/api/alerts/test`: what the caller was
//! notified of, how each delivery went, and a test notification.

use std::sync::Arc;

use falcon_core::AlertNotificationId;
use kynos::prelude::*;
use uuid::Uuid;

use crate::auth::Principal;
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::routes::Page;
use crate::routes::me::account;
use crate::security::{Caller, View, principal};
use crate::types::{AlertDelivery, AlertNotification, AlertNotificationDetail};

/// What `/alerts/notifications/{notification_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct NotificationPath {
    pub notification_id: Uuid,
}

/// Whether `caller` may still see the camera `n` is about (adr/0039).
fn visible(caller: &Principal, n: &falcon_core::AlertNotification) -> bool {
    n.camera_id.is_none_or(|c| caller.cameras.allows(c))
}

/// Lists the caller's notifications, newest first. One about a camera the
/// caller is no longer granted is left out, so a page may hold fewer than
/// `limit`.
#[kynos::get("/alerts/notifications")]
pub(crate) async fn list_alert_notifications(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<AlertNotification>>, ApiError> {
    let caller = principal(caller.into_inner());
    let rows = api
        .repositories
        .alert_notifications
        .list_for_user(account(&caller)?, page.limit(), page.offset())
        .await?;
    Ok(Json(
        rows.into_iter()
            .filter(|n| visible(&caller, n))
            .map(AlertNotification::from)
            .collect(),
    ))
}

/// One of the caller's notifications, with each channel's delivery.
#[kynos::get("/alerts/notifications/{notification_id}")]
pub(crate) async fn get_alert_notification(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<NotificationPath>,
) -> Result<Json<AlertNotificationDetail>, ApiError> {
    let caller = principal(caller.into_inner());
    let user = account(&caller)?;
    let id = AlertNotificationId::from_uuid(path.notification_id);
    let notification = api
        .repositories
        .alert_notifications
        .get(id)
        .await?
        .filter(|n| n.user_id == user && visible(&caller, n))
        .ok_or_else(|| ApiError::NotFound("alert notification not found".into()))?;
    let deliveries = api.repositories.alert_notifications.deliveries(id).await?;
    Ok(Json(AlertNotificationDetail {
        notification: notification.into(),
        deliveries: deliveries.into_iter().map(AlertDelivery::from).collect(),
    }))
}

/// Sends the caller a test notification: recorded, streamed, and delivered
/// to every one of its channels like any other, outside quiet hours and
/// whatever the arming mode. Follow its deliveries at
/// `/api/alerts/notifications/{id}`.
#[kynos::post("/alerts/test")]
pub(crate) async fn send_test_alert(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<AlertNotification>, ApiError> {
    let user = account(&principal(caller.into_inner()))?;
    let notification = api
        .alerts
        .send_test(user)
        .await
        .map_err(|e| ApiError::internal("test notification", &e))?;
    Ok(Json(notification.into()))
}
