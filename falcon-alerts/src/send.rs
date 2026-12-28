//! Sending one delivery (adr/0072): a signed webhook POST, a UnifiedPush
//! POST to the user's self-hosted distributor or an encrypted message to a
//! browser's push service (adr/0094), and what its answer means for the
//! outbox.

mod browser;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use falcon_core::{
    AlertChannelKind, AlertDeliveryId, AlertNotification, AlertNotificationId, AlertTrigger,
    CameraId, DueDelivery, ReviewItemId,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::signature::{SIGNATURE_HEADER, sign};
use crate::web_push::ServerKeySource;

/// The webhook header naming the event, for receivers that take several.
pub const EVENT_HEADER: &str = "X-Falcon-Event";
/// The webhook header carrying the delivery id: the same on every retry
/// of one delivery, so a receiver can drop a repeat.
pub const DELIVERY_HEADER: &str = "X-Falcon-Delivery";
/// The webhook event name.
pub const WEBHOOK_EVENT: &str = "alert.notification";

/// How long one attempt may take, connecting included.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// What an attempt came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The receiver took it (2xx).
    Delivered,
    /// Worth trying again: the receiver was unreachable, timed out, was
    /// busy (408, 425, 429) or failed (5xx).
    Retry(String),
    /// Trying again would not help: any other answer, such as 404 or 410
    /// from a UnifiedPush endpoint the phone unregistered.
    Reject(String),
    /// The browser unsubscribed, or was uninstalled: its channel is to go.
    Gone,
}

impl Outcome {
    /// The outcome an HTTP status means.
    #[must_use]
    pub fn of_status(status: u16) -> Self {
        match status {
            200..=299 => Self::Delivered,
            408 | 425 | 429 | 500..=599 => Self::Retry(format!("HTTP {status}")),
            _ => Self::Reject(format!("HTTP {status}")),
        }
    }
}

/// Sends one due delivery.
#[async_trait]
pub trait Sender: Send + Sync + 'static {
    async fn send(&self, due: &DueDelivery, now: Timestamp) -> Outcome;
}

/// The body of a webhook request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookPayload {
    /// Always [`WEBHOOK_EVENT`].
    pub event: String,
    pub delivery_id: AlertDeliveryId,
    pub notification: AlertNotification,
}

/// The body of a UnifiedPush message: enough to show the notification,
/// with ids the app resolves over the API for anything more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushPayload {
    pub id: AlertNotificationId,
    pub trigger: Option<AlertTrigger>,
    pub title: String,
    pub body: String,
    pub camera_id: Option<CameraId>,
    pub review_item_id: Option<ReviewItemId>,
    pub quiet: bool,
    pub test: bool,
}

impl From<&AlertNotification> for PushPayload {
    fn from(n: &AlertNotification) -> Self {
        Self {
            id: n.id,
            trigger: n.trigger,
            title: n.title.clone(),
            body: n.body.clone(),
            camera_id: n.camera_id,
            review_item_id: n.review_item_id,
            quiet: n.quiet,
            test: n.test,
        }
    }
}

/// Sends over HTTP with reqwest. Redirects are not followed: a delivery
/// goes to the URL its owner configured and nowhere else.
#[derive(Debug, Clone)]
pub struct HttpSender {
    client: reqwest::Client,
    user_agent: String,
    browsers: Option<Browsers>,
}

/// What sending to browsers takes.
#[derive(Clone)]
struct Browsers {
    keys: Arc<dyn ServerKeySource>,
    /// Where a notification that is tapped leads.
    app: Url,
}

impl std::fmt::Debug for Browsers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Browsers")
            .field("app", &self.app.as_str())
            .finish_non_exhaustive()
    }
}

impl HttpSender {
    /// # Errors
    ///
    /// When the HTTP client cannot be built (no TLS roots).
    pub fn new() -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            user_agent: format!("Falcon/{}", falcon_core::VERSION),
            browsers: None,
        })
    }

    /// Send to browsers too, signed with the key `keys` holds. A
    /// notification leads to the web app at the origin `app`.
    #[must_use]
    pub fn with_browsers(mut self, keys: Arc<dyn ServerKeySource>, app: Url) -> Self {
        self.browsers = Some(Browsers { keys, app });
        self
    }

    async fn post(&self, request: reqwest::RequestBuilder) -> Outcome {
        match request
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .send()
            .await
        {
            Ok(response) => Outcome::of_status(response.status().as_u16()),
            Err(e) if e.is_builder() => Outcome::Reject(format!("invalid request: {e}")),
            Err(e) => Outcome::Retry(e.to_string()),
        }
    }
}

/// Serialize a payload, which holds only strings, ids, flags and times.
fn to_body<T: Serialize>(payload: &T) -> Result<Vec<u8>, Outcome> {
    serde_json::to_vec(payload).map_err(|e| Outcome::Reject(format!("unserializable: {e}")))
}

#[async_trait]
impl Sender for HttpSender {
    async fn send(&self, due: &DueDelivery, now: Timestamp) -> Outcome {
        let channel = &due.channel;
        match channel.kind {
            AlertChannelKind::Webhook => {
                let payload = WebhookPayload {
                    event: WEBHOOK_EVENT.to_owned(),
                    delivery_id: due.delivery.id,
                    notification: due.notification.clone(),
                };
                let body = match to_body(&payload) {
                    Ok(body) => body,
                    Err(outcome) => return outcome,
                };
                let secret = channel.secret.as_deref().unwrap_or_default();
                let signature = sign(secret.as_bytes(), now.as_second(), &body);
                let request = self
                    .client
                    .post(&channel.url)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .header(EVENT_HEADER, WEBHOOK_EVENT)
                    .header(DELIVERY_HEADER, due.delivery.id.to_string())
                    .header(SIGNATURE_HEADER, signature)
                    .body(body);
                self.post(request).await
            }
            AlertChannelKind::UnifiedPush => {
                let body = match to_body(&PushPayload::from(&due.notification)) {
                    Ok(body) => body,
                    Err(outcome) => return outcome,
                };
                // The distributor forwards the body to the phone as is.
                // `TTL` and `Urgency` are the Web Push headers UnifiedPush
                // servers read: keep it a day, wake the device.
                let request = self
                    .client
                    .post(&channel.url)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .header("TTL", "86400")
                    .header(
                        "Urgency",
                        if due.notification.quiet {
                            "low"
                        } else {
                            "high"
                        },
                    )
                    .body(body);
                self.post(request).await
            }
            AlertChannelKind::WebPush => match self.browser_request(due, now).await {
                Ok(request) => browser::outcome(self.post(request).await),
                Err(outcome) => outcome,
            },
        }
    }
}

#[cfg(test)]
mod tests;
