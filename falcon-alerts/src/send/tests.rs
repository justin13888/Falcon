#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use falcon_core::{
    AlertChannel, AlertChannelId, AlertDelivery, AlertNotification, AlertNotificationId,
    DeliveryState, UserId,
};
use hmac::{Hmac, KeyInit, Mac as _};
use sha2::Sha256;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::signature::verify;

fn due(kind: AlertChannelKind, url: String) -> DueDelivery {
    let now = Timestamp::from_second(1_800_000_000).unwrap();
    let user = UserId::new();
    let notification = AlertNotification {
        id: AlertNotificationId::new(),
        user_id: user,
        rule_id: None,
        trigger: None,
        camera_id: Some(CameraId::new()),
        review_item_id: Some(ReviewItemId::new()),
        fault_key: None,
        title: "Person at Front".into(),
        body: "Porch".into(),
        labels: vec!["person".into()],
        zones: vec!["porch".into()],
        quiet: false,
        test: false,
        created_at: now,
    };
    let channel = AlertChannel {
        id: AlertChannelId::new(),
        user_id: user,
        name: "hook".into(),
        kind,
        url,
        secret: (kind == AlertChannelKind::Webhook).then(|| "topsecret".into()),
        created_at: now,
    };
    DueDelivery {
        delivery: AlertDelivery {
            id: AlertDeliveryId::new(),
            notification_id: notification.id,
            channel_id: channel.id,
            state: DeliveryState::Pending,
            attempts: 0,
            next_attempt_at: now,
            last_error: None,
            created_at: now,
            delivered_at: None,
        },
        channel,
        notification,
    }
}

/// The webhook arrives as JSON naming the event and delivery, signed with
/// the channel's secret: the signature checks out against an HMAC computed
/// here independently, and against the receiver-side `verify`.
#[tokio::test]
async fn a_webhook_is_signed_json() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .and(header("content-type", "application/json"))
        .and(header(EVENT_HEADER, WEBHOOK_EVENT))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let d = due(AlertChannelKind::Webhook, format!("{}/hook", server.uri()));
    let now = Timestamp::from_second(1_800_000_100).unwrap();
    let sender = HttpSender::new().unwrap();
    assert_eq!(sender.send(&d, now).await, Outcome::Delivered);

    let request = &server.received_requests().await.unwrap()[0];
    let body = &request.body;
    let payload: WebhookPayload = serde_json::from_slice(body).unwrap();
    assert_eq!(payload.event, WEBHOOK_EVENT);
    assert_eq!(payload.delivery_id, d.delivery.id);
    assert_eq!(payload.notification, d.notification);
    assert_eq!(
        request.headers[DELIVERY_HEADER].to_str().unwrap(),
        d.delivery.id.to_string()
    );
    let signature = request.headers[SIGNATURE_HEADER].to_str().unwrap();
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(b"topsecret").unwrap();
    mac.update(format!("{}.", now.as_second()).as_bytes());
    mac.update(body);
    let want = hex::encode(mac.finalize().into_bytes());
    assert_eq!(signature, format!("t={},v1={want}", now.as_second()));
    assert_eq!(
        verify(b"topsecret", signature, body, now.as_second(), 300),
        Ok(())
    );
}

/// A UnifiedPush message is the compact push payload, POSTed to the
/// endpoint as the distributor hands it to the phone.
#[tokio::test]
async fn a_unified_push_message_reaches_the_distributor() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/upAbc123"))
        .and(header("ttl", "86400"))
        .and(header("urgency", "high"))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&server)
        .await;
    let d = due(
        AlertChannelKind::UnifiedPush,
        format!("{}/upAbc123", server.uri()),
    );
    let sender = HttpSender::new().unwrap();
    let now = Timestamp::from_second(1_800_000_100).unwrap();
    assert_eq!(sender.send(&d, now).await, Outcome::Delivered);
    let request = &server.received_requests().await.unwrap()[0];
    let payload: PushPayload = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(payload, PushPayload::from(&d.notification));
    assert!(request.body.len() < 4096);
    assert!(!request.headers.contains_key(SIGNATURE_HEADER));
}

#[tokio::test]
async fn answers_classify_into_retry_or_reject() {
    for (status, want_retry) in [
        (500, true),
        (503, true),
        (429, true),
        (408, true),
        (404, false),
        (410, false),
        (400, false),
        (302, false),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status).insert_header("location", "http://127.0.0.1:9/"),
            )
            .mount(&server)
            .await;
        let d = due(AlertChannelKind::UnifiedPush, server.uri());
        let got = HttpSender::new()
            .unwrap()
            .send(&d, Timestamp::UNIX_EPOCH)
            .await;
        let want = if want_retry {
            Outcome::Retry(format!("HTTP {status}"))
        } else {
            Outcome::Reject(format!("HTTP {status}"))
        };
        assert_eq!(got, want);
    }
}

/// Nobody listening is worth a retry.
#[tokio::test]
async fn an_unreachable_endpoint_is_retried() {
    // Bound but never listened on: it refuses connections, and no other test
    // is given the port while this one runs.
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind(([127, 0, 0, 1], 0).into()).unwrap();
    let url = format!("http://{}/hook", closed.local_addr().unwrap());
    let d = due(AlertChannelKind::Webhook, url);
    let got = HttpSender::new()
        .unwrap()
        .send(&d, Timestamp::UNIX_EPOCH)
        .await;
    // "HTTP 503" would be a retry too, but from somebody who answered.
    assert!(
        matches!(&got, Outcome::Retry(why) if !why.starts_with("HTTP ")),
        "{got:?}"
    );
}

struct OneKey(Arc<crate::ServerKey>);

#[async_trait]
impl ServerKeySource for OneKey {
    async fn server_key(&self) -> Result<Arc<crate::ServerKey>, falcon_core::PortError> {
        Ok(self.0.clone())
    }
}

/// A sender to browsers, and a delivery to one.
fn to_a_browser(url: &str) -> (HttpSender, DueDelivery) {
    let key = crate::ServerKey::from_pkcs8(&crate::ServerKey::generate().unwrap()).unwrap();
    let app = Url::parse("https://nvr.example/").unwrap();
    let sender = HttpSender::new()
        .unwrap()
        .with_browsers(Arc::new(OneKey(Arc::new(key))), app);
    let mut due = due(AlertChannelKind::WebPush, url.to_owned());
    let keys = falcon_core::PushKeys {
        p256dh: "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4".into(),
        auth: "BTBZMqHH6r4Tts7J_aSIgg".into(),
    };
    due.channel.secret = Some(keys.to_secret());
    (sender, due)
}

#[tokio::test]
async fn a_browser_is_sent_a_signed_message_nobody_else_can_read() {
    let endpoint = "https://web.push.apple.com/QOabc";
    let (sender, mut due) = to_a_browser(endpoint);
    let now = due.delivery.created_at;
    for (quiet, urgency) in [(false, "high"), (true, "low")] {
        due.notification.quiet = quiet;
        let request = sender.browser_request(&due, now).await.unwrap();
        let request = request.build().unwrap();
        assert_eq!(request.url().as_str(), endpoint);
        let header = |name: &str| request.headers()[name].to_str().unwrap().to_owned();
        assert!(header("authorization").starts_with("vapid t="));
        assert_eq!(header("content-encoding"), "aes128gcm");
        assert_eq!(header("ttl"), "86400");
        assert_eq!(header("urgency"), urgency);
        let body = request.body().unwrap().as_bytes().unwrap();
        for seen in ["Front", "Porch", "nvr.example"] {
            let seen = seen.as_bytes();
            assert!(!body.windows(seen.len()).any(|w| w == seen));
        }
    }
}

#[test]
fn a_message_says_what_happened_and_leads_to_the_footage() {
    let (_, due) = to_a_browser("");
    let mut n = due.notification;
    let app = Url::parse("https://nvr.example/").unwrap();
    let read = |n: &AlertNotification| -> serde_json::Value {
        serde_json::from_slice(&browser::message(&app, n).unwrap()).unwrap()
    };
    let message = read(&n);
    assert_eq!(message["web_push"], 8030);
    let shown = &message["notification"];
    assert_eq!(shown["title"], "Person at Front");
    assert_eq!(shown["body"], "Porch");
    assert_eq!(shown["silent"], false);
    assert_eq!(shown["tag"], n.id.to_string());
    let leads = Url::parse(shown["navigate"].as_str().unwrap()).unwrap();
    assert_eq!(leads.origin(), app.origin());
    assert_eq!(
        leads.path(),
        format!("/ui/playback/{}", n.camera_id.unwrap())
    );
    let (_, at) = leads.query_pairs().find(|(k, _)| k == "at").unwrap();
    assert_eq!(at.parse::<Timestamp>().unwrap(), n.created_at);

    n.camera_id = None;
    n.quiet = true;
    let shown = &read(&n)["notification"];
    assert_eq!(shown["navigate"], "https://nvr.example/ui/notifications");
    assert_eq!(shown["silent"], true);
}

#[tokio::test]
async fn nothing_is_sent_to_a_browser_that_cannot_be() {
    let refused = |outcome: Outcome| matches!(outcome, Outcome::Reject(_));
    // Not even were such an address stored.
    let (sender, due) = to_a_browser("https://10.0.0.5/abc");
    assert!(refused(sender.send(&due, due.delivery.created_at).await));
    let (sender, mut due) = to_a_browser("https://web.push.apple.com/abc");
    due.channel.secret = None;
    assert!(refused(sender.send(&due, due.delivery.created_at).await));
}

#[test]
fn an_ended_subscription_is_gone_and_no_other_refusal_is() {
    let means = |status| browser::outcome(Outcome::of_status(status));
    assert_eq!(means(201), Outcome::Delivered);
    assert_eq!(means(404), Outcome::Gone);
    assert_eq!(means(410), Outcome::Gone);
    // A key or a clock of ours that is wrong ends no subscription.
    for status in [400, 401, 403, 413] {
        assert!(matches!(means(status), Outcome::Reject(_)), "{status}");
    }
    assert!(matches!(means(429), Outcome::Retry(_)));
}
