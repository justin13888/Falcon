//! Boot smoke test for the `falcon` binary.
//!
//! This exercises the wiring end-to-end the only way a binary crate's public
//! surface allows: it spawns the compiled `falcon` executable
//! (`CARGO_BIN_EXE_falcon`) with a generated TOML config, waits for the HTTP
//! server to answer `/livez`, then sends SIGTERM and asserts the process
//! shuts down gracefully.
//!
//! The config enables OIDC auth pointed at a `testkit::MockIssuer` (a
//! `wiremock`-backed discovery + JWKS endpoint). Auth-on is deliberate: a plain
//! `cargo test` build has no `dev-noauth` feature, and the server refuses to
//! start with `auth.enabled = false` unless that feature is compiled in, so a
//! reachable issuer is what lets the default build boot. The probes are
//! unauthenticated, so no token is needed to probe liveness.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use testkit::{ConfigBuilder, MockIssuer};

/// Grab a currently-free localhost TCP port by binding to `:0` and releasing it.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local addr")
        .port()
}

/// Send SIGTERM to `pid` via `/bin/kill` (no libc dev-dep needed).
fn sigterm(pid: u32) {
    let _ = Command::new("kill")
        .args(["-s", "TERM", &pid.to_string()])
        .status();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_boots_serves_livez_and_shuts_down() {
    // OIDC issuer the booting server resolves discovery against.
    let issuer = MockIssuer::start().await;
    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    // A fixed ops port, so `falcon healthcheck` can derive it from the config.
    let ops_bind = format!("127.0.0.1:{}", free_port());

    // Config: in-memory storage, auth on (→ MockIssuer), temp-file SQLite so the
    // pool's connections share one migrated schema.
    let tmp = tempfile::tempdir().expect("temp dir");
    let db_path = tmp.path().join("falcon.db");
    let cfg_path = tmp.path().join("falcon.toml");
    let issuer_url = url::Url::parse(&issuer.issuer_url()).expect("issuer url");
    ConfigBuilder::in_memory()
        .with_auth(issuer_url, "falcon")
        .with_synthetic_camera("front")
        .bind(&bind)
        .ops_bind(&ops_bind)
        .public_origin(url::Url::parse(&format!("http://{bind}")).unwrap())
        .database_url(format!("sqlite://{}?mode=rwc", db_path.display()))
        .write_toml(&cfg_path);

    // Spawn the real binary: `falcon --config <path> serve`.
    let exe = env!("CARGO_BIN_EXE_falcon");
    let mut child = Command::new(exe)
        .args(["--config", cfg_path.to_str().unwrap(), "serve"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn falcon binary");

    // Poll the main bind's /livez until it answers 200 or we give up: the
    // main listener binds last, so a 200 there means boot finished.
    let client = reqwest::Client::new();
    let url = format!("http://{bind}/livez");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut live = false;
    while Instant::now() < deadline {
        // Bail out early if the process died during boot.
        if let Ok(Some(status)) = child.try_wait() {
            panic!("server exited during boot with status {status}");
        }
        match client.get(&url).send().await {
            Ok(resp) if resp.status() == reqwest::StatusCode::OK => {
                let body = resp.text().await.unwrap_or_default();
                assert_eq!(body, "ok", "livez body");
                live = true;
                break;
            }
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }

    if !live {
        let _ = child.kill();
        let _ = child.wait();
        panic!("server never became live on {url}");
    }

    // Boot finished, so every startup step is done, and the configured
    // camera's running chain makes this process ready (adr/0017).
    let startup = client
        .get(format!("http://{ops_bind}/startupz"))
        .send()
        .await
        .expect("startupz request");
    assert_eq!(startup.status(), reqwest::StatusCode::OK);
    let startup: serde_json::Value = startup.json().await.expect("startupz body");
    assert_eq!(
        startup,
        serde_json::json!({
            "status": "started",
            "steps": { "migrations": true, "models": true, "keys": true },
        })
    );
    let ready = client
        .get(format!("http://{ops_bind}/readyz"))
        .send()
        .await
        .expect("readyz request");
    assert_eq!(ready.status(), reqwest::StatusCode::OK);
    let ready: serde_json::Value = ready.json().await.expect("readyz body");
    assert_eq!(
        ready,
        serde_json::json!({
            "status": "ready",
            "checks": { "cameras": "ok", "database": "ok", "storage": "ok" },
        })
    );

    // Boot camera reconciliation ([server/wiring] startup order): the
    // configured camera must exist as a DB row and recording must actually
    // start — `recordings` FK-references `cameras`, and before the
    // reconciliation fix every config-declared camera retry-looped on
    // FOREIGN KEY failures without ever recording.
    let token = testkit::signed_token(&issuer.issuer_url(), "falcon", "smoke", &["admin"]);
    // One REST call with the admin token; a body only for a JSON answer.
    let api = |method: reqwest::Method, path: String, body: Option<serde_json::Value>| {
        let client = client.clone();
        let bind = bind.clone();
        let token = token.clone();
        async move {
            let mut req = client
                .request(method, format!("http://{bind}/api{path}"))
                .bearer_auth(&token);
            if let Some(body) = body {
                req = req.json(&body);
            }
            let resp = req.send().await.expect("api request");
            let status = resp.status();
            assert!(status.is_success(), "{path}: {status}");
            if status == reqwest::StatusCode::NO_CONTENT {
                return serde_json::Value::Null;
            }
            resp.json::<serde_json::Value>().await.expect("api body")
        }
    };
    let get = |path: String| api(reqwest::Method::GET, path, None);

    let cameras = get("/cameras".to_string()).await;
    let camera_id = cameras[0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("configured camera missing from DB: {cameras}"))
        .to_string();

    let api_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let resp = get(format!("/cameras/{camera_id}/recordings?limit=1")).await;
        if resp.as_array().is_some_and(|r| !r.is_empty()) {
            break; // the synthetic camera is genuinely recording
        }
        if Instant::now() >= api_deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("no recording started for the configured camera: {resp}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // S70 ([server/wiring] runtime camera lifecycle): a camera added through
    // the API begins recording in the running process — no restart. The
    // write commits the row, then the runtime registry starts its chain.
    let add = api(
        reqwest::Method::POST,
        "/cameras".to_string(),
        Some(serde_json::json!({
            "name": "Runtime cam",
            "url": "synthetic://runtime/stream?fps=30&keyframe_every=5"
        })),
    )
    .await;
    let runtime_id = add["id"]
        .as_str()
        .unwrap_or_else(|| panic!("camera create returned no id: {add}"))
        .to_string();
    let runtime_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let resp = get(format!("/cameras/{runtime_id}/recordings?limit=1")).await;
        if resp.as_array().is_some_and(|r| !r.is_empty()) {
            break; // the runtime-added camera is genuinely recording
        }
        if Instant::now() >= runtime_deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("runtime-added camera never started recording: {resp}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // …and a removed camera stops cleanly: its row is gone and the process
    // keeps serving (the config camera below still works, and shutdown at the
    // end of this test is still graceful).
    api(
        reqwest::Method::DELETE,
        format!("/cameras/{runtime_id}"),
        None,
    )
    .await;
    let cameras_after = get("/cameras".to_string()).await;
    let still_listed = cameras_after
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["id"].as_str() == Some(runtime_id.as_str()));
    assert!(!still_listed, "removed camera must vanish: {cameras_after}");

    // Ops UI is on by default (`server.enable_ui`): `/ui` serves the embedded
    // page and its assets ([server/ops-ui]).
    let ui = client
        .get(format!("http://{bind}/ui"))
        .send()
        .await
        .expect("ui request");
    assert_eq!(ui.status(), reqwest::StatusCode::OK);
    assert!(
        ui.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/html")),
        "ui content type"
    );
    let ui_body = ui.text().await.unwrap();
    assert!(ui_body.contains("Falcon"), "ui body");
    // The shell carries the injected static PKCE config, not the build-time
    // placeholder ([server/ops-ui] "Auth: browser PKCE").
    assert!(
        !ui_body.contains("__FALCON_UI_CONFIG__"),
        "falcon-config placeholder must be substituted"
    );
    assert!(ui_body.contains("authEnabled"), "ui config injection");
    let ui_js = client
        .get(format!("http://{bind}/ui/hls.min.js"))
        .send()
        .await
        .expect("ui asset request");
    assert_eq!(ui_js.status(), reqwest::StatusCode::OK);
    // SPA fallback ([server/ops-ui] V2 discharge): a deep link under /ui —
    // the PKCE callback route included — resolves to the app shell with 200
    // on a hard load, and no axum handler parses the authorization code.
    let deep = client
        .get(format!("http://{bind}/ui/auth/callback?code=x&state=y"))
        .send()
        .await
        .expect("spa deep link request");
    assert_eq!(deep.status(), reqwest::StatusCode::OK);
    assert!(
        deep.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/html")),
        "spa fallback content type"
    );

    // `falcon healthcheck` (S54): reading the same config, it derives the
    // probe URL from `server.ops_bind`, GETs `/livez`, exits 0 against the
    // live server, and writes nothing to stdout (server/runtime.md A3).
    let hc = Command::new(exe)
        .args(["--config", cfg_path.to_str().unwrap(), "healthcheck"])
        .output()
        .expect("run healthcheck");
    assert!(
        hc.status.success(),
        "healthcheck against a live server must exit 0, got {:?} (stderr: {})",
        hc.status,
        String::from_utf8_lossy(&hc.stderr)
    );
    assert!(
        hc.stdout.is_empty(),
        "healthcheck must write nothing to stdout, got {:?}",
        String::from_utf8_lossy(&hc.stdout)
    );

    // Graceful shutdown: SIGTERM should trip the signal handler and unwind the
    // server cleanly (exit success), not require a SIGKILL.
    sigterm(child.id());
    let shutdown_deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait on child") {
            break status;
        }
        if Instant::now() >= shutdown_deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("server did not exit within 15s of SIGTERM");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(
        status.success(),
        "server should exit cleanly on SIGTERM, got {status}"
    );
}

/// `falcon healthcheck` exit codes without a server (server/runtime.md):
/// a dead port is a probe failure (exit `2`), a malformed `--url` is a usage
/// error (exit `1`), and neither writes to stdout.
#[test]
fn healthcheck_exit_codes_against_dead_port_and_bad_url() {
    let exe = env!("CARGO_BIN_EXE_falcon");

    // Nothing listens on this port: connection refused ⇒ exit 2.
    let dead = free_port();
    let out = Command::new(exe)
        .args([
            "healthcheck",
            "--url",
            &format!("http://127.0.0.1:{dead}/livez"),
            "--timeout",
            "1",
        ])
        .output()
        .expect("run healthcheck against dead port");
    assert_eq!(
        out.status.code(),
        Some(2),
        "dead port must exit 2 (stderr: {})",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "no stdout on probe failure");

    // A malformed --url is a usage error ⇒ exit 1, before any probe.
    let out = Command::new(exe)
        .args(["healthcheck", "--url", "not a url"])
        .output()
        .expect("run healthcheck with malformed url");
    assert_eq!(out.status.code(), Some(1), "malformed --url must exit 1");
    assert!(out.stdout.is_empty(), "no stdout on usage error");
}

/// `/metrics` exists **only** on the ops listener at `server.ops_bind` (404
/// on the main bind) while `/readyz` answers on both (adr/0017).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metrics_are_served_only_on_the_ops_bind() {
    let issuer = MockIssuer::start().await;
    let bind = format!("127.0.0.1:{}", free_port());
    let ops_bind = format!("127.0.0.1:{}", free_port());

    let tmp = tempfile::tempdir().expect("temp dir");
    let db_path = tmp.path().join("falcon.db");
    let cfg_path = tmp.path().join("falcon.toml");
    let issuer_url = url::Url::parse(&issuer.issuer_url()).expect("issuer url");
    ConfigBuilder::in_memory()
        .with_auth(issuer_url, "falcon")
        .bind(&bind)
        .ops_bind(&ops_bind)
        .enable_ui(false)
        .public_origin(url::Url::parse(&format!("http://{bind}")).unwrap())
        .database_url(format!("sqlite://{}?mode=rwc", db_path.display()))
        .write_toml(&cfg_path);

    let exe = env!("CARGO_BIN_EXE_falcon");
    let mut child = Command::new(exe)
        .args(["--config", cfg_path.to_str().unwrap(), "serve"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn falcon binary");

    // Wait for liveness on the main bind.
    let client = reqwest::Client::new();
    let live_url = format!("http://{bind}/livez");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            panic!("server exited during boot with status {status}");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("server never became live on {live_url}");
        }
        if let Ok(resp) = client.get(&live_url).send().await
            && resp.status() == reqwest::StatusCode::OK
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // `/metrics`: 404 on the main bind, 200 with the Prometheus content type on
    // the ops bind.
    let main_metrics = client
        .get(format!("http://{bind}/metrics"))
        .send()
        .await
        .expect("main-bind metrics request");
    assert_eq!(main_metrics.status(), reqwest::StatusCode::NOT_FOUND);
    let ops_metrics = client
        .get(format!("http://{ops_bind}/metrics"))
        .send()
        .await
        .expect("ops-bind metrics request");
    assert_eq!(ops_metrics.status(), reqwest::StatusCode::OK);
    assert_eq!(
        ops_metrics
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; version=0.0.4")
    );
    // The pinned always-on metric families render: the HTTP middleware saw the
    // /livez poll above, and the db-pool sampler ticks immediately at
    // boot ([core/observability] catalog). Camera-dependent gauges (HLS
    // window, bus receivers) can't appear in a zero-camera config.
    let exposition = ops_metrics.text().await.expect("metrics body");
    for family in ["falcon_http_requests_total", "falcon_db_pool_connections"] {
        assert!(
            exposition.contains(family),
            "{family} missing from /metrics exposition"
        );
    }

    // `server.enable_ui = false` ⇒ the ops UI is not mounted at all (404, not
    // 403 — api/http.md D3).
    let ui = client
        .get(format!("http://{bind}/ui"))
        .send()
        .await
        .expect("ui request");
    assert_eq!(ui.status(), reqwest::StatusCode::NOT_FOUND);

    // Readiness answers identically on both listeners.
    for base in [&bind, &ops_bind] {
        let ready = client
            .get(format!("http://{base}/readyz"))
            .send()
            .await
            .expect("readiness request");
        assert_eq!(ready.status(), reqwest::StatusCode::OK, "ready on {base}");
    }

    sigterm(child.id());
    let shutdown_deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait on child") {
            break status;
        }
        if Instant::now() >= shutdown_deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("server did not exit within 15s of SIGTERM");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(
        status.success(),
        "server should exit cleanly on SIGTERM, got {status}"
    );
}
