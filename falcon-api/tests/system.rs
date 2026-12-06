//! The caller, the build, discovery, health history and the audit log.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use falcon_api::{DiscoveredDeviceInfo, DiscoveryBackend, DiscoveryError, PROBLEM_BASE};
use falcon_core::{BuildInfo, EventId};
use falcon_db::{SystemEventRow, SystemEventSeverity};
use serde_json::Value;
use support::{ADMIN, Harness, Options, VIEWER};

#[tokio::test]
async fn me_is_the_verified_caller() {
    let h = Harness::new().await;
    let res = h.client.get("/api/me").bearer(ADMIN).send().await;
    res.assert_status(200);
    let me: Value = res.json();
    assert_eq!(me["id"], h.admin_id.unwrap().to_string());
    assert_eq!(me["username"], "alice");
    assert_eq!(me["role"], "admin");
    assert_eq!(
        me["permissions"],
        serde_json::json!(["view", "operate", "admin"])
    );
    assert_eq!(me["all_cameras"], true);
    assert_eq!(me["credential"], "session");
    h.client.get("/api/me").send().await.assert_status(401);
    h.client.assert_conformance();
}

/// AGPL section 13: the source offer must not demand credentials.
#[tokio::test]
async fn version_is_unauthenticated_and_names_the_source() {
    let h = Harness::new().await;
    let res = h.client.get("/version").send().await;
    res.assert_status(200);
    let body: Value = res.json();
    let build = BuildInfo::current();
    assert_eq!(body["version"], build.version);
    assert_eq!(body["license"], "AGPL-3.0-only");
    assert_eq!(body["source_url"], build.source_url);
    h.client.assert_conformance();
}

/// Records the listening window it was asked for.
#[derive(Default)]
struct FakeDiscovery {
    windows: Mutex<Vec<Duration>>,
}

#[async_trait]
impl DiscoveryBackend for FakeDiscovery {
    async fn discover(
        &self,
        timeout: Duration,
    ) -> Result<Vec<DiscoveredDeviceInfo>, DiscoveryError> {
        self.windows.lock().unwrap().push(timeout);
        Ok(vec![DiscoveredDeviceInfo {
            endpoint_reference: Some("urn:uuid:cam-1".into()),
            address: "192.0.2.10".into(),
            device_url: Some("http://192.0.2.10/onvif/device_service".into()),
            scopes: vec!["onvif://www.onvif.org/name/Porch".into()],
        }])
    }
}

/// Discovery makes the server multicast on the operator's network, so it
/// is admin-only; its window defaults to 4 s and is clamped to 1..=30.
#[tokio::test]
async fn discovery_is_admin_only_and_clamps_its_window() {
    let backend = Arc::new(FakeDiscovery::default());
    let h = Harness::with(Options {
        discovery: backend.clone(),
        ..Options::default()
    })
    .await;
    h.client
        .post("/api/discovery")
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(403);
    assert!(backend.windows.lock().unwrap().is_empty());

    let res = h.client.post("/api/discovery").bearer(ADMIN).send().await;
    res.assert_status(200);
    let found: Vec<Value> = res.json();
    assert_eq!(found[0]["address"], "192.0.2.10");
    assert_eq!(found[0]["endpoint_reference"], "urn:uuid:cam-1");
    for query in ["?timeout_seconds=0", "?timeout_seconds=600"] {
        h.client
            .post(&format!("/api/discovery{query}"))
            .bearer(ADMIN)
            .send()
            .await
            .assert_status(200);
    }
    assert_eq!(
        *backend.windows.lock().unwrap(),
        [
            Duration::from_secs(4),
            Duration::from_secs(1),
            Duration::from_secs(30)
        ]
    );
    h.client.assert_conformance();
}

/// A server that cannot probe says so, rather than reporting an empty
/// network an operator would go debugging.
#[tokio::test]
async fn discovery_unavailable_is_not_an_empty_network() {
    let h = Harness::new().await;
    h.client
        .post("/api/discovery")
        .bearer(ADMIN)
        .send()
        .await
        .assert_problem(503, &format!("{PROBLEM_BASE}unavailable"));
    h.client.assert_conformance();
}

#[tokio::test]
async fn health_history_pages_newest_first() {
    let h = Harness::new().await;
    let base = jiff::Timestamp::now();
    for i in 0..60_i64 {
        h.infra
            .repos
            .system_events
            .record(&SystemEventRow {
                id: EventId::new(),
                occurred_at: base + jiff::SignedDuration::from_secs(i),
                component: format!("c{i:02}"),
                severity: SystemEventSeverity::Info,
                message: "up".into(),
                details: None,
            })
            .await
            .unwrap();
    }
    let res = h
        .client
        .get("/api/system/health-events")
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(200);
    let rows: Vec<Value> = res.json();
    assert_eq!(rows.len(), 50, "the shared default page");
    assert_eq!(rows[0]["component"], "c59");
    h.client.assert_conformance();
}

/// The audit log is admin-only and names who did what.
#[tokio::test]
async fn audit_log_is_admin_only() {
    let h = Harness::new().await;
    let camera = h.camera("porch").await;
    h.client
        .delete(&format!("/api/cameras/{camera}"))
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(204);
    h.client
        .get("/api/audit-log")
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(403);
    let res = h.client.get("/api/audit-log").bearer(ADMIN).send().await;
    res.assert_status(200);
    let entries: Vec<Value> = res.json();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["actor"], format!("user:{}", h.admin_id.unwrap()));
    assert_eq!(entries[0]["action"], "camera.delete");
    h.client.assert_conformance();
}
