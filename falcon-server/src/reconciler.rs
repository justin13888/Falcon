//! The camera reconciler (adr/0046): the one place that makes the running
//! cameras match the cameras stored in the database.
//!
//! Each camera row carries a `config_revision` the store bumps on every
//! configuration write, and each running chain remembers the revision it was
//! built from. Reconciling a camera starts it when it is stored but not
//! running, rebuilds it when its stored revision moved on, and stops it when
//! it is no longer stored. The API's camera writes reconcile the camera they
//! changed; a poll reconciles every camera, so a write made by another
//! process (`falcon config import`, another server) applies too.
//!
//! Only the cameras this server owns run here ([`Cluster`], adr/0075). One it
//! no longer owns is stopped, then given back; the stored footage of the
//! others is served from here all the same.
//!
//! A camera whose configuration cannot be built (credentials the master key
//! does not open, a URL scheme no ingest runs, credentials in a URL left by
//! a row written before migration 0016) is marked unhealthy with the
//! reason and remembered at that revision: the poll does not retry it until
//! its configuration changes, and boot carries on with the other cameras.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use falcon_api::{CameraLifecycle, CameraLifecycleError};
use falcon_core::{
    CameraConfig, CameraId, CameraIdentity, CameraState, GracefulShutdown, RecordingSettings,
    RtspTransport,
};
use falcon_db::{CameraRecord, Repositories};
use falcon_storage::CredentialSealer;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use url::Url;

use crate::camera_registry::CameraRegistry;
use crate::cluster::Cluster;

/// How often every camera is reconciled against the database.
pub(crate) const RECONCILE_INTERVAL: Duration = Duration::from_secs(10);

/// What reconciling one camera did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Applied {
    /// Its chain was started or rebuilt on the stored configuration.
    Started,
    /// Its chain already runs the stored revision.
    Current,
    /// Its chain was stopped: the camera is no longer stored.
    Stopped,
    /// Not stored and not running.
    Absent,
    /// Another server records it, or will.
    Elsewhere,
    /// The stored revision already failed to build; left alone.
    Skipped,
}

/// Assemble what a stored camera runs with: its columns, its settings, and
/// its credentials opened with the master key, and its stored recording
/// settings (`None` records continuously and keeps footage forever).
///
/// # Errors
///
/// Why the camera cannot run, worded for its `state_detail`.
pub(crate) async fn camera_config(
    record: &CameraRecord,
    recording: Option<RecordingSettings>,
    sealer: &CredentialSealer,
) -> Result<CameraConfig, String> {
    let row = &record.camera;
    // The stored URL is never echoed: a row written before migration 0016
    // may carry credentials in it (issue 104).
    let url = Url::parse(&row.url).map_err(|e| format!("invalid camera url: {e}"))?;
    for (field, url) in [
        ("camera.url", Some(&url)),
        (
            "settings.substream_url",
            record.settings.substream_url.as_ref(),
        ),
        ("settings.onvif_url", record.settings.onvif_url.as_ref()),
    ] {
        if let Some(url) = url
            && (!url.username().is_empty() || url.password().is_some())
        {
            return Err(format!(
                "{field} must not carry credentials; set it without them and send them as \
                 `credentials`"
            ));
        }
    }
    let transport = match row.transport.as_str() {
        "tcp" => RtspTransport::Tcp,
        "udp" => RtspTransport::Udp,
        other => return Err(format!("unknown transport `{other}`")),
    };
    let mut cfg = CameraConfig::from_parts(
        CameraIdentity {
            id: row.id,
            name: row.name.clone(),
            url,
            transport,
        },
        record.settings.clone(),
        record.zones.clone(),
        record.masks.clone(),
    );
    cfg.recording = recording.unwrap_or_else(RecordingSettings::keep_forever);
    if let Some(sealed) = &record.credentials_sealed {
        let credentials = sealer.open(row.id, sealed).await.map_err(|e| {
            format!("the camera's credentials cannot be opened with the master key: {e}")
        })?;
        cfg.username = Some(credentials.username);
        cfg.password = Some(credentials.password);
    }
    cfg.check()
        .map_err(|e| format!("invalid camera configuration: {e}"))?;
    Ok(cfg)
}

/// Drives the [`CameraRegistry`] from the stored cameras.
pub(crate) struct Reconciler {
    registry: Arc<CameraRegistry>,
    repos: Repositories,
    sealer: CredentialSealer,
    cluster: Arc<Cluster>,
    /// The revision each camera last failed to build at.
    failed: Mutex<HashMap<CameraId, i64>>,
    /// Serialises reconciling, so the poll and an API write never build the
    /// same camera twice.
    lock: Mutex<()>,
}

impl Reconciler {
    pub(crate) fn new(
        registry: Arc<CameraRegistry>,
        repos: Repositories,
        sealer: CredentialSealer,
        cluster: Arc<Cluster>,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry,
            repos,
            sealer,
            cluster,
            failed: Mutex::new(HashMap::new()),
            lock: Mutex::new(()),
        })
    }

    #[cfg(test)]
    pub(crate) fn registry(&self) -> &Arc<CameraRegistry> {
        &self.registry
    }

    /// Reconcile one camera now, retrying a revision that failed before.
    ///
    /// # Errors
    ///
    /// Why the stored camera cannot run; it is marked unhealthy.
    pub(crate) async fn apply(&self, id: CameraId) -> Result<Applied, String> {
        let _guard = self.lock.lock().await;
        self.failed.lock().await.remove(&id);
        let running = self.registry.running_revisions().await.get(&id).copied();
        match self.cluster.take(id).await {
            Ok(true) => {}
            Ok(false) => return Ok(Applied::Elsewhere),
            Err(e) => return Err(format!("could not lease the camera: {e}")),
        }
        self.reconcile(id, running).await
    }

    /// Apply a change made here, and tell the other servers of it.
    async fn changed(&self, id: CameraId) -> Result<(), CameraLifecycleError> {
        let applied = self.apply(id).await;
        self.cluster.announce_cameras().await;
        applied.map(drop).map_err(CameraLifecycleError)
    }

    /// Reconcile every camera: start what is stored and not running,
    /// rebuild what changed, stop what was deleted. Returns how many
    /// cameras could not be built.
    pub(crate) async fn reconcile_all(&self) -> Result<usize, falcon_db::DbError> {
        let _guard = self.lock.lock().await;
        let stored: HashMap<CameraId, i64> = self
            .repos
            .cameras
            .config_revisions()
            .await?
            .into_iter()
            .collect();
        let running = self.registry.running_revisions().await;
        let ids: HashSet<CameraId> = stored.keys().chain(running.keys()).copied().collect();
        let mut failures = 0;
        let (owned, others): (Vec<CameraId>, Vec<CameraId>) = {
            let share = self.cluster.share();
            ids.into_iter().partition(|id| share.owns(*id))
        };
        self.yield_cameras(&others, &running).await;
        let others = others.into_iter().filter(|id| stored.contains_key(id));
        self.registry.serve_recorded(others.collect());
        for id in owned {
            // It may have been lost while the ones before it started.
            if !self.cluster.share().owns(id) {
                continue;
            }
            let current = running.get(&id).copied();
            if current.is_some() && current == stored.get(&id).copied() {
                continue;
            }
            if let Some(revision) = stored.get(&id)
                && self.failed.lock().await.get(&id) == Some(revision)
            {
                continue;
            }
            if self.reconcile(id, current).await.is_err() {
                failures += 1;
            }
        }
        Ok(failures)
    }

    /// Stop those of `others`, the cameras not this server's to record, that
    /// run here, together, and give back the ones it still holds.
    async fn yield_cameras(&self, others: &[CameraId], running: &HashMap<CameraId, i64>) {
        let stopping = others.iter().filter(|id| running.contains_key(id)).copied();
        futures::future::join_all(stopping.map(|id| async move {
            self.registry.stop(id).await;
            info!(camera_id = %id, "camera no longer recorded here; its chain stopped");
        }))
        .await;
        self.failed
            .lock()
            .await
            .retain(|id, _| !others.contains(id));
        let surplus: Vec<CameraId> = self.cluster.share().surplus().collect();
        let running = self.registry.running_revisions().await;
        for id in surplus {
            if running.contains_key(&id) {
                continue;
            }
            if let Err(e) = self.cluster.give_back(id).await {
                warn!(camera_id = %id, error = %e,
                    "could not give the camera back; retrying next interval");
            }
        }
    }

    /// End the chain of every camera this server loses, the moment it does:
    /// reconciling may be busy with another camera (adr/0075).
    pub(crate) fn spawn_guard(
        self: &Arc<Self>,
        shutdown: &GracefulShutdown,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let this = self.clone();
        falcon_core::spawn_supervised("camera-lease-guard", shutdown.clone(), move || {
            let (this, cancel) = (this.clone(), cancel.clone());
            async move {
                let mut share = this.cluster.watch();
                // What it lost before this task ran counts too.
                share.mark_changed();
                while let Some(Ok(())) = cancel.run_until_cancelled(share.changed()).await {
                    let now = share.borrow_and_update().clone();
                    this.registry.halt(|id| now.owns(id)).await;
                }
            }
        })
    }

    async fn reconcile(&self, id: CameraId, running: Option<i64>) -> Result<Applied, String> {
        let record = match self.repos.cameras.get_record(id).await {
            Ok(record) => record,
            Err(e) => return Err(format!("could not read the camera: {e}")),
        };
        let Some(record) = record else {
            self.failed.lock().await.remove(&id);
            return Ok(if self.registry.stop(id).await {
                info!(camera_id = %id, "camera removed; its chain stopped");
                Applied::Stopped
            } else {
                Applied::Absent
            });
        };
        let revision = record.config_revision;
        if running == Some(revision) {
            return Ok(Applied::Current);
        }
        if self.failed.lock().await.get(&id) == Some(&revision) {
            return Ok(Applied::Skipped);
        }
        let recording = match self.repos.cameras.get_recording(id).await {
            Ok(recording) => recording,
            // Settings that no longer parse keep the camera recording
            // continuously: the recorder writes every frame whatever the
            // mode, and must not stop over a marking choice (adr/0044).
            Err(e) => {
                warn!(camera_id = %id, error = %e,
                    "unreadable recording settings; the camera records continuously");
                None
            }
        };
        let built = match camera_config(&record, recording, &self.sealer).await {
            Ok(cfg) => {
                let started = if running.is_some() {
                    self.registry.rebuild(&cfg, revision).await
                } else {
                    self.registry.start(&cfg, revision).await
                };
                started.map_err(|e| e.to_string())
            }
            Err(reason) => {
                // A running chain on an older revision keeps nothing the
                // new configuration wants; it stops, like a rebuild would.
                self.registry.stop(id).await;
                Err(reason)
            }
        };
        match built {
            Ok(()) => {
                // Lost while it started, before the guard could see it run.
                let share = self.cluster.share().clone();
                self.registry.halt(|id| share.owns(id)).await;
                info!(camera_id = %id, revision, "camera applied");
                Ok(Applied::Started)
            }
            Err(reason) => {
                warn!(camera_id = %id, revision, error = %reason, "camera could not start");
                self.failed.lock().await.insert(id, revision);
                if let Err(e) = self
                    .repos
                    .cameras
                    .set_state(id, CameraState::Unhealthy, Some(reason.clone()))
                    .await
                {
                    warn!(camera_id = %id, error = %e, "could not mark the camera unhealthy");
                }
                Err(reason)
            }
        }
    }

    /// Reconcile every camera each [`RECONCILE_INTERVAL`], and whenever this
    /// server's share of them changes, until `cancel`.
    pub(crate) fn spawn_poll(
        self: &Arc<Self>,
        shutdown: &GracefulShutdown,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let this = self.clone();
        falcon_core::spawn_supervised("camera-reconciler", shutdown.clone(), move || {
            let (this, cancel) = (this.clone(), cancel.clone());
            async move {
                let mut interval = tokio::time::interval(RECONCILE_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // Boot has just reconciled; the first poll waits an interval.
                interval.tick().await;
                let mut share = this.cluster.watch();
                share.mark_changed();
                loop {
                    let due = async {
                        tokio::select! {
                            _ = interval.tick() => {}
                            Ok(()) = share.changed() => {}
                        }
                    };
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        () = due => {
                            if let Err(e) = this.reconcile_all().await {
                                warn!(error = %e,
                                    "camera reconcile failed; retrying next interval");
                            }
                        }
                    }
                }
            }
        })
    }
}

/// The [`CameraLifecycle`] handed to the API: every camera write reconciles
/// the camera it changed.
pub(crate) struct ReconcilerLifecycle(pub(crate) Arc<Reconciler>);

#[async_trait]
impl CameraLifecycle for ReconcilerLifecycle {
    async fn camera_changed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        self.0.changed(camera_id).await
    }

    async fn camera_removed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        self.0.changed(camera_id).await
    }
}

#[cfg(test)]
mod tests;
