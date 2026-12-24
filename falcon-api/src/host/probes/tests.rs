#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt as _;

use super::readiness::ownership_status;
use super::*;

async fn get(router: &Router, path: &str) -> (StatusCode, String) {
    let resp = router
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

fn router(probes: &Probes) -> Router {
    ops_router(OpsState {
        probes: probes.clone(),
        metrics: None,
    })
}

fn json(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap()
}

fn started() -> Probes {
    let probes = Probes::new();
    for step in StartupStep::ALL {
        probes.startup().complete(step);
    }
    probes
}

/// A readiness probe answering `checks` verbatim.
fn fixed(checks: &[(&str, CheckStatus)]) -> ReadinessProbe {
    let checks: BTreeMap<String, CheckStatus> = checks
        .iter()
        .map(|(name, status)| ((*name).to_string(), status.clone()))
        .collect();
    Arc::new(move || {
        let checks = checks.clone();
        Box::pin(async move { ReadinessReport { checks } })
    })
}

#[tokio::test(start_paused = true)]
async fn livez_passes_while_the_heartbeat_is_fresh_and_fails_once_it_stalls() {
    let probes = Probes::new();
    let app = router(&probes);
    assert_eq!(get(&app, "/livez").await, (StatusCode::OK, "ok".into()));

    tokio::time::advance(LIVENESS_STALL).await;
    assert_eq!(get(&app, "/livez").await.0, StatusCode::OK, "at the limit");

    tokio::time::advance(Duration::from_secs(1)).await;
    let (status, body) = get(&app, "/livez").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, "stalled: no heartbeat for 11s");

    probes.heartbeat().beat();
    assert_eq!(
        get(&app, "/livez").await.0,
        StatusCode::OK,
        "a beat revives"
    );
}

#[tokio::test(start_paused = true)]
async fn the_heartbeat_task_keeps_livez_passing_until_cancelled() {
    let probes = Probes::new();
    let cancel = CancellationToken::new();
    let task = tokio::spawn(probes.heartbeat().clone().run(cancel.clone()));
    tokio::time::sleep(LIVENESS_STALL * 3).await;
    assert!(probes.heartbeat().is_alive());
    assert!(probes.heartbeat().since_last_beat() <= HEARTBEAT_INTERVAL);

    cancel.cancel();
    task.await.unwrap();
    tokio::time::sleep(LIVENESS_STALL * 2).await;
    assert!(!probes.heartbeat().is_alive(), "no task, no beats");
}

#[tokio::test]
async fn startupz_reports_each_step_and_passes_only_when_all_are_done() {
    let probes = Probes::new();
    let app = router(&probes);
    for (i, step) in StartupStep::ALL.into_iter().enumerate() {
        let (status, body) = get(&app, "/startupz").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "before {step:?}");
        let body = json(&body);
        assert_eq!(body["status"], "starting");
        for (j, s) in StartupStep::ALL.into_iter().enumerate() {
            assert_eq!(body["steps"][s.as_str()], j < i, "{s:?} before {step:?}");
        }
        probes.startup().complete(step);
    }
    let (status, body) = get(&app, "/startupz").await;
    assert_eq!(status, StatusCode::OK);
    let body = json(&body);
    assert_eq!(body["status"], "started");
    assert_eq!(
        body["steps"],
        serde_json::json!({ "migrations": true, "models": true, "keys": true })
    );
}

#[tokio::test]
async fn readyz_is_starting_until_startup_is_done_and_a_probe_is_installed() {
    let ok = fixed(&[("database", CheckStatus::Ok)]);

    // A probe but an unfinished startup.
    let probes = Probes::new();
    probes.set_readiness(ok.clone());
    probes.startup().complete(StartupStep::Migrations);
    let (status, body) = get(&router(&probes), "/readyz").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(&body)["status"], "starting");

    // A finished startup but no probe yet.
    let probes = started();
    let (status, body) = get(&router(&probes), "/readyz").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(&body)["status"], "starting");

    probes.set_readiness(ok);
    let (status, body) = get(&router(&probes), "/readyz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json(&body),
        serde_json::json!({ "status": "ready", "checks": { "database": "ok" } })
    );
}

#[tokio::test]
async fn readyz_degrades_on_any_failed_check_with_its_detail() {
    let probes = started();
    probes.set_readiness(fixed(&[
        ("database", CheckStatus::Ok),
        ("storage", CheckStatus::Failed("bucket unreachable".into())),
    ]));
    let (status, body) = get(&router(&probes), "/readyz").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let body = json(&body);
    assert_eq!(body["status"], "degraded");
    assert_eq!(body["checks"]["database"], "ok");
    assert_eq!(body["checks"]["storage"], "bucket unreachable");
}

#[test]
fn camera_ownership_is_ready_with_a_running_camera_or_none_expected() {
    let cases = [
        (0, false, true),
        (0, true, false),
        (1, true, true),
        (3, true, true),
        // A chain still running for a camera just removed.
        (1, false, true),
    ];
    for (running, any_expected, ready) in cases {
        let ownership = CameraOwnership {
            running,
            any_expected,
        };
        assert_eq!(ownership.is_ready(), ready, "{ownership:?}");
        let status = ownership_status(Ok(ownership));
        assert_eq!(status == CheckStatus::Ok, ready, "{ownership:?}");
    }
    assert_eq!(
        ownership_status(Err("db down".into())),
        CheckStatus::Failed("db down".into())
    );
}

#[tokio::test]
async fn metrics_is_absent_without_a_handle() {
    let (status, _) = get(&router(&started()), "/metrics").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
