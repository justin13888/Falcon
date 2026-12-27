//! `/api/alerts/channels`: where the caller's notifications are delivered.

use std::sync::Arc;

use falcon_core::{AlertChannelId, AlertChannelKind as CoreKind, PushKeys};
use jiff::Timestamp;
use kynos::prelude::*;
use url::Url;
use uuid::Uuid;

use super::name;
use crate::auth::Permission;
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::routes::me::account;
use crate::routes::{PREFIX, record_audit};
use crate::security::{Caller, View, principal};
use crate::types::{AlertChannel, CreateAlertChannel, CreatedAlertChannel, PushKey};

/// The most channels one account holds.
pub(crate) const MAX_CHANNELS: usize = 16;

/// The longest channel URL, in characters.
const MAX_URL: usize = 2048;

/// What `/alerts/channels/{channel_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct ChannelPath {
    pub channel_id: Uuid,
}

/// An absolute `http` or `https` URL with a host.
fn endpoint(raw: &str) -> Result<Url, ApiError> {
    let bad = || ApiError::BadRequest("url must be an absolute http or https URL".into());
    if raw.chars().count() > MAX_URL {
        return Err(ApiError::BadRequest(format!(
            "url must be at most {MAX_URL} characters"
        )));
    }
    let url = Url::parse(raw.trim()).map_err(|_| bad())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(bad());
    }
    Ok(url)
}

/// Lists the caller's channels. Secrets are never listed.
#[kynos::get("/alerts/channels")]
pub(crate) async fn list_alert_channels(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<Vec<AlertChannel>>, ApiError> {
    let user = account(&principal(caller.into_inner()))?;
    let channels = api.repositories.alert_channels.list_for_user(user).await?;
    Ok(Json(channels.into_iter().map(AlertChannel::from).collect()))
}

/// The key a browser subscribes with (`applicationServerKey`), before it is
/// added as a `web_push` channel.
#[kynos::get("/alerts/push-key")]
pub(crate) async fn get_push_key(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<PushKey>, ApiError> {
    account(&principal(caller.into_inner()))?;
    let public_key = api.push.public_key().await.map_err(|e| {
        tracing::warn!(error = %e, "the Web Push key cannot be read or made");
        ApiError::Unavailable("the server's push key cannot be read; see its log".into())
    })?;
    Ok(Json(PushKey { public_key }))
}

/// Adds a channel for the caller's notifications: a browser's push
/// subscription, a UnifiedPush endpoint, or, with the `admin` permission, a
/// webhook. A webhook's signing secret is generated here and answered once.
/// A browser belongs to whoever added it last.
#[kynos::post("/alerts/channels")]
pub(crate) async fn create_alert_channel(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(body): Json<CreateAlertChannel>,
) -> Result<Created<Json<CreatedAlertChannel>>, ApiError> {
    let caller = principal(caller.into_inner());
    let user = account(&caller)?;
    let kind = CoreKind::from(body.kind);
    // The server POSTs to any URL a webhook names: only an administrator
    // may point it at one. A UnifiedPush endpoint comes from the user's
    // own distributor.
    if kind == CoreKind::Webhook && !caller.has(Permission::Admin) {
        return Err(ApiError::Forbidden(
            "a webhook channel needs the admin permission".into(),
        ));
    }
    let url: String = endpoint(&body.url)?.into();
    let secret = match (kind, body.keys) {
        (CoreKind::WebPush, Some(keys)) => {
            let keys = PushKeys {
                p256dh: keys.p256dh,
                auth: keys.auth,
            };
            // Nor may a viewer aim the server at an address of their own by
            // calling it a browser's.
            if let Some(why) = api.push.refusal(&url, &keys) {
                return Err(ApiError::BadRequest(why));
            }
            Some(keys.to_secret())
        }
        (CoreKind::WebPush, None) => {
            return Err(ApiError::BadRequest("web_push needs keys".into()));
        }
        (_, Some(_)) => {
            return Err(ApiError::BadRequest("keys are for web_push alone".into()));
        }
        (CoreKind::Webhook, None) => Some(hex::encode(rand::random::<[u8; 32]>())),
        (CoreKind::UnifiedPush, None) => None,
    };
    let channel = falcon_core::AlertChannel {
        id: AlertChannelId::new(),
        user_id: user,
        name: name("name", &body.name)?,
        kind,
        url,
        secret,
        created_at: Timestamp::now(),
    };
    let held = api
        .repositories
        .alert_channels
        .list_for_user(user)
        .await?
        .iter()
        .filter(|held| held.kind != kind || kind != CoreKind::WebPush || held.url != channel.url)
        .count();
    if held >= MAX_CHANNELS {
        return Err(ApiError::Conflict(format!(
            "an account holds at most {MAX_CHANNELS} alert channels"
        )));
    }
    if kind == CoreKind::WebPush {
        api.repositories
            .alert_channels
            .release(kind, &channel.url)
            .await?;
    }
    api.repositories.alert_channels.create(&channel).await?;
    record_audit(
        &api,
        &caller,
        "alert_channel.create",
        "alert_channel",
        Some(channel.id.to_string()),
    )
    .await;
    let location = format!(
        "{PREFIX}{}",
        delete_alert_channel::relative_uri(ChannelPath {
            channel_id: channel.id.as_uuid(),
        })
    )
    .parse::<http::Uri>()
    .map_err(|e| ApiError::internal("alert channel location", &e))?;
    let secret = channel.secret.clone().filter(|_| kind == CoreKind::Webhook);
    Ok(Created::at(
        location,
        Json(CreatedAlertChannel {
            channel: channel.into(),
            secret,
        }),
    ))
}

/// Removes one of the caller's channels, with its pending deliveries.
#[kynos::delete("/alerts/channels/{channel_id}")]
pub(crate) async fn delete_alert_channel(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ChannelPath>,
) -> Result<NoContent, ApiError> {
    let caller = principal(caller.into_inner());
    let user = account(&caller)?;
    let id = AlertChannelId::from_uuid(path.channel_id);
    match api.repositories.alert_channels.get(id).await? {
        Some(c) if c.user_id == user => {}
        _ => return Err(ApiError::NotFound("alert channel not found".into())),
    }
    api.repositories.alert_channels.delete(id).await?;
    record_audit(
        &api,
        &caller,
        "alert_channel.delete",
        "alert_channel",
        Some(id.to_string()),
    )
    .await;
    Ok(NoContent)
}
