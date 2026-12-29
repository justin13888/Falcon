//! Local accounts, sessions, API tokens, OIDC sign-in, roles and per-camera
//! grants, enforced across the routes (adr/0005, adr/0103).

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use falcon_api::{
    AuthFailureReason, AuthRejection, AuthSettings, OidcClaims, PROBLEM_BASE, TokenVerifier,
};
use falcon_core::{
    AudioEventRow, CameraId, DetectionEventRow, EventId, RecordingId, ReviewItemId, ReviewItemRow,
    ReviewSeverity,
};
use falcon_db::{Role, UserChanges};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use support::{ADMIN, Harness, OPERATOR, Options, PASSWORD, VIEWER};

fn problem(slug: &str) -> String {
    format!("{PROBLEM_BASE}{slug}")
}

async fn login(h: &Harness, username: &str, password: &str, transport: &str) -> u16 {
    h.client
        .post("/api/auth/login")
        .json(&json!({ "username": username, "password": password, "transport": transport }))
        .send()
        .await
        .status()
        .as_u16()
}

async fn bearer_login(h: &Harness, username: &str) -> String {
    let res = h
        .client
        .post("/api/auth/login")
        .json(&json!({ "username": username, "password": PASSWORD, "transport": "bearer" }))
        .send()
        .await;
    res.assert_status(200);
    let body: Value = res.json();
    body["token"].as_str().unwrap().to_owned()
}

async fn audit_actions(h: &Harness) -> Vec<Value> {
    let res = h.client.get("/api/audit-log").bearer(ADMIN).send().await;
    res.assert_status(200);
    res.json()
}

fn detection(camera_id: CameraId) -> DetectionEventRow {
    DetectionEventRow {
        id: EventId::new(),
        camera_id,
        recording_id: None,
        segment_id: None,
        occurred_at: Timestamp::now(),
        label: "person".into(),
        confidence: 0.8,
        bbox: [0.0, 0.0, 0.5, 0.5],
        acknowledged_at: None,
        review_item_id: None,
        plate: None,
    }
}

// --- Sign-in ---------------------------------------------------------------

/// A bearer login returns a session token that authenticates; the cookie
/// login sets an HttpOnly, SameSite=Strict, Secure cookie and no token.
#[tokio::test]
async fn login_by_bearer_and_by_cookie() {
    let h = Harness::new().await;
    let token = bearer_login(&h, "Victor").await;
    assert!(token.starts_with("falcon_s_"));
    let me: Value = h.client.get("/api/me").bearer(&token).send().await.json();
    assert_eq!(me["username"], "victor");
    assert_eq!(me["credential"], "session");

    let res = h
        .client
        .post("/api/auth/login")
        .json(&json!({ "username": "victor", "password": PASSWORD }))
        .send()
        .await;
    res.assert_status(200);
    let body: Value = res.json();
    assert!(body["token"].is_null(), "a cookie login returns no token");
    let set = res.headers("set-cookie").join("\n");
    assert!(set.starts_with("falcon_session=falcon_s_"), "{set}");
    for attr in ["HttpOnly", "SameSite=Strict", "Secure", "Path=/"] {
        assert!(set.contains(attr), "{attr} missing: {set}");
    }
    let cookie = res
        .cookies()
        .into_iter()
        .find(|(n, _)| *n == "falcon_session")
        .map(|(_, v)| v.to_owned())
        .unwrap();
    let me: Value = h
        .client
        .get("/api/me")
        .cookie("falcon_session", &cookie)
        .send()
        .await
        .json();
    assert_eq!(me["username"], "victor");
    h.client.assert_conformance();
}

/// A wrong password, an unknown user and a disabled account all answer
/// the same 401.
#[tokio::test]
async fn failed_logins_are_uniform() {
    let h = Harness::new().await;
    let (id, _) = h.account("dora", Role::Viewer).await;
    let disable = UserChanges {
        disabled: Some(true),
        ..UserChanges::default()
    };
    h.infra
        .repos
        .users
        .update(id, &disable, Timestamp::now())
        .await
        .unwrap();
    for (user, pw) in [
        ("victor", "wrong password"),
        ("nobody", PASSWORD),
        ("dora", PASSWORD),
    ] {
        let res = h
            .client
            .post("/api/auth/login")
            .json(&json!({ "username": user, "password": pw }))
            .send()
            .await;
        res.assert_problem(401, &problem("invalid-credentials"));
        assert_eq!(
            res.problem().detail.as_deref(),
            Some("invalid username or password")
        );
    }
    h.client.assert_conformance();
}

/// Past `login_max_failures` inside the window, even the right password is
/// refused with 429 and `Retry-After`; other accounts are unaffected.
#[tokio::test]
async fn login_is_rate_limited_per_account() {
    let h = Harness::with(Options {
        settings: AuthSettings {
            login_max_failures: 3,
            login_window: Duration::from_secs(600),
            ..AuthSettings::default()
        },
        ..Options::default()
    })
    .await;
    for _ in 0..3 {
        assert_eq!(login(&h, "victor", "nope nope", "bearer").await, 401);
    }
    let res = h
        .client
        .post("/api/auth/login")
        .json(&json!({ "username": "victor", "password": PASSWORD }))
        .send()
        .await;
    res.assert_problem(429, &problem("throttled"));
    let retry: u64 = res.header("retry-after").unwrap().parse().unwrap();
    assert!((1..=600).contains(&retry), "{retry}");
    assert_eq!(login(&h, "olivia", PASSWORD, "bearer").await, 200);
    h.client.assert_conformance();
}

/// Guesses sent together are counted as they are admitted, not after their
/// password is checked, so one window admits no more wrong guesses than
/// `login_max_failures` however many are in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_guesses_never_exceed_the_limit() {
    let h = Harness::with(Options {
        settings: AuthSettings {
            login_max_failures: 2,
            login_window: Duration::from_secs(600),
            ..AuthSettings::default()
        },
        ..Options::default()
    })
    .await;
    let guesses = (0..8).map(|_| login(&h, "victor", "nope nope", "bearer"));
    let mut statuses = futures::future::join_all(guesses).await;
    statuses.sort_unstable();
    assert_eq!(statuses, [401, 401, 429, 429, 429, 429, 429, 429]);
}

/// Logout ends the session it was made with and clears the cookie.
#[tokio::test]
async fn logout_ends_the_session() {
    let h = Harness::new().await;
    let token = bearer_login(&h, "victor").await;
    let res = h
        .client
        .post("/api/auth/logout")
        .bearer(&token)
        .send()
        .await;
    res.assert_status(204);
    assert!(res.headers("set-cookie")[0].contains("Max-Age=0"));
    h.client
        .get("/api/me")
        .bearer(&token)
        .send()
        .await
        .assert_status(401);
    h.client.assert_conformance();
}

/// A cookie-authenticated unsafe request needs `X-Falcon-CSRF`; a safe
/// one does not, and a bearer token never does.
#[tokio::test]
async fn cookie_writes_need_the_csrf_header() {
    let h = Harness::new().await;
    let camera = h.camera("porch").await;
    let res = h
        .client
        .post("/api/auth/login")
        .json(&json!({ "username": "alice", "password": PASSWORD }))
        .send()
        .await;
    let cookie = res
        .cookies()
        .into_iter()
        .find(|(n, _)| *n == "falcon_session")
        .map(|(_, v)| v.to_owned())
        .unwrap();
    let path = format!("/api/cameras/{camera}");
    h.client
        .get(&path)
        .cookie("falcon_session", &cookie)
        .send()
        .await
        .assert_status(200);
    h.client
        .delete(&path)
        .cookie("falcon_session", &cookie)
        .send()
        .await
        .assert_status(403);
    h.client
        .delete(&path)
        .cookie("falcon_session", &cookie)
        .header("x-falcon-csrf", "1")
        .send()
        .await
        .assert_status(204);
    h.client.assert_conformance();
}

/// An expired session is refused.
#[tokio::test]
async fn an_expired_session_is_refused() {
    let h = Harness::new().await;
    let (id, token) = h.account("eve", Role::Viewer).await;
    for mut s in h.infra.repos.sessions.list_for_user(id).await.unwrap() {
        h.infra.repos.sessions.delete(s.id).await.unwrap();
        s.expires_at = Timestamp::now() - jiff::SignedDuration::from_secs(1);
        h.infra.repos.sessions.create(&s).await.unwrap();
    }
    h.client
        .get("/api/me")
        .bearer(&token)
        .send()
        .await
        .assert_status(401);
}

// --- Roles -----------------------------------------------------------------

/// Viewers read, operators also mark events, admins also configure.
#[tokio::test]
async fn roles_gate_operations() {
    let h = Harness::new().await;
    let camera = h.camera("porch").await;
    let event = detection(camera);
    h.infra.repos.detections.insert(&event).await.unwrap();
    let ack = format!("/api/detections/{}/acknowledge", event.id);
    h.client
        .post(&ack)
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(403);
    h.client
        .post(&ack)
        .bearer(OPERATOR)
        .send()
        .await
        .assert_status(204);
    for token in [VIEWER, OPERATOR] {
        h.client
            .get("/api/users")
            .bearer(token)
            .send()
            .await
            .assert_status(403);
        h.client
            .delete(&format!("/api/cameras/{camera}"))
            .bearer(token)
            .send()
            .await
            .assert_status(403);
    }
    h.client
        .get("/api/users")
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(200);
    h.client.assert_conformance();
}

// --- Per-camera grants -----------------------------------------------------

/// A limited account sees only granted cameras, on every route that names
/// or lists one; the rest are 404s or filtered out.
#[tokio::test]
async fn camera_grants_are_enforced_across_routes() {
    let h = Harness::new().await;
    let (mine, theirs) = (h.camera("mine").await, h.camera("theirs").await);
    let (id, token) = h.account("gina", Role::Operator).await;
    h.grant(id, &[mine]).await;
    let (my_event, their_event) = (detection(mine), detection(theirs));
    for e in [&my_event, &their_event] {
        h.infra.repos.detections.insert(e).await.unwrap();
    }

    let cameras: Vec<Value> = h
        .client
        .get("/api/cameras")
        .bearer(&token)
        .send()
        .await
        .json();
    assert_eq!(cameras.len(), 1);
    assert_eq!(cameras[0]["id"], mine.to_string());

    let get = |path: String| {
        let (h, token) = (&h, token.clone());
        async move {
            h.client
                .get(&path)
                .bearer(&token)
                .send()
                .await
                .status()
                .as_u16()
        }
    };
    assert_eq!(get(format!("/api/cameras/{mine}")).await, 200);
    for path in [
        format!("/api/cameras/{theirs}"),
        format!("/api/cameras/{theirs}/live"),
        format!("/api/cameras/{theirs}/recordings"),
        format!("/api/cameras/{theirs}/recording"),
        format!("/api/cameras/{theirs}/timeline?from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z"),
        format!("/api/cameras/{theirs}/activity?from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z"),
        format!("/api/faces/matches?camera_id={theirs}"),
    ] {
        assert_eq!(get(path.clone()).await, 404, "{path}");
    }

    let events: Vec<Value> = h
        .client
        .get("/api/detections")
        .bearer(&token)
        .send()
        .await
        .json();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["id"], my_event.id.to_string());
    h.client
        .post(&format!("/api/detections/{}/acknowledge", their_event.id))
        .bearer(&token)
        .send()
        .await
        .assert_problem(404, &problem("not-found"));
    h.client
        .post(&format!("/api/detections/{}/acknowledge", my_event.id))
        .bearer(&token)
        .send()
        .await
        .assert_status(204);
    let identity = falcon_core::FaceIdentityId::new();
    h.client
        .get(&format!("/api/faces/matches?identity_id={identity}"))
        .bearer(&token)
        .send()
        .await
        .assert_problem(403, &problem("forbidden"));

    // Grants are read per request: revoking one takes effect at once.
    h.grant(id, &[]).await;
    assert_eq!(get(format!("/api/cameras/{mine}")).await, 404);
    let me: Value = h.client.get("/api/me").bearer(&token).send().await.json();
    assert_eq!(me["all_cameras"], false);
    assert_eq!(me["cameras"], json!([]));
    h.client.assert_conformance();
}

/// Recordings, review items and sound events follow their camera's grant:
/// an ungranted camera's are 404s on reads and marks, and are left out of
/// lists, while the granted camera's are served.
#[tokio::test]
async fn camera_grants_cover_recordings_review_and_audio() {
    let h = Harness::new().await;
    let (mine, theirs) = (h.camera("mine").await, h.camera("theirs").await);
    let (id, token) = h.account("gina", Role::Operator).await;
    h.grant(id, &[mine]).await;
    let now = Timestamp::now();
    let repos = &h.infra.repos;
    let recording = |c| async move { repos.recordings.start(c, now).await.unwrap().id };
    let (my_rec, their_rec) = (recording(mine).await, recording(theirs).await);
    let review = |camera_id| ReviewItemRow {
        id: ReviewItemId::new(),
        camera_id,
        severity: ReviewSeverity::Alert,
        started_at: now,
        ended_at: None,
        labels: vec!["person".into()],
        label_scores: std::collections::BTreeMap::new(),
        zones: vec![],
        recording_id: None,
        segment_id: None,
        acknowledged_at: None,
        bookmarked_at: None,
        false_positive_at: None,
    };
    let (my_item, their_item) = (review(mine), review(theirs));
    let sound = |camera_id| AudioEventRow {
        id: EventId::new(),
        camera_id,
        recording_id: None,
        segment_id: None,
        occurred_at: now,
        label: "glass_break".into(),
        confidence: 0.9,
        acknowledged_at: None,
    };
    let (my_sound, their_sound) = (sound(mine), sound(theirs));
    for row in [&my_item, &their_item] {
        repos.reviews.upsert(row).await.unwrap();
    }
    for row in [&my_sound, &their_sound] {
        repos.audio.insert(row).await.unwrap();
    }

    let call = |method: &'static str, path: String| {
        let (h, token) = (&h, token.clone());
        async move {
            let req = match method {
                "GET" => h.client.get(&path),
                "PUT" => h.client.put(&path),
                "POST" => h.client.post(&path),
                _ => h.client.delete(&path),
            };
            req.bearer(&token).send().await.status().as_u16()
        }
    };
    let routes = |rec: RecordingId, item: ReviewItemId, sound: EventId| {
        let mut routes = vec![
            ("GET", format!("/api/recordings/{rec}")),
            ("GET", format!("/api/recordings/{rec}/segments")),
            ("GET", format!("/api/review/{item}")),
            ("GET", format!("/api/review/{item}/detections")),
        ];
        for mark in ["acknowledged", "bookmarked", "false-positive"] {
            routes.push(("PUT", format!("/api/review/{item}/{mark}")));
            routes.push(("DELETE", format!("/api/review/{item}/{mark}")));
        }
        routes.push(("POST", format!("/api/audio-events/{sound}/acknowledge")));
        routes
    };
    for (method, path) in routes(their_rec, their_item.id, their_sound.id) {
        assert_eq!(call(method, path.clone()).await, 404, "{method} {path}");
    }
    for (method, path) in routes(my_rec, my_item.id, my_sound.id) {
        let status = call(method, path.clone()).await;
        assert!((200..300).contains(&status), "{method} {path}: {status}");
    }
    // The ungranted camera's rows were left as they were.
    let theirs_now = repos.reviews.get(their_item.id).await.unwrap().unwrap();
    assert_eq!(theirs_now, their_item);
    let sound_now = repos.audio.get(their_sound.id).await.unwrap().unwrap();
    assert_eq!(sound_now.acknowledged_at, None);

    let listed = |path: &'static str| {
        let (h, token) = (&h, token.clone());
        async move {
            let rows: Vec<Value> = h.client.get(path).bearer(&token).send().await.json();
            rows.iter()
                .map(|r| r["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(listed("/api/review").await, [my_item.id.to_string()]);
    assert_eq!(listed("/api/audio-events").await, [my_sound.id.to_string()]);
    let filtered = format!("/api/review?camera_id={theirs}");
    let rows: Vec<Value> = h.client.get(&filtered).bearer(&token).send().await.json();
    assert!(rows.is_empty(), "{rows:?}");
    let filtered = format!("/api/audio-events?camera_id={theirs}");
    let rows: Vec<Value> = h.client.get(&filtered).bearer(&token).send().await.json();
    assert!(rows.is_empty(), "{rows:?}");
    h.client.assert_conformance();
}

/// An admin sets grants through the API; an unknown camera is a 404.
#[tokio::test]
async fn admins_manage_grants() {
    let h = Harness::new().await;
    let camera = h.camera("porch").await;
    let (id, token) = h.account("hank", Role::Viewer).await;
    let path = format!("/api/users/{id}/cameras");
    let res = h
        .client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "camera_ids": [camera, camera] }))
        .send()
        .await;
    res.assert_status(200);
    assert_eq!(res.json::<Value>()["camera_ids"], json!([camera]));
    h.client
        .get(&format!("/api/cameras/{camera}"))
        .bearer(&token)
        .send()
        .await
        .assert_status(200);
    h.client
        .put(&path)
        .bearer(ADMIN)
        .json(&json!({ "camera_ids": [CameraId::new()] }))
        .send()
        .await
        .assert_status(404);
    let got: Value = h.client.get(&path).bearer(ADMIN).send().await.json();
    assert_eq!(got["camera_ids"], json!([camera]));
    h.client.assert_conformance();
}

// --- API tokens ------------------------------------------------------------

/// A token carries only its scopes, never more than its owner's role, is
/// shown once, cannot mint another, and stops working when revoked.
#[tokio::test]
async fn api_tokens_are_scoped_and_revocable() {
    let h = Harness::new().await;
    let camera = h.camera("porch").await;
    let event = detection(camera);
    h.infra.repos.detections.insert(&event).await.unwrap();

    h.client
        .post("/api/me/tokens")
        .bearer(VIEWER)
        .json(&json!({ "name": "too much", "scopes": ["operate"] }))
        .send()
        .await
        .assert_problem(403, &problem("forbidden"));
    let res = h
        .client
        .post("/api/me/tokens")
        .bearer(OPERATOR)
        .json(&json!({ "name": "ha", "scopes": ["view"] }))
        .send()
        .await;
    res.assert_status(201);
    let created: Value = res.json();
    let secret = created["token"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("falcon_t_"));
    let token_id = created["api_token"]["id"].as_str().unwrap().to_owned();

    let me: Value = h.client.get("/api/me").bearer(&secret).send().await.json();
    assert_eq!(me["credential"], "api_token");
    assert_eq!(me["permissions"], json!(["view"]));
    h.client
        .get("/api/detections")
        .bearer(&secret)
        .send()
        .await
        .assert_status(200);
    h.client
        .post(&format!("/api/detections/{}/acknowledge", event.id))
        .bearer(&secret)
        .send()
        .await
        .assert_status(403);
    h.client
        .post("/api/me/tokens")
        .bearer(&secret)
        .json(&json!({ "name": "child", "scopes": ["view"] }))
        .send()
        .await
        .assert_problem(403, &problem("forbidden"));

    let listed: Vec<Value> = h
        .client
        .get("/api/me/tokens")
        .bearer(OPERATOR)
        .send()
        .await
        .json();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].get("token").is_none(), "secrets are shown once");
    // Another account cannot revoke it.
    h.client
        .delete(&format!("/api/me/tokens/{token_id}"))
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(404);
    h.client
        .delete(&format!("/api/me/tokens/{token_id}"))
        .bearer(OPERATOR)
        .send()
        .await
        .assert_status(204);
    h.client
        .get("/api/me")
        .bearer(&secret)
        .send()
        .await
        .assert_status(401);
    h.client.assert_conformance();
}

/// Demoting a token's owner narrows the token at once.
#[tokio::test]
async fn a_token_never_outranks_its_owner() {
    let h = Harness::new().await;
    let (id, session) = h.account("ivan", Role::Operator).await;
    let created: Value = h
        .client
        .post("/api/me/tokens")
        .bearer(&session)
        .json(&json!({ "name": "ops", "scopes": ["view", "operate"] }))
        .send()
        .await
        .json();
    let secret = created["token"].as_str().unwrap().to_owned();
    h.client
        .patch(&format!("/api/users/{id}"))
        .bearer(ADMIN)
        .json(&json!({ "role": "viewer" }))
        .send()
        .await
        .assert_status(200);
    let me: Value = h.client.get("/api/me").bearer(&secret).send().await.json();
    assert_eq!(me["permissions"], json!(["view"]));
}

// --- Accounts --------------------------------------------------------------

/// Admins create accounts that can sign in; disabling one signs it out.
#[tokio::test]
async fn admins_create_and_disable_accounts() {
    let h = Harness::new().await;
    let res = h
        .client
        .post("/api/users")
        .bearer(ADMIN)
        .json(&json!({ "username": "Jo", "password": "short", "role": "viewer" }))
        .send()
        .await;
    res.assert_problem(400, &problem("bad-request"));
    let res = h
        .client
        .post("/api/users")
        .bearer(ADMIN)
        .json(&json!({ "username": "Jo", "password": PASSWORD, "role": "viewer" }))
        .send()
        .await;
    res.assert_status(201);
    let account: Value = res.json();
    assert_eq!(account["username"], "jo");
    assert_eq!(account["has_password"], true);
    assert!(account.get("password_hash").is_none());
    h.client
        .post("/api/users")
        .bearer(ADMIN)
        .json(&json!({ "username": "jo", "password": PASSWORD, "role": "viewer" }))
        .send()
        .await
        .assert_status(409);

    let token = bearer_login(&h, "jo").await;
    let id = account["id"].as_str().unwrap();
    h.client
        .patch(&format!("/api/users/{id}"))
        .bearer(ADMIN)
        .json(&json!({ "disabled": true }))
        .send()
        .await
        .assert_status(200);
    h.client
        .get("/api/me")
        .bearer(&token)
        .send()
        .await
        .assert_status(401);
    assert_eq!(login(&h, "jo", PASSWORD, "bearer").await, 401);
    h.client.assert_conformance();
}

/// The last active admin cannot be demoted, disabled or deleted.
#[tokio::test]
async fn the_last_admin_is_kept() {
    let h = Harness::new().await;
    let admin = h.admin_id.unwrap();
    let path = format!("/api/users/{admin}");
    for body in [json!({ "role": "operator" }), json!({ "disabled": true })] {
        h.client
            .patch(&path)
            .bearer(ADMIN)
            .json(&body)
            .send()
            .await
            .assert_problem(409, &problem("conflict"));
    }
    h.client
        .delete(&path)
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(409);
    let (second, _) = h.account("kim", Role::Admin).await;
    h.client
        .delete(&format!("/api/users/{second}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    h.client.assert_conformance();
}

/// Two admins removing each other at once cannot both succeed: the check
/// that another active admin remains and the write are one step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_admin_removals_keep_an_admin() {
    for remove in [
        json!({ "disabled": true }),
        json!({ "role": "viewer" }),
        Value::Null,
    ] {
        let h = Harness::new().await;
        let alice = h.admin_id.unwrap();
        let (kim, kim_token) = h.account("kim", Role::Admin).await;
        let send = |target: falcon_core::UserId, token: String| {
            let (h, remove) = (&h, remove.clone());
            async move {
                let path = format!("/api/users/{target}");
                let req = if remove.is_null() {
                    h.client.delete(&path)
                } else {
                    h.client.patch(&path).json(&remove)
                };
                req.bearer(&token).send().await.status().as_u16()
            }
        };
        let (a, b) = tokio::join!(send(kim, ADMIN.into()), send(alice, kim_token));
        let admins = h.infra.repos.users.count_active_admins().await.unwrap();
        assert_eq!(admins, 1, "{remove}: statuses {a} and {b}");
    }
}

/// Changing the password needs the current one and signs out everywhere.
#[tokio::test]
async fn changing_the_password_signs_out_everywhere() {
    let h = Harness::new().await;
    let other = bearer_login(&h, "victor").await;
    h.client
        .put("/api/me/password")
        .bearer(VIEWER)
        .json(&json!({ "current_password": "wrong one", "new_password": "a new password" }))
        .send()
        .await
        .assert_status(401);
    h.client
        .put("/api/me/password")
        .bearer(VIEWER)
        .json(&json!({ "current_password": PASSWORD, "new_password": "a new password" }))
        .send()
        .await
        .assert_status(204);
    for token in [VIEWER, other.as_str()] {
        h.client
            .get("/api/me")
            .bearer(token)
            .send()
            .await
            .assert_status(401);
    }
    assert_eq!(login(&h, "victor", PASSWORD, "bearer").await, 401);
    assert_eq!(login(&h, "victor", "a new password", "bearer").await, 200);
    h.client.assert_conformance();
}

/// A caller lists its own sessions and ends one; another's is a 404.
#[tokio::test]
async fn sessions_are_listed_and_revoked_by_their_owner() {
    let h = Harness::new().await;
    let second = bearer_login(&h, "victor").await;
    let sessions: Vec<Value> = h
        .client
        .get("/api/me/sessions")
        .bearer(VIEWER)
        .send()
        .await
        .json();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions.iter().filter(|s| s["current"] == true).count(), 1);
    let other = sessions.iter().find(|s| s["current"] == false).unwrap();
    let path = format!("/api/me/sessions/{}", other["id"].as_str().unwrap());
    h.client
        .delete(&path)
        .bearer(OPERATOR)
        .send()
        .await
        .assert_status(404);
    h.client
        .delete(&path)
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(204);
    h.client
        .get("/api/me")
        .bearer(&second)
        .send()
        .await
        .assert_status(401);
    h.client.assert_conformance();
}

// --- First-run setup -------------------------------------------------------

/// With no account, the setup token creates the first admin, once.
#[tokio::test]
async fn first_run_setup_creates_the_first_admin_once() {
    let h = Harness::with(Options {
        seed: false,
        ..Options::default()
    })
    .await;
    let status: Value = h.client.get("/api/setup").send().await.json();
    assert_eq!(status["required"], true);
    let setup_token = h
        .api
        .context()
        .auth
        .issue_setup_token()
        .await
        .unwrap()
        .unwrap();
    h.client
        .post("/api/setup")
        .json(&json!({ "setup_token": "wrong", "username": "root", "password": PASSWORD }))
        .send()
        .await
        .assert_problem(401, &problem("invalid-credentials"));
    let res = h
        .client
        .post("/api/setup")
        .json(&json!({ "setup_token": setup_token, "username": "Root", "password": PASSWORD }))
        .send()
        .await;
    res.assert_status(201);
    let account: Value = res.json();
    assert_eq!(account["role"], "admin");
    assert_eq!(account["username"], "root");
    h.client
        .post("/api/setup")
        .json(&json!({ "setup_token": setup_token, "username": "again", "password": PASSWORD }))
        .send()
        .await
        .assert_problem(409, &problem("conflict"));
    let status: Value = h.client.get("/api/setup").send().await.json();
    assert_eq!(status["required"], false);
    assert!(
        h.api
            .context()
            .auth
            .issue_setup_token()
            .await
            .unwrap()
            .is_none()
    );

    let admin = bearer_login(&h, "root").await;
    let me: Value = h.client.get("/api/me").bearer(&admin).send().await.json();
    assert_eq!(me["role"], "admin");
    h.client.assert_conformance();
}

/// Issue #135: a second server on the same database takes the first one's
/// setup token, and its own. Racing on them creates one admin, and both are
/// void afterwards. Only their digests are stored.
#[tokio::test]
async fn servers_sharing_a_database_take_each_others_setup_token() {
    let h = Harness::with(Options {
        seed: false,
        ..Options::default()
    })
    .await;
    let replica = Some(falcon_core::ReplicaId::new());
    let tokens = falcon_db::SqlxSetupTokenRepo::new(h.infra.pool.clone());
    let mut repos = h.infra.repos.clone();
    repos.setup_tokens = Arc::new(tokens.as_replica(replica));
    let theirs = falcon_api::Authn::new(repos, AuthSettings::default(), None, None);
    let ours = h.api.context().auth.issue_setup_token().await;
    let ours = ours.unwrap().unwrap();
    let theirs = theirs.issue_setup_token().await.unwrap().unwrap();
    assert_ne!(ours, theirs);
    let stored = &h.infra.repos.setup_tokens;
    assert!(!stored.is_issued(&ours).await.unwrap());

    let setup = async |token: &str, name: &str| {
        let body = json!({ "setup_token": token, "username": name, "password": PASSWORD });
        let status = h.client.post("/api/setup").json(&body).send().await;
        u16::from(status.status())
    };
    // A bad name does not use the token up.
    assert_eq!(setup(&theirs, "no spaces").await, 400);
    let (a, b) = tokio::join!(setup(&ours, "a"), setup(&theirs, "b"));
    assert_eq!([a.min(b), a.max(b)], [201, 409]);
    assert_eq!(h.infra.repos.users.count().await.unwrap(), 1);
    for token in [&ours, &theirs] {
        assert_eq!(setup(token, "again").await, 409);
    }
}

/// Setup guesses are throttled like sign-ins.
#[tokio::test]
async fn setup_guesses_are_throttled() {
    let h = Harness::with(Options {
        seed: false,
        settings: AuthSettings {
            login_max_failures: 2,
            ..AuthSettings::default()
        },
        ..Options::default()
    })
    .await;
    let token = h
        .api
        .context()
        .auth
        .issue_setup_token()
        .await
        .unwrap()
        .unwrap();
    for _ in 0..2 {
        h.client
            .post("/api/setup")
            .json(&json!({ "setup_token": "guess", "username": "root", "password": PASSWORD }))
            .send()
            .await
            .assert_status(401);
    }
    h.client
        .post("/api/setup")
        .json(&json!({ "setup_token": token, "username": "root", "password": PASSWORD }))
        .send()
        .await
        .assert_status(429);
}

// --- OIDC ------------------------------------------------------------------

/// Resolves `oidc.<sub>.<role+...>` as a verified token from one issuer.
#[derive(Debug)]
struct FakeIssuer;

#[async_trait]
impl TokenVerifier for FakeIssuer {
    async fn verify(&self, token: &str) -> Result<OidcClaims, AuthRejection> {
        let mut parts = token
            .strip_prefix("oidc.")
            .ok_or_else(|| AuthRejection::new(AuthFailureReason::BadSignature, None))?
            .split('.');
        let sub = parts.next().unwrap().to_owned();
        let roles = parts
            .next()
            .unwrap_or("")
            .split('+')
            .filter(|r| !r.is_empty())
            .map(str::to_owned)
            .collect();
        Ok(OidcClaims {
            issuer: "https://idp.example".into(),
            preferred_username: Some(sub.clone()),
            sub,
            email: None,
            name: Some("From IdP".into()),
            roles,
        })
    }

    fn name(&self) -> &'static str {
        "fake-issuer"
    }
}

/// A first OIDC sign-in provisions an account with the claimed role, a
/// later one follows the claim, and a taken username gets a suffix.
#[tokio::test]
async fn oidc_sign_in_provisions_and_follows_the_roles_claim() {
    let h = Harness::with(Options {
        oidc: Some(Arc::new(FakeIssuer)),
        ..Options::default()
    })
    .await;
    let me: Value = h
        .client
        .get("/api/me")
        .bearer("oidc.nadia.operator")
        .send()
        .await
        .json();
    assert_eq!(me["username"], "nadia");
    assert_eq!(me["role"], "operator");
    assert_eq!(me["credential"], "oidc");
    // A provisioned account sees no camera until granted one.
    assert_eq!(me["all_cameras"], false);

    let me: Value = h
        .client
        .get("/api/me")
        .bearer("oidc.nadia.viewer")
        .send()
        .await
        .json();
    assert_eq!(me["role"], "viewer");
    let me2: Value = h
        .client
        .get("/api/me")
        .bearer("oidc.nadia.")
        .send()
        .await
        .json();
    assert_eq!(
        me2["role"], "viewer",
        "no claimed role keeps the stored one"
    );
    assert_eq!(me2["id"], me["id"], "one account per subject");

    // `victor` is a local account: the OIDC subject gets a suffixed name.
    let me: Value = h
        .client
        .get("/api/me")
        .bearer("oidc.victor.")
        .send()
        .await
        .json();
    let name = me["username"].as_str().unwrap();
    assert!(
        name.starts_with("victor-") && name.len() == "victor-".len() + 8,
        "{name}"
    );

    h.client
        .get("/api/me")
        .bearer("garbage")
        .send()
        .await
        .assert_status(401);
    // An OIDC token cannot mint API tokens.
    h.client
        .post("/api/me/tokens")
        .bearer("oidc.nadia.")
        .json(&json!({ "name": "x", "scopes": ["view"] }))
        .send()
        .await
        .assert_status(403);
    h.client.assert_conformance();
}

/// The roles claim wins over the last-active-admin rule: the issuer, not
/// Falcon, decides an OIDC account's role, so a claim that demotes the
/// only admin is followed. `falcon admin create` restores an admin.
#[tokio::test]
async fn the_roles_claim_demotes_even_the_last_admin() {
    let h = Harness::with(Options {
        oidc: Some(Arc::new(FakeIssuer)),
        ..Options::default()
    })
    .await;
    let me: Value = h
        .client
        .get("/api/me")
        .bearer("oidc.nadia.admin")
        .send()
        .await
        .json();
    assert_eq!(me["role"], "admin");
    h.client
        .delete(&format!("/api/users/{}", h.admin_id.unwrap()))
        .bearer("oidc.nadia.admin")
        .send()
        .await
        .assert_status(204);
    assert_eq!(h.infra.repos.users.count_active_admins().await.unwrap(), 1);

    let me: Value = h
        .client
        .get("/api/me")
        .bearer("oidc.nadia.viewer")
        .send()
        .await
        .json();
    assert_eq!(me["role"], "viewer");
    assert_eq!(h.infra.repos.users.count_active_admins().await.unwrap(), 0);
}

/// Without OIDC configured, a token that is not Falcon's is refused.
#[tokio::test]
async fn foreign_tokens_are_refused_without_oidc() {
    let h = Harness::new().await;
    h.client
        .get("/api/me")
        .bearer("oidc.nadia.admin")
        .send()
        .await
        .assert_status(401);
    h.client
        .get("/api/me")
        .bearer("falcon_t_0000")
        .send()
        .await
        .assert_status(401);
}

// --- Audit -----------------------------------------------------------------

/// Sign-ins, failures, account and token changes are audited, and no
/// entry carries a password or a secret.
#[tokio::test]
async fn identity_changes_are_audited() {
    let h = Harness::new().await;
    assert_eq!(login(&h, "victor", "wrong password", "bearer").await, 401);
    let token = bearer_login(&h, "victor").await;
    h.client
        .post("/api/auth/logout")
        .bearer(&token)
        .send()
        .await
        .assert_status(204);
    h.client
        .post("/api/users")
        .bearer(ADMIN)
        .json(&json!({ "username": "lee", "password": PASSWORD, "role": "viewer" }))
        .send()
        .await
        .assert_status(201);
    let created: Value = h
        .client
        .post("/api/me/tokens")
        .bearer(ADMIN)
        .json(&json!({ "name": "ci", "scopes": ["view"] }))
        .send()
        .await
        .json();

    let entries = audit_actions(&h).await;
    let actions: Vec<&str> = entries
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    for wanted in [
        "auth.login_failed",
        "auth.login",
        "auth.logout",
        "user.create",
        "token.create",
    ] {
        assert!(
            actions.contains(&wanted),
            "{wanted} missing from {actions:?}"
        );
    }
    // The stored rows, details included, as the API does not show those.
    let rows = h.infra.repos.audit.list(None, None, 100, 0).await.unwrap();
    let failed = rows
        .iter()
        .find(|e| e.action == "auth.login_failed")
        .unwrap();
    // The account exists, so the failure is attributed to it.
    assert!(failed.actor.starts_with("user:"), "{}", failed.actor);
    assert_eq!(failed.details.as_ref().unwrap()["username"], "victor");
    let text = rows
        .iter()
        .map(|r| {
            format!(
                "{} {} {:?} {:?}",
                r.actor, r.action, r.resource_id, r.details
            )
        })
        .collect::<String>();
    for secret in [
        PASSWORD,
        "wrong password",
        &token,
        created["token"].as_str().unwrap(),
    ] {
        assert!(!text.contains(secret), "audit log leaks {secret}");
    }
}

// --- HLS -------------------------------------------------------------------

/// `/streams/{camera_id}/...` as the server mounts it, answering with the
/// camera the route decoded.
fn hls(h: &Harness) -> axum::Router {
    use axum::extract::Path;

    axum::Router::new()
        .route(
            "/streams/{camera_id}/{*rest}",
            axum::routing::get(|Path((camera, _)): Path<(CameraId, String)>| async move {
                camera.to_string()
            }),
        )
        .route("/other", axum::routing::get(|| async { "open" }))
        .layer(axum::middleware::from_fn_with_state(
            h.api.context().auth.clone(),
            falcon_api::require_stream_access,
        ))
}

async fn hls_status(app: &axum::Router, uri: &str, header: Option<(&str, &str)>) -> u16 {
    use tower::ServiceExt as _;

    let mut req = axum::http::Request::builder().uri(uri);
    if let Some((name, value)) = header {
        req = req.header(name, value);
    }
    let req = req.body(axum::body::Body::empty()).unwrap();
    app.clone().oneshot(req).await.unwrap().status().as_u16()
}

/// Every kind of media request needs a token that is current and for the
/// camera its path names; nothing else admits, the API's own credentials
/// included.
#[tokio::test]
async fn hls_takes_only_a_current_token_for_its_camera() {
    let h = Harness::new().await;
    let (mine, theirs) = (CameraId::new(), CameraId::new());
    let app = hls(&h);
    let key = h.api.context().auth.settings().stream_key.clone();
    let now = Timestamp::now();
    let (token, expires_at) = key.issue(mine, now);
    assert!(expires_at.duration_since(now) <= SignedDuration::from_mins(10));
    let (stale, _) = key.issue(mine, now - SignedDuration::from_mins(10));
    let (foreign, _) = falcon_api::StreamKey::random().issue(mine, now);
    for file in [
        "vod.m3u8",
        "init.m4s",
        "segments/0.m4s",
        "live/sub/master.m3u8",
        "live/sub/playlist.m3u8",
        "live/main/init/1.mp4",
        "live/main/segments/1.m4s",
        "live/main/parts/1.0.m4s",
    ] {
        let path = format!("/streams/{mine}/{file}");
        let with = |token: &str| format!("{path}?rec=x&token={token}");
        assert_eq!(hls_status(&app, &with(&token), None).await, 200, "{file}");
        assert_eq!(hls_status(&app, &path, None).await, 401, "{file}");
        for refused in [stale.as_str(), &foreign, "", "1.AAAA", "nonsense"] {
            let status = hls_status(&app, &with(refused), None).await;
            assert_eq!(status, 401, "{file} {refused:?}");
        }
        let elsewhere = format!("/streams/{theirs}/{file}?token={token}");
        assert_eq!(hls_status(&app, &elsewhere, None).await, 401, "{file}");
        for (name, value) in [
            ("authorization", format!("Bearer {ADMIN}")),
            ("authorization", format!("Bearer {token}")),
            ("cookie", format!("falcon_session={ADMIN}")),
        ] {
            let status = hls_status(&app, &path, Some((name, &value))).await;
            assert_eq!(status, 401, "{file} {name}");
        }
    }
    assert_eq!(hls_status(&app, "/other", None).await, 200);
}

/// The guard reads the camera the handler will serve. axum percent-decodes
/// the path before `Path<CameraId>` sees it, so an id the guard cannot parse
/// from the raw path (`%30` for `0`) is refused rather than waved through to
/// a handler that decodes it into a camera the token is not for.
#[tokio::test]
async fn hls_refuses_an_id_the_guard_cannot_read() {
    let h = Harness::new().await;
    let camera = CameraId::new();
    let app = hls(&h);
    let key = &h.api.context().auth.settings().stream_key;
    let (token, _) = key.issue(camera, Timestamp::now());
    let id = camera.to_string();
    let encoded = format!("%{:02X}{}", id.as_bytes()[0], &id[1..]);
    for (id, status) in [(id.as_str(), 200), (&encoded, 404), ("nope", 404)] {
        let uri = format!("/streams/{id}/vod.m3u8?token={token}");
        assert_eq!(hls_status(&app, &uri, None).await, status, "{id}");
    }
}

/// The API issues tokens, first and renewed, to a caller who may view the
/// camera; for any other the camera does not exist.
#[tokio::test]
async fn stream_tokens_are_issued_under_the_callers_grants() {
    let h = Harness::new().await;
    let (mine, theirs) = (h.camera("mine").await, h.camera("theirs").await);
    let (id, bearer) = h.account("pat", Role::Viewer).await;
    h.grant(id, &[mine]).await;
    let app = hls(&h);

    let live = h
        .client
        .get(&format!("/api/cameras/{mine}/live"))
        .bearer(&bearer)
        .send()
        .await;
    live.assert_status(200);
    let live: Value = live.json();
    let url = live["master_url"].as_str().unwrap();
    let uri = url.strip_prefix("https://nvr.example").unwrap();
    assert_eq!(hls_status(&app, uri, None).await, 200);

    let renew = |camera: CameraId, bearer: Option<&str>| {
        let mut request = h
            .client
            .post(&format!("/api/cameras/{camera}/stream-token"));
        if let Some(bearer) = bearer {
            request = request.bearer(bearer);
        }
        async move { request.send().await }
    };
    let renewed = renew(mine, Some(&bearer)).await;
    renewed.assert_status(200);
    let renewed: Value = renewed.json();
    let uri = format!(
        "/streams/{mine}/vod.m3u8?token={}",
        renewed["token"].as_str().unwrap()
    );
    assert_eq!(hls_status(&app, &uri, None).await, 200);
    let expires_at: Timestamp = renewed["expires_at"].as_str().unwrap().parse().unwrap();
    assert!(expires_at > Timestamp::now());

    renew(theirs, Some(&bearer)).await.assert_status(404);
    renew(mine, None).await.assert_status(401);
    h.client.assert_conformance();
}

/// Under `auth.enabled = false` (`dev-noauth`) HLS stays open, as it was
/// before accounts existed: a dev player sends no credential.
#[tokio::test]
async fn hls_is_open_when_auth_is_not_enforced() {
    use tower::ServiceExt as _;

    let h = Harness::with(Options {
        settings: AuthSettings {
            enforced: false,
            ..AuthSettings::default()
        },
        ..Options::default()
    })
    .await;
    let app = axum::Router::new()
        .route(
            "/streams/{camera_id}/master.m3u8",
            axum::routing::get(|| async { "#EXTM3U" }),
        )
        .layer(axum::middleware::from_fn_with_state(
            h.api.context().auth.clone(),
            falcon_api::require_stream_access,
        ));
    let req = axum::http::Request::builder()
        .uri(format!("/streams/{}/master.m3u8", CameraId::new()))
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(req).await.unwrap().status().as_u16(), 200);
}
