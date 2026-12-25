//! Runtime camera registry ([server/wiring](../../docs/server/wiring.md)
//! "Runtime camera lifecycle"): the live map from `camera_id` to that
//! camera's supervised chain (child cancellation token, task join handles,
//! HLS assembler registration, keyframe broadcaster + CV feed when teed).
//!
//! The reconciler (`crate::reconciler`) is its only driver: it starts,
//! rebuilds and stops chains to match the cameras stored in the database
//! (adr/0046), at boot, after each API write, and on its poll.

mod start;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use falcon_core::{
    CameraConfig, CameraId, CameraStats, Clock, EventBus, GracefulShutdown, HealthSignal,
    IngestConfig, RecordingCursors, await_with_timeout,
};
use falcon_db::Repositories;
use falcon_live::{HlsAssembler, HlsRegistry, RecordedHls};
use falcon_storage::ChunkStore;
use falcon_vision::SchedulerKeyframe;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::snapshots::Snapshots;
use crate::wiring::{MotionGateDirectory, WiringError};

/// Per-camera keyframe ring capacity ([stream/keyframes] Design): at one
/// keyframe every ~2s this is minutes of backlog before a lagging CV
/// consumer starts losing that camera's keyframes (counted + degraded via
/// `cv:keyframes:{id}` — never silent).
pub(crate) const KEYFRAME_RING_CAPACITY: usize = 128;

/// Bounded deadline when awaiting a removed / rebuilt camera's chain — the
/// same figure as the process-wide shutdown drain ([core/shutdown],
/// server/wiring.md runtime lifecycle).
const CHAIN_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Everything a camera chain is built from. One instance, owned by the
/// registry; the composition root fills it in during boot.
pub(crate) struct CameraRegistryDeps {
    pub repos: Repositories,
    /// Where recorders write chunks and HLS reads fragments (adr/0008).
    pub media: Arc<ChunkStore>,
    /// `storage.chunk_duration`, for every recorder.
    pub chunk_duration: std::time::Duration,
    pub event_bus: Arc<dyn EventBus>,
    pub hls_registry: HlsRegistry,
    pub clock: Arc<dyn Clock>,
    pub ingest: IngestConfig,
    pub shutdown: GracefulShutdown,
    /// Feed into the motion-gate decode pump's keyframe stream; `None`
    /// when no camera gates recording on motion (no pump runs).
    pub cv_keyframes: Option<mpsc::Sender<SchedulerKeyframe>>,
    /// The shared analysis rig (adr/0011); `None` when object detection is
    /// not running, so no camera is analysed.
    pub analysis: Option<Arc<crate::wiring::AnalysisRig>>,
    /// Per-camera `LumaDeltaGate` map bridging the CV scheduler's
    /// decoded-keyframe feed to the recorders' gates ([server/wiring]
    /// `MotionGateDirectory`); `start` registers a gate per
    /// chain whose recording settings use motion mode, `stop` removes it.
    pub motion_gates: Arc<MotionGateDirectory>,
    /// The keyframe decoder's codec capability, handed to every
    /// `LumaDeltaGate` so a camera whose stream codec the backend cannot
    /// decode fails open — records continuously — instead of holding `Idle`
    /// forever on a starved analysis feed ([stream/recording] D11,
    /// [server/wiring] matrix "Motion gate" row).
    pub analysis_capability: falcon_vision::AnalysisCapability,
    /// Feed into the audio analyzer's frame channel; `Some` iff
    /// `audio.enabled` ([cv/audio], [server/wiring] step 8). Its presence
    /// also switches on ingest audio demux (`RetinaCameraIngest::with_audio`)
    /// and installs the per-camera audio tee.
    pub audio_frames: Option<mpsc::Sender<falcon_ingest::AudioFrameNotice>>,
    /// CV-side per-camera teardown ([cv/pipeline] camera removal): `stop`
    /// invokes these so the detection scheduler and audio analyzer forget
    /// the camera's throttle/debounce/decode-health state instead of
    /// accumulating entries for removed cameras.
    pub cv_cleanup: Arc<crate::wiring::CameraCleanupHooks>,
    /// Shared per-camera recording positions ([core/recording-cursor]). The
    /// recorder publishes into this map; the CV scheduler and audio analyzer
    /// read from it to stamp `recording_id`/`segment_id` on their events.
    /// One map for the whole process, cloned to both sides.
    pub recording_cursors: RecordingCursors,
    /// Per-camera measurements behind the health API (adr/0060): `start`
    /// begins a meter the chain writes to, `stop` ends it.
    pub stats: CameraStats,
    /// The `storage:writes` health component every recorder reports to
    /// (adr/0072); `stop` clears the camera's cause.
    pub storage_writes: Arc<HealthSignal>,
    /// Each running camera's latest main keyframe, for the snapshot
    /// endpoint (adr/0065).
    pub snapshots: Arc<Snapshots>,
}

/// The revision of a chain that was ended; stored ones count from 1.
const HALTED: i64 = i64::MIN;

/// A running camera's handles: its chain token (a child of the generation's
/// shutdown token), every task spawned for it, and the stored configuration
/// revision it was built from.
struct CameraChain {
    /// [`HALTED`] once it was ended ahead of its teardown.
    revision: i64,
    token: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

pub(crate) struct CameraRegistry {
    deps: CameraRegistryDeps,
    chains: Mutex<HashMap<CameraId, CameraChain>>,
    /// Cameras another server records, whose stored footage this one serves
    /// (adr/0075).
    recorded_only: parking_lot::Mutex<HashSet<CameraId>>,
}

impl CameraRegistry {
    pub(crate) fn new(deps: CameraRegistryDeps) -> Arc<Self> {
        Arc::new(Self {
            deps,
            chains: Mutex::new(HashMap::new()),
            recorded_only: parking_lot::Mutex::default(),
        })
    }

    /// How sessions with the cameras are opened.
    pub(crate) fn ingest(&self) -> &IngestConfig {
        &self.deps.ingest
    }

    fn recorded(&self, id: CameraId) -> RecordedHls {
        RecordedHls::new(
            id,
            self.deps.media.clone(),
            self.deps.repos.segments.clone(),
            self.deps.repos.recordings.clone(),
            self.deps.hls_registry.cache(),
        )
    }

    /// Serve the stored footage of `ids`, cameras other servers record, and
    /// of no other camera that is not running here.
    pub(crate) fn serve_recorded(&self, ids: HashSet<CameraId>) {
        let mut served = self.recorded_only.lock();
        for gone in served.difference(&ids) {
            self.deps.hls_registry.deregister(*gone);
        }
        for id in ids.difference(&served) {
            self.deps
                .hls_registry
                .register(Arc::new(HlsAssembler::new(*id, self.recorded(*id))));
        }
        *served = ids;
    }

    /// End every chain `keep` does not name, at once and without waiting for
    /// it: this server lost the right to record it (adr/0075). [`Self::stop`]
    /// still clears up after each, and until then a chain ended here has no
    /// revision the store could name.
    pub(crate) async fn halt(&self, keep: impl Fn(CameraId) -> bool) {
        for (id, chain) in self.chains.lock().await.iter_mut() {
            if !keep(*id) {
                chain.token.cancel();
                chain.revision = HALTED;
            }
        }
    }

    /// Teardown-then-rebuild — not in-place mutation (server/wiring.md): the
    /// old chain is cancelled and awaited, then a fresh chain is built from
    /// `cfg`. The rebuild is a recording boundary, not a data loss.
    pub(crate) async fn rebuild(
        &self,
        cfg: &CameraConfig,
        revision: i64,
    ) -> Result<(), WiringError> {
        self.stop(cfg.id).await;
        self.start(cfg, revision).await
    }

    /// The configuration revision each running chain was built from
    /// (adr/0046): the reconciler rebuilds a chain whose stored revision
    /// moved on.
    pub(crate) async fn running_revisions(&self) -> HashMap<CameraId, i64> {
        self.chains
            .lock()
            .await
            .iter()
            .map(|(id, chain)| (*id, chain.revision))
            .collect()
    }

    /// Cancel the camera's child token, await its chain with the bounded
    /// shutdown timeout, deregister its HLS assembler, and drop the handle
    /// (which drops the broadcaster and closes its CV feed). Returns whether
    /// a chain was running.
    pub(crate) async fn stop(&self, id: CameraId) -> bool {
        let chain = self.chains.lock().await.remove(&id);
        let Some(chain) = chain else {
            return false;
        };
        chain.token.cancel();
        let pending = await_with_timeout(chain.tasks, CHAIN_DRAIN_TIMEOUT).await;
        if pending > 0 {
            warn!(
                camera_id = %id,
                pending,
                "camera chain did not fully drain before the deadline"
            );
        }
        self.deps.hls_registry.deregister(id);
        self.deps.motion_gates.remove(id);
        self.deps.stats.forget(id);
        self.deps
            .storage_writes
            .recover_cause(id.to_string(), "the camera is no longer recorded");
        self.deps.snapshots.remove(id);
        // CV-side per-camera state (scheduler + audio analyzer maps, shared
        // `cv:camera:{id}` health entry) is forgotten with the chain
        // ([cv/pipeline] camera removal). A rebuild re-creates it lazily
        // from the fresh chain's first frames.
        self.deps.cv_cleanup.camera_removed(id);
        info!(camera_id = %id, "camera chain stopped");
        true
    }

    /// How many cameras have a running chain: the cameras this process owns
    /// (`/readyz`, adr/0076).
    pub(crate) async fn running_count(&self) -> usize {
        self.chains.lock().await.len()
    }

    /// Whether `id`'s footage plays from here.
    #[cfg(test)]
    pub(crate) fn serves(&self, id: CameraId) -> bool {
        self.deps.hls_registry.get(id).is_some()
    }

    /// Whether `id` currently has a running chain.
    #[cfg(test)]
    pub(crate) async fn is_running(&self, id: CameraId) -> bool {
        self.chains.lock().await.contains_key(&id)
    }

    /// Stop every chain, releasing what each holds in the process-wide HLS
    /// registry: the end of a runtime generation (adr/0046).
    pub(crate) async fn stop_all(&self) {
        let ids: Vec<CameraId> = self.chains.lock().await.keys().copied().collect();
        // Together: another server may be waiting for all of them.
        futures::future::join_all(ids.into_iter().map(|id| self.stop(id))).await;
        self.serve_recorded(HashSet::new());
    }

    /// Hand every remaining chain's join handles to the process-wide drain.
    /// Called after the root token has fired; the chains' child tokens are
    /// already cancelled by then.
    pub(crate) async fn drain_handles(&self) -> Vec<JoinHandle<()>> {
        let mut chains = self.chains.lock().await;
        chains.drain().flat_map(|(_, chain)| chain.tasks).collect()
    }
}

/// A registry over `infra` for tests, analysing with `analysis` when given.
#[cfg(test)]
pub(crate) fn test_registry(
    infra: &testkit::TestInfra,
    shutdown: &GracefulShutdown,
    analysis: Option<Arc<crate::wiring::AnalysisRig>>,
) -> Arc<CameraRegistry> {
    CameraRegistry::new(CameraRegistryDeps {
        repos: infra.repos.clone(),
        media: infra.media.clone(),
        chunk_duration: std::time::Duration::from_secs(60),
        event_bus: infra.bus.clone(),
        hls_registry: HlsRegistry::new(0),
        clock: falcon_core::WallClock::shared(),
        ingest: IngestConfig::default(),
        shutdown: shutdown.clone(),
        cv_keyframes: None,
        analysis,
        motion_gates: Arc::new(MotionGateDirectory::default()),
        // Test chains run synthetic H.264 streams on the CPU backend's
        // capability, so no gate ever fails open for codec reasons.
        analysis_capability: falcon_vision::AnalysisCapability {
            backend: "openh264".to_string(),
            codecs: vec![falcon_media::VideoCodec::H264],
        },
        audio_frames: None,
        cv_cleanup: Arc::default(),
        recording_cursors: RecordingCursors::new(),
        stats: CameraStats::new(),
        storage_writes: Arc::new(HealthSignal::new("storage:writes", infra.bus.clone())),
        snapshots: Arc::new(Snapshots::new(falcon_core::WallClock::shared())),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests;
