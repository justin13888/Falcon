//! `/api/settings` (adr/0046): one document read and replaced whole by an
//! admin, under optimistic concurrency, applied through
//! `SettingsLifecycle` and rolled back when it cannot run.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use falcon_api::{CameraLifecycleError, PROBLEM_BASE, SettingsLifecycle};
use falcon_core::RuntimeSettings;
use serde_json::{Value, json};
use support::{ADMIN, Harness, OPERATOR, Options, VIEWER};

/// Records every settings applied; refuses those with detection on when
/// `refuse_detection` is set, as a model that does not load would.
#[derive(Default)]
struct RecordingSettings {
    applied: Mutex<Vec<RuntimeSettings>>,
    refuse_detection: bool,
}

#[async_trait]
impl SettingsLifecycle for RecordingSettings {
    async fn settings_changed(
        &self,
        settings: RuntimeSettings,
    ) -> Result<(), CameraLifecycleError> {
        let refuse = self.refuse_detection && settings.detection.enabled;
        self.applied.lock().unwrap().push(settings);
        if refuse {
            return Err(CameraLifecycleError("detector model did not load".into()));
        }
        Ok(())
    }
}

async fn harness(settings: &Arc<RecordingSettings>) -> Harness {
    Harness::with(Options {
        settings_lifecycle: settings.clone(),
        ..Options::default()
    })
    .await
}

fn problem(kind: &str) -> String {
    format!("{PROBLEM_BASE}{kind}")
}

/// The document GET answers, as a PUT body at `revision`.
fn as_update(document: &Value) -> Value {
    let mut body = document.clone();
    body.as_object_mut().unwrap().remove("updated_at");
    body
}

/// GET before any save answers the defaults at revision 0; a PUT naming
/// that revision saves, applies and audits, and bumps the revision.
#[tokio::test]
async fn a_saved_document_is_applied_and_read_back() {
    let lifecycle = Arc::new(RecordingSettings::default());
    let h = harness(&lifecycle).await;
    let res = h.client.get("/api/settings").bearer(ADMIN).send().await;
    res.assert_status(200);
    let document: Value = res.json();
    assert_eq!(document["revision"], 0);
    assert_eq!(document["detection"]["confidence_threshold"], 0.45);
    assert_eq!(document["ingest"]["read_timeout_seconds"], 30.0);

    let mut body = as_update(&document);
    body["detection"]["enabled"] = json!(false);
    body["ingest"]["read_timeout_seconds"] = json!(12.5);
    let res = h
        .client
        .put("/api/settings")
        .bearer(ADMIN)
        .json(&body)
        .send()
        .await;
    res.assert_status(200);
    let saved: Value = res.json();
    assert_eq!(saved["revision"], 1);
    assert_eq!(saved["detection"]["enabled"], false);
    assert!(saved["updated_at"].is_string());

    let stored = h.infra.repos.settings.get().await.unwrap();
    assert!(!stored.settings.detection.enabled);
    assert_eq!(
        stored.settings.ingest.read_timeout,
        std::time::Duration::from_millis(12_500)
    );
    assert_eq!(
        lifecycle.applied.lock().unwrap().as_slice(),
        [stored.settings]
    );
    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(audit[0].action, "settings.update");
    h.client.assert_conformance();
}

/// A write naming a revision another write already moved past is a 409,
/// and changes nothing.
#[tokio::test]
async fn a_stale_revision_is_a_conflict() {
    let lifecycle = Arc::new(RecordingSettings::default());
    let h = harness(&lifecycle).await;
    let document: Value = h
        .client
        .get("/api/settings")
        .bearer(ADMIN)
        .send()
        .await
        .json();
    let body = as_update(&document);
    h.client
        .put("/api/settings")
        .bearer(ADMIN)
        .json(&body)
        .send()
        .await
        .assert_status(200);
    let res = h
        .client
        .put("/api/settings")
        .bearer(ADMIN)
        .json(&body)
        .send()
        .await;
    res.assert_problem(409, &problem("conflict"));
    assert_eq!(h.infra.repos.settings.revision().await.unwrap(), 1);
    assert_eq!(lifecycle.applied.lock().unwrap().len(), 1);
    h.client.assert_conformance();
}

/// Settings the server cannot run answer 422 and audit the rollback. The
/// handler writes nothing back: storing the previous document again is the
/// lifecycle's, which does it whether or not the writer still waits
/// (falcon-server's `wiring::reload`).
#[tokio::test]
async fn settings_that_cannot_run_are_rolled_back() {
    let lifecycle = Arc::new(RecordingSettings {
        refuse_detection: true,
        ..RecordingSettings::default()
    });
    let h = harness(&lifecycle).await;
    let document: Value = h
        .client
        .get("/api/settings")
        .bearer(ADMIN)
        .send()
        .await
        .json();
    let mut body = as_update(&document);
    body["detection"]["enabled"] = json!(false);
    let saved: Value = h
        .client
        .put("/api/settings")
        .bearer(ADMIN)
        .json(&body)
        .send()
        .await
        .json();
    assert_eq!(saved["revision"], 1);

    let mut body = as_update(&saved);
    body["detection"]["enabled"] = json!(true);
    let res = h
        .client
        .put("/api/settings")
        .bearer(ADMIN)
        .json(&body)
        .send()
        .await;
    res.assert_problem(422, &problem("unprocessable"));
    assert!(
        res.problem()
            .detail
            .unwrap()
            .contains("detector model did not load")
    );
    let stored = h.infra.repos.settings.get().await.unwrap();
    assert_eq!(
        stored.revision, 2,
        "saved; the fake lifecycle restores nothing"
    );
    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert!(
        audit
            .iter()
            .any(|entry| entry.action == "settings.rollback")
    );
    h.client.assert_conformance();
}

/// Out-of-range or unrepresentable values are refused before anything is
/// saved or applied.
#[tokio::test]
async fn invalid_settings_are_refused_before_any_write() {
    let lifecycle = Arc::new(RecordingSettings::default());
    let h = harness(&lifecycle).await;
    let document: Value = h
        .client
        .get("/api/settings")
        .bearer(ADMIN)
        .send()
        .await
        .json();
    for (section, field, value) in [
        ("detection", "confidence_threshold", json!(1.5)),
        ("detection", "input_size", json!(100)),
        ("ingest", "read_timeout_seconds", json!(0.0)),
        ("ingest", "connect_timeout_seconds", json!(-1.0)),
        ("audio", "trigger_classes", json!(["thunder"])),
    ] {
        let mut body = as_update(&document);
        body[section][field] = value;
        h.client
            .put("/api/settings")
            .bearer(ADMIN)
            .json(&body)
            .send()
            .await
            .assert_problem(400, &problem("bad-request"));
    }
    assert_eq!(h.infra.repos.settings.revision().await.unwrap(), 0);
    assert!(lifecycle.applied.lock().unwrap().is_empty());
    h.client.assert_conformance();
}

/// Reading and writing the settings both need admin (adr/0039).
#[tokio::test]
async fn settings_need_admin() {
    let lifecycle = Arc::new(RecordingSettings::default());
    let h = harness(&lifecycle).await;
    let document: Value = h
        .client
        .get("/api/settings")
        .bearer(ADMIN)
        .send()
        .await
        .json();
    for token in [OPERATOR, VIEWER] {
        h.client
            .get("/api/settings")
            .bearer(token)
            .send()
            .await
            .assert_status(403);
        h.client
            .put("/api/settings")
            .bearer(token)
            .json(&as_update(&document))
            .send()
            .await
            .assert_status(403);
    }
    h.client
        .get("/api/settings")
        .send()
        .await
        .assert_status(401);
    assert!(lifecycle.applied.lock().unwrap().is_empty());
    h.client.assert_conformance();
}
