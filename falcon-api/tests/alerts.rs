//! `/api/alerts` (adr/0072): rules, channels, notifications, the test
//! notification and arming, each owned by one account and bounded by its
//! camera grants (adr/0039).

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use falcon_core::{
    AlertNotification, AlertNotificationId, AlertTrigger, CameraId, EventPayload, ReviewItemId,
};
use falcon_db::Role;
use futures::StreamExt as _;
use jiff::Timestamp;
use serde_json::{Value, json};
use support::{ADMIN, Harness, OPERATOR, VIEWER};

async fn create_rule(h: &Harness, token: &str, body: Value) -> Value {
    let res = h
        .client
        .post("/api/alerts/rules")
        .bearer(token)
        .json(&body)
        .send()
        .await;
    res.assert_status(201);
    res.json()
}

fn status(res: &kynos::test::TestResponse) -> u16 {
    res.status().as_u16()
}

/// A rule takes its defaults, is listed, read, replaced and deleted by its
/// owner, and is invisible to everyone else, administrators included.
#[tokio::test]
async fn rules_belong_to_their_owner() {
    let h = Harness::new().await;
    let rule = create_rule(&h, VIEWER, json!({ "name": "  Porch  " })).await;
    assert_eq!(rule["name"], "Porch");
    assert_eq!(rule["enabled"], true);
    assert_eq!(rule["severities"], json!(["alert"]));
    assert_eq!(rule["arming_modes"], json!(["away"]));
    assert_eq!(rule["cooldown_seconds"], 60);
    assert_eq!(rule["triggers"], json!(["review_item"]));
    assert_eq!(rule["faults_follow_arming"], false);
    assert_eq!(rule["camera_offline_seconds"], 30);
    assert_eq!(rule["replication_lag_seconds"], 3_600);
    assert_eq!(rule["cameras"], json!([]));
    let id = rule["id"].as_str().unwrap();
    let path = format!("/api/alerts/rules/{id}");

    let listed: Value = h
        .client
        .get("/api/alerts/rules")
        .bearer(VIEWER)
        .send()
        .await
        .json();
    assert_eq!(listed, json!([rule]));
    let got = h.client.get(&path).bearer(VIEWER).send().await;
    got.assert_status(200);

    let res = h
        .client
        .put(&path)
        .bearer(VIEWER)
        .json(&json!({
            "name": "Night",
            "labels": ["person", "car", "person"],
            "zones": ["yard"],
            "severities": ["alert", "detection"],
            "arming_modes": ["home", "away"],
            "triggers": ["replication_lag", "camera_offline", "camera_online", "recording_gap",
                         "storage_failure", "footage_evicted", "camera_offline"],
            "faults_follow_arming": true,
            "camera_offline_seconds": 10,
            "replication_lag_seconds": 2_592_000,
            "cooldown_seconds": 0,
            "quiet_hours": { "start_minute": 1320, "end_minute": 420, "utc_offset_minutes": -300 },
        }))
        .send()
        .await;
    res.assert_status(200);
    let updated: Value = res.json();
    assert_eq!(updated["id"], rule["id"]);
    assert_eq!(
        updated["triggers"],
        json!([
            "camera_offline",
            "camera_online",
            "recording_gap",
            "storage_failure",
            "footage_evicted",
            "replication_lag"
        ])
    );
    assert_eq!(updated["faults_follow_arming"], true);
    assert_eq!(updated["camera_offline_seconds"], 10);
    assert_eq!(updated["replication_lag_seconds"], 2_592_000);
    assert_eq!(updated["created_at"], rule["created_at"]);
    assert_eq!(updated["labels"], json!(["car", "person"]));
    assert_eq!(updated["arming_modes"], json!(["home", "away"]));
    assert_eq!(updated["quiet_hours"]["start_minute"], 1320);

    for other in [ADMIN, OPERATOR] {
        assert_eq!(status(&h.client.get(&path).bearer(other).send().await), 404);
        assert_eq!(
            status(&h.client.delete(&path).bearer(other).send().await),
            404
        );
        let listed: Value = h
            .client
            .get("/api/alerts/rules")
            .bearer(other)
            .send()
            .await
            .json();
        assert_eq!(listed, json!([]));
    }
    h.client
        .delete(&path)
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(204);
    assert_eq!(
        status(&h.client.get(&path).bearer(VIEWER).send().await),
        404
    );
}

/// A rule may name only cameras its owner is granted and that exist; an
/// ungranted camera answers 404, like reading it would.
#[tokio::test]
async fn a_rule_names_only_granted_cameras() {
    let h = Harness::new().await;
    let (mine, theirs) = (h.camera("mine").await, h.camera("theirs").await);
    let (user, token) = h.account("nora", Role::Viewer).await;
    h.grant(user, &[mine]).await;

    let rule = create_rule(
        &h,
        &token,
        json!({ "name": "Mine", "cameras": [mine.as_uuid()] }),
    )
    .await;
    assert_eq!(rule["cameras"], json!([mine.as_uuid()]));
    for camera in [theirs, CameraId::new()] {
        let res = h
            .client
            .post("/api/alerts/rules")
            .bearer(&token)
            .json(&json!({ "name": "No", "cameras": [camera.as_uuid()] }))
            .send()
            .await;
        res.assert_status(404);
    }
}

/// A rule is presented with only the cameras its owner is still granted:
/// once a grant is revoked, neither the list nor the rule itself names
/// that camera (adr/0039), and it reappears when the grant returns.
#[tokio::test]
async fn a_rule_hides_cameras_whose_grant_was_revoked() {
    let h = Harness::new().await;
    let (kept, revoked) = (h.camera("kept").await, h.camera("revoked").await);
    let (user, token) = h.account("nora", Role::Viewer).await;
    h.grant(user, &[kept, revoked]).await;
    let rule = create_rule(
        &h,
        &token,
        json!({ "name": "Both", "cameras": [kept.as_uuid(), revoked.as_uuid()] }),
    )
    .await;
    let path = format!("/api/alerts/rules/{}", rule["id"].as_str().unwrap());

    h.grant(user, &[kept]).await;
    let listed: Value = h
        .client
        .get("/api/alerts/rules")
        .bearer(&token)
        .send()
        .await
        .json();
    assert_eq!(listed[0]["cameras"], json!([kept.as_uuid()]));
    let got: Value = h.client.get(&path).bearer(&token).send().await.json();
    assert_eq!(got["cameras"], json!([kept.as_uuid()]));
    assert_eq!(got["withheld_cameras"], 1);

    h.grant(user, &[kept, revoked]).await;
    let got: Value = h.client.get(&path).bearer(&token).send().await.json();
    let mut both = vec![kept.as_uuid(), revoked.as_uuid()];
    both.sort();
    assert_eq!(got["cameras"], json!(both));
}

/// A rule may name camera groups its owner may see (adr/0049); one it may
/// not see, or an unknown one, is a 404. A group deleted since is withheld
/// from the rule as it is listed, and counted.
#[tokio::test]
async fn a_rule_names_camera_groups_its_owner_may_see() {
    let h = Harness::new().await;
    let (mine, theirs) = (h.camera("mine").await, h.camera("theirs").await);
    let group = |name: &'static str, cameras: Vec<CameraId>| {
        let h = &h;
        async move {
            let res = h
                .client
                .post("/api/camera-groups")
                .bearer(ADMIN)
                .json(&json!({ "name": name, "camera_ids": cameras }))
                .send()
                .await;
            res.assert_status(201);
            res.json::<Value>()["id"].as_str().unwrap().to_owned()
        }
    };
    let (outside, hidden) = (
        group("Outside", vec![mine, theirs]).await,
        group("Hidden", vec![theirs]).await,
    );
    let (user, token) = h.account("nora", Role::Viewer).await;
    h.grant(user, &[mine]).await;

    let rule = create_rule(
        &h,
        &token,
        json!({ "name": "Outside", "camera_groups": [outside, outside] }),
    )
    .await;
    assert_eq!(rule["camera_groups"], json!([outside]));
    assert_eq!(rule["withheld_camera_groups"], 0);
    assert_eq!(rule["cameras"], json!([]));
    for groups in [json!([hidden]), json!([falcon_core::CameraGroupId::new()])] {
        let res = h
            .client
            .post("/api/alerts/rules")
            .bearer(&token)
            .json(&json!({ "name": "No", "camera_groups": groups }))
            .send()
            .await;
        assert_eq!(status(&res), 404, "{groups}");
    }

    h.client
        .delete(&format!("/api/camera-groups/{outside}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    let got: Value = h
        .client
        .get(&format!(
            "/api/alerts/rules/{}",
            rule["id"].as_str().unwrap()
        ))
        .bearer(&token)
        .send()
        .await
        .json();
    assert_eq!(got["camera_groups"], json!([]));
    assert_eq!(got["withheld_camera_groups"], 1);
    h.client.assert_conformance();
}

/// Invalid rules are refused with 400 before anything is stored.
#[tokio::test]
async fn invalid_rules_are_refused() {
    let h = Harness::new().await;
    for body in [
        json!({ "name": "" }),
        json!({ "name": "x".repeat(65) }),
        json!({ "name": "r", "severities": [] }),
        json!({ "name": "r", "arming_modes": [] }),
        json!({ "name": "r", "arming_modes": ["off"] }),
        json!({ "name": "r", "cooldown_seconds": 86_401 }),
        json!({ "name": "r", "triggers": [] }),
        json!({ "name": "r", "camera_offline_seconds": 9 }),
        json!({ "name": "r", "camera_offline_seconds": 86_401 }),
        json!({ "name": "r", "replication_lag_seconds": 59 }),
        json!({ "name": "r", "replication_lag_seconds": 2_592_001 }),
        json!({ "name": "r", "labels": [" "] }),
        json!({ "name": "r", "zones": vec!["z"; 33] }),
        json!({ "name": "r", "camera_groups": (0..33).map(|_| falcon_core::CameraGroupId::new()).collect::<Vec<_>>() }),
        json!({ "name": "r", "quiet_hours": { "start_minute": 1440, "end_minute": 0, "utc_offset_minutes": 0 } }),
        json!({ "name": "r", "quiet_hours": { "start_minute": 0, "end_minute": 60, "utc_offset_minutes": 1081 } }),
    ] {
        let res = h
            .client
            .post("/api/alerts/rules")
            .bearer(VIEWER)
            .json(&body)
            .send()
            .await;
        assert_eq!(status(&res), 400, "{body}");
    }
    let listed: Value = h
        .client
        .get("/api/alerts/rules")
        .bearer(VIEWER)
        .send()
        .await
        .json();
    assert_eq!(listed, json!([]));
}

/// Anyone may add a UnifiedPush endpoint; a webhook needs an
/// administrator, and only its creation answers the signing secret.
#[tokio::test]
async fn channels_guard_webhooks_and_show_secrets_once() {
    let h = Harness::new().await;
    let push = h
        .client
        .post("/api/alerts/channels")
        .bearer(VIEWER)
        .json(&json!({ "name": "Phone", "kind": "unified_push", "url": "https://ntfy.example/up123" }))
        .send()
        .await;
    push.assert_status(201);
    let push: Value = push.json();
    assert_eq!(push["secret"], Value::Null);
    assert_eq!(push["channel"]["kind"], "unified_push");

    let refused = h
        .client
        .post("/api/alerts/channels")
        .bearer(VIEWER)
        .json(&json!({ "name": "Hook", "kind": "webhook", "url": "https://hooks.example/x" }))
        .send()
        .await;
    refused.assert_status(403);

    let hook = h
        .client
        .post("/api/alerts/channels")
        .bearer(ADMIN)
        .json(&json!({ "name": "Hook", "kind": "webhook", "url": "https://hooks.example/x" }))
        .send()
        .await;
    hook.assert_status(201);
    let hook: Value = hook.json();
    assert_eq!(hook["secret"].as_str().unwrap().len(), 64);
    let listed: Value = h
        .client
        .get("/api/alerts/channels")
        .bearer(ADMIN)
        .send()
        .await
        .json();
    assert_eq!(listed, json!([hook["channel"]]));
    assert!(
        !listed
            .to_string()
            .contains(hook["secret"].as_str().unwrap())
    );

    for url in ["ftp://x.example/", "not a url", "https://", "/relative"] {
        let res = h
            .client
            .post("/api/alerts/channels")
            .bearer(VIEWER)
            .json(&json!({ "name": "Bad", "kind": "unified_push", "url": url }))
            .send()
            .await;
        assert_eq!(status(&res), 400, "{url}");
    }

    let other = format!(
        "/api/alerts/channels/{}",
        push["channel"]["id"].as_str().unwrap()
    );
    assert_eq!(
        status(&h.client.delete(&other).bearer(ADMIN).send().await),
        404
    );
    h.client
        .delete(&other)
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(204);
}

/// The test endpoint records a test notification for the caller, queues a
/// delivery to each of its channels, and publishes it for the event
/// stream.
#[tokio::test]
async fn a_test_notification_reaches_every_channel() {
    let h = Harness::new().await;
    let channel: Value = h
        .client
        .post("/api/alerts/channels")
        .bearer(VIEWER)
        .json(&json!({ "name": "Phone", "kind": "unified_push", "url": "https://ntfy.example/up" }))
        .send()
        .await
        .json();
    let mut events = h.infra.bus.subscribe();
    let res = h
        .client
        .post("/api/alerts/test")
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(200);
    let sent: Value = res.json();
    assert_eq!(sent["test"], true);
    assert_eq!(sent["rule_id"], Value::Null);

    let published = loop {
        if let EventPayload::AlertNotification(n) = events.next().await.unwrap().payload {
            break n;
        }
    };
    assert_eq!(published.id.as_uuid().to_string(), sent["id"]);

    let listed: Value = h
        .client
        .get("/api/alerts/notifications")
        .bearer(VIEWER)
        .send()
        .await
        .json();
    assert_eq!(listed, json!([sent]));
    let path = format!("/api/alerts/notifications/{}", sent["id"].as_str().unwrap());
    let detail: Value = h.client.get(&path).bearer(VIEWER).send().await.json();
    assert_eq!(detail["notification"], sent);
    let deliveries = detail["deliveries"].as_array().unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0]["channel_id"], channel["channel"]["id"]);
    assert_eq!(deliveries[0]["state"], "pending");
    assert_eq!(deliveries[0]["attempts"], 0);
    // Someone else's notification is not found.
    assert_eq!(status(&h.client.get(&path).bearer(ADMIN).send().await), 404);
}

/// A notification about a camera the caller is no longer granted is
/// withheld, from the list and when read.
#[tokio::test]
async fn notifications_respect_current_grants() {
    let h = Harness::new().await;
    let camera = h.camera("garage").await;
    let (user, token) = h.account("nora", Role::Viewer).await;
    let notification = |camera_id: Option<CameraId>| AlertNotification {
        id: AlertNotificationId::new(),
        user_id: user,
        rule_id: None,
        trigger: None,
        camera_id,
        review_item_id: camera_id.map(|_| ReviewItemId::new()),
        fault_key: None,
        title: "Person at garage".into(),
        body: "Rule".into(),
        labels: vec!["person".into()],
        zones: Vec::new(),
        quiet: false,
        test: false,
        created_at: Timestamp::now(),
    };
    let hidden = notification(Some(camera));
    // A store's fault concerns no camera, so everyone may read of it.
    let shown = AlertNotification {
        trigger: Some(AlertTrigger::StorageFailure),
        fault_key: Some("storage_failure:storage:writes:0".into()),
        ..notification(None)
    };
    for n in [&hidden, &shown] {
        assert!(
            h.infra
                .repos
                .alert_notifications
                .record(n, &[])
                .await
                .unwrap()
        );
    }
    let listed: Value = h
        .client
        .get("/api/alerts/notifications")
        .bearer(&token)
        .send()
        .await
        .json();
    let ids: Vec<_> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, [shown.id.as_uuid().to_string()]);
    assert_eq!(listed[0]["trigger"], "storage_failure");
    let path = format!("/api/alerts/notifications/{}", hidden.id.as_uuid());
    assert_eq!(
        status(&h.client.get(&path).bearer(&token).send().await),
        404
    );
    h.grant(user, &[camera]).await;
    h.client
        .get(&path)
        .bearer(&token)
        .send()
        .await
        .assert_status(200);
}

/// Arming starts away with no schedule; an operator sets it and a
/// schedule, a viewer may only read it, and invalid schedules are refused.
#[tokio::test]
async fn arming_is_read_by_viewers_and_set_by_operators() {
    let h = Harness::new().await;
    let initial: Value = h
        .client
        .get("/api/alerts/arming")
        .bearer(VIEWER)
        .send()
        .await
        .json();
    assert_eq!(initial["mode"], "away");
    assert_eq!(initial["effective_mode"], "away");
    assert_eq!(initial["schedule"], json!([]));

    let body = json!({
        "mode": "home",
        "utc_offset_minutes": 60,
        "schedule": [{ "days": ["monday", "friday"], "minute": 510, "mode": "away" }],
    });
    h.client
        .put("/api/alerts/arming")
        .bearer(VIEWER)
        .json(&body)
        .send()
        .await
        .assert_status(403);
    let res = h
        .client
        .put("/api/alerts/arming")
        .bearer(OPERATOR)
        .json(&body)
        .send()
        .await;
    res.assert_status(200);
    let set: Value = res.json();
    // Set by hand just now, so it holds until the next transition.
    assert_eq!(set["mode"], "home");
    assert_eq!(set["effective_mode"], "home");
    assert_eq!(set["utc_offset_minutes"], 60);
    assert_eq!(set["schedule"], body["schedule"]);

    // Absent fields keep what is stored.
    let res = h
        .client
        .put("/api/alerts/arming")
        .bearer(OPERATOR)
        .json(&json!({ "mode": "off" }))
        .send()
        .await;
    let kept: Value = res.json();
    assert_eq!(kept["effective_mode"], "off");
    assert_eq!(kept["schedule"], body["schedule"]);
    assert_eq!(kept["utc_offset_minutes"], 60);

    for bad in [
        json!({ "mode": "home", "utc_offset_minutes": 1081 }),
        json!({ "mode": "home", "schedule": [{ "days": [], "minute": 0, "mode": "away" }] }),
        json!({ "mode": "home", "schedule": [{ "days": ["sunday"], "minute": 1440, "mode": "away" }] }),
    ] {
        let res = h
            .client
            .put("/api/alerts/arming")
            .bearer(OPERATOR)
            .json(&bad)
            .send()
            .await;
        assert_eq!(status(&res), 400, "{bad}");
    }
}

/// A browser needs the server's key to subscribe, and what it gives back is
/// kept to its own push service and to whoever signed in there last.
#[tokio::test]
async fn a_browser_is_added_by_its_subscription() {
    use support::push::{KEY, SERVICE};

    let h = Harness::new().await;
    let key: Value = h
        .client
        .get("/api/alerts/push-key")
        .bearer(VIEWER)
        .send()
        .await
        .json();
    assert_eq!(key, json!({ "public_key": KEY }));

    let keys = json!({ "p256dh": "BCVx", "auth": "BTBZ" });
    let add = async |who: &str, kind: &str, url: &str, keys: Value| {
        let body = json!({ "name": "iPhone", "kind": kind, "url": url, "keys": keys });
        let request = h
            .client
            .post("/api/alerts/channels")
            .bearer(who)
            .json(&body);
        request.send().await
    };
    let phone = format!("{SERVICE}abc");
    add(VIEWER, "web_push", "https://10.0.0.5/", keys.clone())
        .await
        .assert_status(400);
    add(VIEWER, "web_push", &phone, Value::Null)
        .await
        .assert_status(400);
    add(
        VIEWER,
        "unified_push",
        "https://ntfy.example/up",
        keys.clone(),
    )
    .await
    .assert_status(400);

    let list = async |who: &str| -> Vec<Value> {
        let request = h.client.get("/api/alerts/channels").bearer(who);
        request.send().await.json()
    };
    // Subscribing again replaces the channel.
    for _ in 0..2 {
        let added = add(VIEWER, "web_push", &phone, keys.clone()).await;
        added.assert_status(201);
        let added: Value = added.json();
        assert_eq!(added["secret"], Value::Null, "the keys are not shown");
        assert_eq!(list(VIEWER).await, vec![added["channel"].clone()]);
    }
    // The same phone, handed to somebody else.
    add(ADMIN, "web_push", &phone, keys)
        .await
        .assert_status(201);
    assert!(list(VIEWER).await.is_empty());
    assert_eq!(list(ADMIN).await.len(), 1);
}
