//! The request that tells one browser (adr/0094).

use falcon_core::{AlertNotification, PushKeys};
use serde::Serialize;

use super::{DueDelivery, HttpSender, Outcome, Timestamp, Url, to_body};
use crate::web_push::{Subscription, encrypt};

/// A message in the form of Declarative Web Push: WebKit shows it with no
/// code of the app's running, and the service worker shows it elsewhere.
#[derive(Debug, Serialize)]
struct Message<'a> {
    /// The format's marker, always 8030.
    web_push: u16,
    notification: Shown<'a>,
}

#[derive(Debug, Serialize)]
struct Shown<'a> {
    title: &'a str,
    body: &'a str,
    /// Where a tap leads.
    navigate: String,
    /// One notification sent twice is shown once.
    tag: String,
    /// Every message must be shown, so in quiet hours it makes no sound.
    silent: bool,
}

/// The page of the web app at `app` a notification is about: the camera's
/// footage at that time, or the list of notifications.
fn page(app: &Url, n: &AlertNotification) -> String {
    let mut page = app.clone();
    page.set_query(None);
    page.set_fragment(None);
    match n.camera_id {
        Some(camera) => {
            page.set_path(&format!("/ui/playback/{camera}"));
            page.query_pairs_mut()
                .append_pair("at", &n.created_at.to_string());
        }
        None => page.set_path("/ui/notifications"),
    }
    page.into()
}

/// The message for `n`, before it is encrypted.
pub(super) fn message(app: &Url, n: &AlertNotification) -> Result<Vec<u8>, Outcome> {
    to_body(&Message {
        web_push: 8030,
        notification: Shown {
            title: &n.title,
            body: &n.body,
            navigate: page(app, n),
            tag: n.id.to_string(),
            silent: n.quiet,
        },
    })
}

/// What a push service's answer means: 404 and 410 are how it says that a
/// subscription has ended (RFC 8030, section 7.3).
pub(super) fn outcome(answer: Outcome) -> Outcome {
    match answer {
        Outcome::Reject(status) if status == "HTTP 404" || status == "HTTP 410" => Outcome::Gone,
        other => other,
    }
}

impl HttpSender {
    pub(super) async fn browser_request(
        &self,
        due: &DueDelivery,
        now: Timestamp,
    ) -> Result<reqwest::RequestBuilder, Outcome> {
        let refuse = |e: &dyn std::fmt::Display| Outcome::Reject(e.to_string());
        let browsers = self
            .browsers
            .as_ref()
            .ok_or_else(|| refuse(&"this server does not send to browsers"))?;
        let PushKeys { p256dh, auth } = due
            .channel
            .secret
            .as_deref()
            .and_then(PushKeys::from_secret)
            .ok_or_else(|| refuse(&"the subscription has no keys"))?;
        let subscription = Subscription {
            endpoint: due.channel.url.clone(),
            p256dh,
            auth,
        };
        // The master key may be readable again later.
        let key = browsers
            .keys
            .server_key()
            .await
            .map_err(|e| Outcome::Retry(format!("the server's push key: {e}")))?;
        let authorization = key
            .authorization(&subscription.endpoint, now)
            .map_err(|e| refuse(&e))?;
        let body = encrypt(&message(&browsers.app, &due.notification)?, &subscription)
            .map_err(|e| refuse(&e))?;
        Ok(self
            .client
            .post(&subscription.endpoint)
            .header(reqwest::header::AUTHORIZATION, authorization)
            .header(reqwest::header::CONTENT_ENCODING, "aes128gcm")
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header("TTL", "86400")
            .header(
                "Urgency",
                if due.notification.quiet {
                    "low"
                } else {
                    "high"
                },
            )
            .body(body))
    }
}
