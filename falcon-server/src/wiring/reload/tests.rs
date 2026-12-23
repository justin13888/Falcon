//! The serve loop's settings decisions over a fake runtime and a real
//! settings table: boot fallback, reload and rollback, and the poll.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use falcon_core::{BroadcastEventBus, EventBus, HealthSignal, RuntimeSettings};
use falcon_db::{Pool, SettingsRepo, SqlxSettingsRepo};
use jiff::Timestamp;

use super::{Runtime, SettingsRuntime};

/// A runtime whose generation is the settings it was built on, refusing
/// to start on any settings in `fails`. Records every start and stop.
#[derive(Default)]
struct FakeRuntime {
    fails: Mutex<Vec<RuntimeSettings>>,
    started: Mutex<Vec<RuntimeSettings>>,
    stopped: Mutex<Vec<RuntimeSettings>>,
}

impl FakeRuntime {
    fn failing(fails: &[&RuntimeSettings]) -> Self {
        Self {
            fails: Mutex::new(fails.iter().map(|s| (*s).clone()).collect()),
            ..Self::default()
        }
    }
    fn started(&self) -> Vec<RuntimeSettings> {
        self.started.lock().unwrap().clone()
    }
    fn stopped(&self) -> Vec<RuntimeSettings> {
        self.stopped.lock().unwrap().clone()
    }
}

impl Runtime for &FakeRuntime {
    type Running = RuntimeSettings;

    async fn start(&self, settings: &RuntimeSettings) -> eyre::Result<RuntimeSettings> {
        self.started.lock().unwrap().push(settings.clone());
        if self.fails.lock().unwrap().contains(settings) {
            eyre::bail!("the model does not load");
        }
        Ok(settings.clone())
    }

    async fn stop(&self, running: RuntimeSettings) {
        self.stopped.lock().unwrap().push(running);
    }
}

/// Settings that differ from the defaults and from each other.
fn no_detection() -> RuntimeSettings {
    let mut settings = RuntimeSettings::default();
    settings.detection.enabled = false;
    settings
}

fn with_audio() -> RuntimeSettings {
    let mut settings = RuntimeSettings::default();
    settings.audio.enabled = true;
    settings
}

struct Rig {
    repo: Arc<dyn SettingsRepo>,
    bus: Arc<dyn EventBus>,
}

impl Rig {
    async fn new() -> Self {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        Self {
            repo: Arc::new(SqlxSettingsRepo::new(pool)),
            bus: Arc::new(BroadcastEventBus::new(16)),
        }
    }

    /// Save `settings` over whatever is stored, as an API write or an
    /// import would; returns the new revision.
    async fn save(&self, settings: &RuntimeSettings) -> i64 {
        let revision = self.repo.revision().await.unwrap();
        self.repo
            .put(settings, revision, Timestamp::now())
            .await
            .unwrap()
    }

    async fn boot<'r>(
        &self,
        runtime: &'r FakeRuntime,
    ) -> eyre::Result<SettingsRuntime<&'r FakeRuntime>> {
        SettingsRuntime::boot(
            runtime,
            self.repo.clone(),
            HealthSignal::new("settings", self.bus.clone()),
        )
        .await
    }
}

#[tokio::test]
async fn boot_runs_the_stored_settings() {
    let rig = Rig::new().await;
    rig.save(&no_detection()).await;
    let fake = FakeRuntime::default();
    let runtime = rig.boot(&fake).await.unwrap();
    assert_eq!(runtime.running(), Some(&no_detection()));
    assert_eq!(runtime.settings(), &no_detection());
    assert!(!runtime.health.is_degraded());
}

#[tokio::test]
async fn stored_settings_that_fail_at_boot_fall_back_to_the_defaults_degraded() {
    let rig = Rig::new().await;
    rig.save(&no_detection()).await;
    let fake = FakeRuntime::failing(&[&no_detection()]);
    let runtime = rig.boot(&fake).await.unwrap();
    assert_eq!(runtime.running(), Some(&RuntimeSettings::default()));
    assert_eq!(runtime.settings(), &RuntimeSettings::default());
    assert!(runtime.health.is_degraded());
    assert_eq!(fake.started(), [no_detection(), RuntimeSettings::default()]);
    // The stored document is left for the operator to fix.
    assert_eq!(rig.repo.get().await.unwrap().settings, no_detection());
}

#[tokio::test]
async fn defaults_that_fail_at_boot_stop_the_boot() {
    let rig = Rig::new().await;
    let fake = FakeRuntime::failing(&[&RuntimeSettings::default()]);
    assert!(rig.boot(&fake).await.is_err());
    assert_eq!(fake.started(), [RuntimeSettings::default()]);
}

#[tokio::test]
async fn a_reload_rebuilds_on_the_new_settings_and_recovers_health() {
    let rig = Rig::new().await;
    rig.save(&no_detection()).await;
    let fake = FakeRuntime::failing(&[&no_detection()]);
    let mut runtime = rig.boot(&fake).await.unwrap();
    assert!(runtime.health.is_degraded());

    rig.save(&with_audio()).await;
    assert_eq!(runtime.reload(with_audio()).await.unwrap(), Ok(()));
    assert_eq!(runtime.running(), Some(&with_audio()));
    assert_eq!(runtime.settings(), &with_audio());
    assert_eq!(fake.stopped(), [RuntimeSettings::default()]);
    assert!(!runtime.health.is_degraded());
}

#[tokio::test]
async fn a_reload_to_the_running_settings_rebuilds_nothing() {
    let rig = Rig::new().await;
    let fake = FakeRuntime::default();
    let mut runtime = rig.boot(&fake).await.unwrap();
    assert_eq!(
        runtime.reload(RuntimeSettings::default()).await.unwrap(),
        Ok(())
    );
    assert_eq!(fake.started().len(), 1);
    assert!(fake.stopped().is_empty());
}

/// A rebuild that fails starts the previous generation again and
/// degrades the `settings` component; the process keeps serving.
#[tokio::test]
async fn a_failed_reload_restores_the_previous_generation_degraded() {
    let rig = Rig::new().await;
    rig.save(&with_audio()).await;
    let fake = FakeRuntime::failing(&[&no_detection()]);
    let mut runtime = rig.boot(&fake).await.unwrap();

    rig.save(&no_detection()).await;
    let outcome = runtime.reload(no_detection()).await.unwrap();
    assert!(
        outcome.as_ref().is_err_and(|e| e.contains("does not load")),
        "{outcome:?}"
    );
    assert_eq!(runtime.running(), Some(&with_audio()));
    assert_eq!(runtime.settings(), &with_audio());
    assert_eq!(fake.started(), [with_audio(), no_detection(), with_audio()]);
    assert_eq!(fake.stopped(), [with_audio()]);
    assert!(runtime.health.is_degraded());
}

/// The serve loop, not the API writer, stores the previous settings again
/// over a document that failed: a writer that disconnected mid-rebuild
/// still leaves a store whose next boot runs what ran, not the defaults.
#[tokio::test]
async fn a_failed_reload_writes_the_previous_settings_back() {
    let rig = Rig::new().await;
    rig.save(&with_audio()).await;
    let fake = FakeRuntime::failing(&[&no_detection()]);
    let mut runtime = rig.boot(&fake).await.unwrap();

    let failed_at = rig.save(&no_detection()).await;
    runtime.reload(no_detection()).await.unwrap().unwrap_err();
    let stored = rig.repo.get().await.unwrap();
    assert_eq!(
        stored.settings,
        with_audio(),
        "the previous settings are stored"
    );
    assert_eq!(stored.revision, failed_at + 1);
    assert_eq!(runtime.poll().await, None, "the restore is not a change");

    // The next boot runs them, healthy.
    let next = FakeRuntime::failing(&[&no_detection()]);
    let rebooted = rig.boot(&next).await.unwrap();
    assert_eq!(rebooted.running(), Some(&with_audio()));
    assert!(!rebooted.health.is_degraded());
}

/// A document saved after the one that failed is newer than the restore:
/// it is never overwritten, and the poll hands it on.
#[tokio::test]
async fn a_failed_reload_never_overwrites_a_newer_save() {
    let rig = Rig::new().await;
    let fake = FakeRuntime::failing(&[&no_detection()]);
    let mut runtime = rig.boot(&fake).await.unwrap();

    rig.save(&no_detection()).await;
    let newer_at = rig.save(&with_audio()).await;
    runtime.reload(no_detection()).await.unwrap().unwrap_err();
    let stored = rig.repo.get().await.unwrap();
    assert_eq!(stored.settings, with_audio());
    assert_eq!(stored.revision, newer_at);
    assert_eq!(runtime.poll().await, Some(with_audio()));
}

#[tokio::test]
async fn a_reload_whose_previous_settings_no_longer_start_is_fatal() {
    let rig = Rig::new().await;
    let fake = FakeRuntime::default();
    let mut runtime = rig.boot(&fake).await.unwrap();
    fake.fails
        .lock()
        .unwrap()
        .extend([no_detection(), RuntimeSettings::default()]);
    assert!(runtime.reload(no_detection()).await.is_err());
    assert!(runtime.running().is_none(), "nothing runs");
}

/// The poll (every `RECONCILE_INTERVAL` in the serve loop) hands back a
/// settings change made elsewhere, once, and ignores a revision whose
/// settings already run.
#[tokio::test]
async fn the_poll_finds_a_settings_change_made_elsewhere() {
    let rig = Rig::new().await;
    let fake = FakeRuntime::default();
    let mut runtime = rig.boot(&fake).await.unwrap();
    assert_eq!(runtime.poll().await, None, "nothing changed");

    rig.save(&with_audio()).await;
    assert_eq!(runtime.poll().await, Some(with_audio()));
    runtime.reload(with_audio()).await.unwrap().unwrap();
    assert_eq!(runtime.running(), Some(&with_audio()));
    assert_eq!(runtime.poll().await, None, "a revision is handed back once");

    // A new revision holding the settings that already run is no change.
    rig.save(&with_audio()).await;
    assert_eq!(runtime.poll().await, None);
    assert_eq!(fake.started(), [RuntimeSettings::default(), with_audio()]);
}
