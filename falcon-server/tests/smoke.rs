//! Boot smoke test for the `falcon` binary.
//!
//! This exercises the wiring end-to-end the only way a binary crate's public
//! surface allows: it spawns the compiled `falcon` executable
//! (`CARGO_BIN_EXE_falcon`) with a generated TOML config, waits for the HTTP
//! server to answer `/health/live`, then sends SIGTERM and asserts the process
//! shuts down gracefully.
//!
//! The config enables OIDC auth pointed at a `testkit::MockIssuer` (a
//! `wiremock`-backed discovery + JWKS endpoint). Auth-on is deliberate: a plain
//! `cargo test` build has no `dev-noauth` feature, and the server refuses to
//! start with `auth.enabled = false` unless that feature is compiled in, so a
//! reachable issuer is what lets the default build boot. `/health/live` is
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
async fn server_boots_serves_health_live_and_shuts_down() {
    // OIDC issuer the booting server resolves discovery against.
    let issuer = MockIssuer::start().await;
    let port = free_port();
    let bind = format!("127.0.0.1:{port}");

    // Config: in-memory storage, auth on (→ MockIssuer), temp-file SQLite so the
    // pool's connections share one migrated schema.
    let tmp = tempfile::tempdir().expect("temp dir");
    let db_path = tmp.path().join("falcon.db");
    let cfg_path = tmp.path().join("falcon.toml");
    let issuer_url = url::Url::parse(&issuer.issuer_url()).expect("issuer url");
    ConfigBuilder::in_memory()
        .with_auth(issuer_url, "falcon")
        .bind(&bind)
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

    // Poll /health/live until it answers 200 or we give up.
    let client = reqwest::Client::new();
    let url = format!("http://{bind}/health/live");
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
                assert_eq!(body, "ok", "health/live body");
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
