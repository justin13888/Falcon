//! One runtime generation (adr/0046): everything built from the runtime
//! settings — the models, the analysis rig, the CV scheduler and audio
//! analyzer, the camera registry with its chains and reconciler, and the
//! router over them. A settings change stops the running generation and
//! starts the next; the process's lasting handles ([`Lasting`]) carry over.

use std::sync::Arc;

use axum::Router;
use falcon_api::{Authn, CameraLifecycleError, JournalFeed, Probes, SettingsLifecycle};
use falcon_core::{
    AlertNotifier, CameraStats, ClipExporter, Clock, EventBus, FalconConfig, GracefulShutdown,
    HealthSignal, RuntimeSettings,
};
use falcon_db::Repositories;
use falcon_live::HlsRegistry;
use falcon_storage::{ChunkStore, CredentialSealer, DiskMonitor, Storage};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use super::{
    wire_analysis, wire_api, wire_describe, wire_models, wire_motion, wire_storage, wire_vision,
};
use crate::camera_registry::{CameraRegistry, CameraRegistryDeps};
use crate::cluster::Cluster;
use crate::event_descriptions::{EventDescriber, SealedDescriptions};
use crate::event_search::EventSearch;
use crate::face_memory::SealedFaces;
use crate::reconciler::{Reconciler, ReconcilerLifecycle};
use crate::snapshots::Snapshots;
use crate::stills::MediaStills;
use crate::thumbnail_worker::ThumbnailWork as _;

/// What every generation is built over and what outlives each one.
pub(super) struct Lasting<'a> {
    pub(super) config: &'a FalconConfig,
    pub(super) probes: &'a Probes,
    pub(super) repos: &'a Repositories,
    pub(super) storage: &'a Arc<dyn Storage>,
    pub(super) media: &'a Arc<ChunkStore>,
    pub(super) sealer: &'a CredentialSealer,
    pub(super) event_bus: &'a Arc<dyn EventBus>,
    pub(super) clock: &'a Arc<dyn Clock>,
    pub(super) hls_registry: &'a HlsRegistry,
    pub(super) authn: &'a Authn,
    pub(super) journal_feed: &'a JournalFeed,
    pub(super) exports: &'a Arc<dyn ClipExporter>,
    pub(super) alerts: &'a Arc<dyn AlertNotifier>,
    pub(super) disk_monitor: &'a Option<Arc<DiskMonitor>>,
    /// Lasting, as the fault monitor that reads them is (adr/0072).
    pub(super) camera_stats: &'a CameraStats,
    pub(super) storage_writes: &'a Arc<HealthSignal>,
    /// Which cameras are this server's, whichever generation runs them.
    pub(super) cluster: &'a Arc<Cluster>,
    pub(super) reloads: &'a mpsc::Sender<Reload>,
    /// The process's root scope; each generation runs in a child of it.
    pub(super) shutdown: &'a GracefulShutdown,
}

/// A request to rebuild the runtime on `settings`, answered once the next
/// generation serves or failed to start.
pub(super) struct Reload {
    pub(super) settings: RuntimeSettings,
    pub(super) reply: oneshot::Sender<Result<(), String>>,
}

/// The [`SettingsLifecycle`] handed to the API: a settings write asks the
/// serve loop for a new generation and waits for the answer.
pub(super) struct ReloadLifecycle(pub(super) mpsc::Sender<Reload>);

#[async_trait::async_trait]
impl SettingsLifecycle for ReloadLifecycle {
    async fn settings_changed(
        &self,
        settings: RuntimeSettings,
    ) -> Result<(), CameraLifecycleError> {
        let (reply, answer) = oneshot::channel();
        self.0
            .send(Reload { settings, reply })
            .await
            .map_err(|_| CameraLifecycleError("the server is shutting down".into()))?;
        answer
            .await
            .map_err(|_| CameraLifecycleError("the server is shutting down".into()))?
            .map_err(CameraLifecycleError)
    }
}

/// The serve loop's [`Runtime`](super::reload::Runtime): a generation over
/// these lasting handles.
impl super::reload::Runtime for Lasting<'_> {
    type Running = Generation;

    async fn start(&self, settings: &RuntimeSettings) -> eyre::Result<Generation> {
        Generation::start(self, settings).await
    }

    async fn stop(&self, running: Generation) {
        super::drain(running.stop().await).await;
    }
}

/// A running generation.
pub(super) struct Generation {
    /// Fires when this generation ends: a reload, or one of its tasks
    /// failing, which the serve loop turns into a process shutdown.
    pub(super) scope: GracefulShutdown,
    pub(super) router: Router,
    registry: Arc<CameraRegistry>,
    handles: Vec<JoinHandle<()>>,
}

impl Generation {
    /// Build a generation on `settings` and start its cameras. Nothing it
    /// started survives a failure.
    pub(super) async fn start(
        lasting: &Lasting<'_>,
        settings: &RuntimeSettings,
    ) -> eyre::Result<Self> {
        let scope = lasting.shutdown.child();
        match Self::build(lasting, settings, &scope).await {
            Ok(generation) => Ok(generation),
            Err(e) => {
                scope.trigger();
                Err(e)
            }
        }
    }

    async fn build(
        lasting: &Lasting<'_>,
        settings: &RuntimeSettings,
        scope: &GracefulShutdown,
    ) -> eyre::Result<Self> {
        let Lasting {
            config,
            probes,
            repos,
            storage,
            media,
            sealer,
            event_bus,
            clock,
            hls_registry,
            authn,
            journal_feed,
            exports,
            alerts,
            disk_monitor,
            camera_stats,
            storage_writes,
            cluster,
            reloads,
            shutdown: _,
        } = *lasting;
        settings
            .check()
            .map_err(|e| eyre::eyre!("invalid runtime settings: {e}"))?;
        let decoder = wire_vision::keyframe_decoder();
        let envelope = crate::keys::envelope(config, repos);
        let face_memory = SealedFaces::new(
            repos.unassigned_faces.clone(),
            envelope.clone(),
            clock.clone(),
            &settings.face,
        );
        let wire_models::Models {
            object_detector,
            faces,
            face_matcher,
            face_enroller,
        } = wire_models::select(settings, repos, &face_memory).await?;
        let plates =
            wire_models::select_plates(&settings.plates, object_detector.is_some()).await?;
        let clip = wire_models::select_search(&settings.search).await?;
        let describer = wire_describe::select(&settings.descriptions).await?;
        // Selected only when `audio.enabled`; otherwise nothing audio-shaped
        // exists, and ingest demuxes no audio.
        let audio_rig = wire_models::build_audio_rig(&settings.audio).await?;

        // The motion-gate keyframe feed: one bounded channel from every
        // camera's forwarder into the decode pump. It always exists, so a
        // camera that turns motion gating on joins it without a rebuild of
        // the generation; an idle pump costs one parked task.
        let (cv_tx, cv_rx) = mpsc::channel::<falcon_vision::SchedulerKeyframe>(
            wire_vision::CV_KEYFRAME_QUEUE_CAPACITY,
        );
        let motion_gates = Arc::new(wire_motion::MotionGateDirectory::default());
        // One `HealthSignal` construction point for the CV components, and
        // one recording-cursor map (see the scheduler and analyzer).
        let cv_health = falcon_core::HealthRegistry::new(event_bus.clone());
        let recording_cursors = falcon_core::RecordingCursors::new();
        let cv_persistence_health = cv_health.component("cv:persistence");
        let stills: Arc<dyn falcon_core::StillStore> =
            Arc::new(MediaStills::new(media.clone(), repos.stills.clone()));
        let analysis = match object_detector {
            Some(detector) => Some(Arc::new(wire_analysis::AnalysisRig::new(
                detector,
                wire_analysis::AnalysisRigParts {
                    detection: &settings.detection,
                    repos,
                    event_bus,
                    clock,
                    health: &cv_health,
                    persistence_health: &cv_persistence_health,
                    cursors: &recording_cursors,
                    faces: faces.filter(|_| settings.face.enabled),
                    plates,
                    stills: stills.clone(),
                },
            )?)),
            None => None,
        };
        let snapshots = Arc::new(Snapshots::new(clock.clone()));
        let cv_cleanup = Arc::new(wire_motion::CameraCleanupHooks::default());
        let registry = CameraRegistry::new(CameraRegistryDeps {
            repos: repos.clone(),
            media: media.clone(),
            chunk_duration: config.storage.chunk_duration,
            event_bus: event_bus.clone(),
            hls_registry: hls_registry.clone(),
            clock: clock.clone(),
            ingest: settings.ingest.clone(),
            shutdown: scope.clone(),
            cv_keyframes: Some(cv_tx),
            analysis: analysis.clone(),
            motion_gates: motion_gates.clone(),
            analysis_capability: wire_motion::analysis_capability_from_decoder(&decoder),
            audio_frames: audio_rig.as_ref().map(|rig| rig.frames_tx.clone()),
            cv_cleanup: cv_cleanup.clone(),
            recording_cursors: recording_cursors.clone(),
            stats: camera_stats.clone(),
            storage_writes: storage_writes.clone(),
            snapshots: snapshots.clone(),
        });

        let cv_shared = wire_vision::CvShared {
            config: settings,
            repos,
            event_bus,
            clock,
            shutdown: scope,
            cv_health: &cv_health,
            cv_persistence_health: &cv_persistence_health,
            motion_gates: &motion_gates,
            recording_cursors: &recording_cursors,
            cv_cleanup: &cv_cleanup,
        };
        let mut handles = Vec::new();
        handles.extend(wire_vision::spawn_detection_scheduler(
            wire_vision::SchedulerParts {
                cv_rx: Some(cv_rx),
                decoder,
            },
            &cv_shared,
        ));
        handles.extend(wire_vision::spawn_audio_analyzer(audio_rig, &cv_shared));
        if let Some(analysis) = &analysis {
            let forget = analysis.clone();
            cv_cleanup.register(move |camera_id| forget.forget(camera_id));
            handles.push(falcon_core::spawn_supervised(
                "analysis-deferred-writes",
                scope.clone(),
                {
                    let (analysis, cancel) = (analysis.clone(), scope.child_token());
                    move || analysis.deferred_flusher(cancel.clone())
                },
            ));
        }
        wire_vision::register_health_cleanup(&cv_health, &cv_cleanup);
        handles.push(wire_vision::spawn_face_refresh(&face_matcher, scope));
        handles.push(face_memory.spawn_sweep(scope));
        let seal = config.storage.encryption.enabled;
        let descriptions =
            SealedDescriptions::new(repos.descriptions.clone(), envelope.clone(), seal);
        if let Some(model) = describer {
            let describer = Arc::new(EventDescriber {
                model,
                descriptions: descriptions.clone(),
                stills: stills.clone(),
            });
            handles.push(describer.spawn_worker(cluster, scope));
        }
        let event_search = clip.map(|clip| {
            let stills = stills.clone();
            let (search, worker) =
                EventSearch::start(clip, repos, stills, envelope, seal, cluster, scope);
            handles.push(worker);
            search
        });

        // Cameras: the reconciler starts every stored camera this server owns. One that
        // cannot be built is marked unhealthy and does not hold up boot.
        let reconciler = Reconciler::new(
            registry.clone(),
            repos.clone(),
            sealer.clone(),
            cluster.clone(),
        );
        match reconciler.reconcile_all().await {
            Ok(0) => {}
            Ok(failed) => tracing::warn!(failed, "some cameras could not start"),
            Err(e) => return Err(eyre::eyre!("could not read the cameras: {e}")),
        }
        handles.push(reconciler.spawn_guard(scope, scope.child_token()));
        handles.push(reconciler.spawn_poll(scope, scope.child_token()));

        let router = wire_api::build_router(wire_api::RouterParts {
            config,
            probes,
            repos: repos.clone(),
            storage,
            stores: media.identities().clone(),
            hls_registry,
            face_matcher,
            face_enroller,
            face_memory,
            camera_registry: &registry,
            cluster,
            camera_lifecycle: Arc::new(ReconcilerLifecycle(reconciler)),
            settings_lifecycle: Arc::new(ReloadLifecycle(reloads.clone())),
            credentials: sealer.clone(),
            authn: authn.clone(),
            journal_feed: journal_feed.clone(),
            exports: exports.clone(),
            alerts: alerts.clone(),
            camera_stats: camera_stats.clone(),
            stills,
            snapshots,
            descriptions,
            event_search: event_search.map(|search| search as _),
            disks: wire_storage::storage_disks(config, disk_monitor),
            shutdown: scope,
        })
        .await;
        let router = match router {
            Ok(router) => router,
            Err(e) => {
                scope.trigger();
                registry.stop_all().await;
                return Err(e);
            }
        };
        Ok(Self {
            scope: scope.clone(),
            router,
            registry,
            handles,
        })
    }

    /// Stop every camera and task of this generation, waiting a bounded
    /// time for each. Returns the tasks that did not finish.
    pub(super) async fn stop(self) -> Vec<JoinHandle<()>> {
        self.scope.trigger();
        self.registry.stop_all().await;
        let mut handles = self.registry.drain_handles().await;
        handles.extend(self.handles);
        handles
    }
}

#[cfg(test)]
mod tests;
