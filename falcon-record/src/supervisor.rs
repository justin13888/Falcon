//! Per-camera supervisor.
//!
//! Each [`CameraSupervisor`] wraps a single [`CameraIngest`] and a
//! [`Recorder`] and keeps them alive across upstream disconnects, with
//! exponential backoff between restarts and DB state updates so the
//! API can show the right camera state.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use falcon_core::{Backoff, CameraId, CameraMeter, Clock, Event};
use falcon_core::{CameraState, CameraStateChangedEvent, EventBus, EventPayload, HealthSignal};
use falcon_db::CameraRepo;
use futures::{FutureExt as _, StreamExt as _};
use metrics::counter;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

use falcon_media::{FrameKind, StreamError};

use crate::error::RecordError;
use crate::recorder::Recorder;
use falcon_ingest::KeyframeBroadcaster;
use falcon_ingest::tee_keyframes;
use falcon_ingest::{CameraIngest, FrameStream};

#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    pub camera_id: CameraId,
    pub backoff: BackoffConfig,
    /// After this many *consecutive* failures, mark the camera unhealthy
    /// in the DB so the API can surface it.
    pub unhealthy_after_failures: u32,
    /// Frames the write queue between the pull and the recorder holds
    /// (#31): how far a stalled recorder may fall behind the camera before
    /// the pull drops frames to the next keyframe rather than stop reading.
    pub write_queue_frames: usize,
}

#[derive(Debug, Clone)]
pub struct BackoffConfig {
    pub initial: Duration,
    pub max: Duration,
    pub multiplier: f64,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(60),
            multiplier: 2.0,
        }
    }
}

impl BackoffConfig {
    /// The reconnect delays: exponential, each jittered over the upper half
    /// so cameras that drop together do not reconnect in step (adr/0054).
    #[must_use]
    pub fn start(&self) -> Backoff {
        Backoff::new(self.initial, self.max, self.multiplier)
    }
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            camera_id: CameraId::new(),
            backoff: BackoffConfig::default(),
            unhealthy_after_failures: 3,
            write_queue_frames: crate::pull_queue::DEFAULT_CAPACITY,
        }
    }
}

pub struct CameraSupervisor {
    config: SupervisorConfig,
    ingest: Arc<dyn CameraIngest>,
    recorder: Arc<Recorder>,
    cameras: Arc<dyn CameraRepo>,
    event_bus: Arc<dyn EventBus>,
    clock: Arc<dyn Clock>,
    /// When present, every frame stream is wrapped with [`tee_keyframes`]
    /// between ingest and recorder so keyframes fan out to the CV pipeline
    /// without touching the recording path.
    keyframe_broadcaster: Option<Arc<KeyframeBroadcaster>>,
    /// When present, the stream is additionally wrapped with
    /// [`falcon_ingest::tee_audio`] so audio frames fan out to the sound
    /// classification consumer — non-blocking `try_send`, so the analyzer can
    /// never backpressure recording.
    audio_tee: Option<tokio::sync::mpsc::Sender<falcon_ingest::AudioFrameNotice>>,
    /// Told of every session and frame the camera delivers (adr/0067).
    meter: Option<Arc<CameraMeter>>,
}

impl std::fmt::Debug for CameraSupervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraSupervisor")
            .field("camera_id", &self.config.camera_id)
            .finish_non_exhaustive()
    }
}

impl CameraSupervisor {
    pub fn new(
        config: SupervisorConfig,
        ingest: Arc<dyn CameraIngest>,
        recorder: Arc<Recorder>,
        cameras: Arc<dyn CameraRepo>,
        event_bus: Arc<dyn EventBus>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            config,
            ingest,
            recorder,
            cameras,
            event_bus,
            clock,
            keyframe_broadcaster: None,
            audio_tee: None,
            meter: None,
        }
    }

    /// Report what the camera delivers to its meter (adr/0067): every frame
    /// as it is pulled, before the write queue can drop it.
    #[must_use]
    pub fn with_meter(mut self, meter: Arc<CameraMeter>) -> Self {
        self.meter = Some(meter);
        self
    }

    /// Install the keyframe tee: every ingest frame stream is wrapped with
    /// [`tee_keyframes`] before it reaches the recorder, republishing each
    /// keyframe on `broadcaster` for the CV pipeline. Without this the chain
    /// records but broadcasts nothing.
    #[must_use]
    pub fn with_keyframe_broadcaster(mut self, broadcaster: Arc<KeyframeBroadcaster>) -> Self {
        self.keyframe_broadcaster = Some(broadcaster);
        self
    }

    /// Install the audio tee: every ingest frame stream is additionally
    /// wrapped with [`falcon_ingest::tee_audio`], republishing each audio
    /// frame to the sound-event classification consumer (a separate tee,
    /// structurally isolated from recording). A camera with no audio stream
    /// simply produces no notices.
    #[must_use]
    pub fn with_audio_tee(
        mut self,
        tx: tokio::sync::mpsc::Sender<falcon_ingest::AudioFrameNotice>,
    ) -> Self {
        self.audio_tee = Some(tx);
        self
    }

    /// Run forever until `cancel` is tripped. Each iteration opens the
    /// camera, drives the recorder, and on failure waits with exponential
    /// backoff before retrying.
    #[instrument(skip_all, fields(camera_id = %self.config.camera_id))]
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), RecordError> {
        let mut consecutive_failures: u32 = 0;
        let mut backoff = self.config.backoff.start();
        // Edge-triggered `camera:{id}` health component: one Degraded on
        // crossing `unhealthy_after_failures`, one Up on the reconnect that
        // follows — never a repeat per retry iteration. The write queue
        // degrades the same signal under its own cause while it drops frames,
        // so the reconnect recovery below never masks it.
        let health = Arc::new(HealthSignal::new(
            format!("camera:{}", self.config.camera_id),
            self.event_bus.clone(),
        ));

        loop {
            if cancel.is_cancelled() {
                self.mark_state(CameraState::Disabled, Some("shutdown".into()))
                    .await;
                return Ok(());
            }

            self.mark_state(CameraState::Connecting, None).await;
            // A panic in `start` (a malformed DESCRIBE, a parser bug) is a
            // failed connection like any other (adr/0054).
            let started = match AssertUnwindSafe(self.ingest.start()).catch_unwind().await {
                Ok(started) => started,
                Err(panic) => Err(StreamError::Ingest(format!(
                    "ingest start panicked: {}",
                    falcon_core::panic_message(panic.as_ref())
                ))),
            };
            match started {
                Ok((params, stream)) => {
                    // An open session proves nothing: a camera whose encoder
                    // hung still answers PLAY. It is healthy from its first
                    // video frame on.
                    let (delivers, delivered) = tokio::sync::oneshot::channel();
                    let mut delivers = Some(delivers);
                    let stream: FrameStream = Box::pin(stream.inspect(move |frame| {
                        if let Ok(frame) = frame
                            && matches!(frame.kind, FrameKind::Video(_))
                            && let Some(delivers) = delivers.take()
                        {
                            let _ = delivers.send(());
                        }
                    }));
                    let stream: FrameStream = match self.meter.clone() {
                        Some(meter) => {
                            meter.session_started();
                            Box::pin(stream.inspect(move |frame| {
                                if let Ok(frame) = frame {
                                    let video = matches!(frame.kind, FrameKind::Video(_));
                                    meter.frame(frame.payload.len(), video);
                                }
                            }))
                        }
                        None => stream,
                    };
                    // Install the keyframe tee inside the supervised chain:
                    // ingest -> tee_keyframes -> recorder. The tee publishes
                    // every keyframe on the shared broadcaster (feeding the CV
                    // scheduler) and passes all frames through untouched, so
                    // recording is never blocked or altered.
                    let stream: FrameStream = match &self.keyframe_broadcaster {
                        Some(broadcaster) => Box::pin(tee_keyframes(
                            self.config.camera_id,
                            Arc::new(params.clone()),
                            broadcaster.clone(),
                            stream,
                        )),
                        None => stream,
                    };
                    // Audio tee: fan audio frames out to the classification
                    // consumer. Composes with the keyframe tee; both pass
                    // every frame through untouched.
                    let stream: FrameStream = match &self.audio_tee {
                        Some(tx) => Box::pin(falcon_ingest::tee_audio(
                            self.config.camera_id,
                            Arc::new(params.clone()),
                            tx.clone(),
                            stream,
                        )),
                        None => stream,
                    };
                    // The write queue (#31): the stream, tees included, is
                    // pulled on its own task, so a recorder waiting on
                    // storage or the database never stops the session from
                    // being read.
                    let pull_cancel = cancel.child_token();
                    let (stream, pull) = crate::pull_queue::spawn(
                        self.config.camera_id,
                        stream,
                        self.config.write_queue_frames,
                        health.clone(),
                        pull_cancel.clone(),
                    );
                    // A panic in the recorder or the pull (a demuxer or
                    // muxer bug) fails this session alone: the camera
                    // reconnects and its neighbours never notice (adr/0054).
                    let recording = async {
                        let recorded =
                            AssertUnwindSafe(self.recorder.run(params, stream, cancel.clone()))
                                .catch_unwind()
                                .await;
                        pull_cancel.cancel();
                        // The pull owns the stream, so its end also answers
                        // whether video ever came.
                        (recorded, pull.await)
                    };
                    let delivery = async {
                        if delivered.await.is_err() {
                            return false;
                        }
                        self.mark_state(CameraState::Healthy, None).await;
                        health.recover(format!(
                            "video again after {consecutive_failures} consecutive failures"
                        ));
                        true
                    };
                    let ((recorded, pulled), delivered) = tokio::join!(recording, delivery);
                    if delivered {
                        consecutive_failures = 0;
                        backoff.reset();
                    }
                    if let Some(meter) = &self.meter {
                        meter.session_ended();
                    }
                    // The session is over, so nothing is being dropped; the
                    // next session's queue starts empty.
                    health.recover_cause(
                        crate::pull_queue::WRITE_QUEUE_CAUSE,
                        "the session that dropped frames ended",
                    );
                    let panicked = match (recorded, pulled) {
                        (_, Err(join)) if join.is_panic() => Err(join.into_panic()),
                        (Err(panic), _) => Err(panic),
                        (Ok(recorded), _) => Ok(recorded),
                    };
                    match panicked {
                        Ok(Ok(_recording_id)) if delivered => {
                            info!("ingest ended cleanly; will reconnect");
                        }
                        // A shutdown ends a session early; it failed nothing.
                        Ok(Ok(_recording_id)) if cancel.is_cancelled() => {}
                        Ok(Ok(_recording_id)) => {
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            warn!(%consecutive_failures, "ingest ended without video; will retry");
                        }
                        Ok(Err(RecordError::Stream(StreamError::Shutdown))) => {
                            self.mark_state(CameraState::Disabled, Some("shutdown".into()))
                                .await;
                            return Ok(());
                        }
                        Ok(Err(err)) => {
                            warn!(%err, "recorder loop failed; will retry");
                            consecutive_failures = consecutive_failures.saturating_add(1);
                        }
                        Err(panic) => {
                            error!(
                                panic = falcon_core::panic_message(panic.as_ref()),
                                "recording session panicked; will retry"
                            );
                            counter!("falcon_task_restarts_total",
                                "task" => "camera-session", "cause" => "panic")
                            .increment(1);
                            consecutive_failures = consecutive_failures.saturating_add(1);
                        }
                    }
                }
                Err(err) => {
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    warn!(%err, %consecutive_failures, "ingest start failed");
                }
            }

            // Decide what state to expose to the rest of the system.
            if consecutive_failures >= self.config.unhealthy_after_failures {
                self.mark_state(
                    CameraState::Unhealthy,
                    Some(format!("{consecutive_failures} consecutive failures")),
                )
                .await;
                health.degrade(format!(
                    "{consecutive_failures} consecutive ingest failures"
                ));
            } else if consecutive_failures > 0 {
                self.mark_state(CameraState::Degraded, None).await;
            }

            counter!("falcon_camera_restarts_total",
                "camera" => self.config.camera_id.to_string())
            .increment(1);

            // Backoff before retrying. Honor cancellation while waiting.
            let delay = backoff.next_delay();
            debug!(?delay, "backing off before reconnect");
            tokio::select! {
                () = cancel.cancelled() => {
                    self.mark_state(CameraState::Disabled, Some("shutdown".into())).await;
                    return Ok(());
                }
                () = self.clock.sleep(delay) => {}
            }
        }
    }

    /// Store and publish the camera's state, unless another server records
    /// the camera by now: it tells the state then (adr/0075).
    async fn mark_state(&self, state: CameraState, detail: Option<String>) {
        match self
            .cameras
            .set_state(self.config.camera_id, state, detail.clone())
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                debug!(
                    ?state,
                    "another server records the camera; its state stands"
                );
                return;
            }
            Err(e) => error!(%e, "failed to persist camera state"),
        }
        self.event_bus
            .publish(Event::new(EventPayload::CameraStateChanged(
                CameraStateChangedEvent {
                    camera_id: self.config.camera_id,
                    state,
                    detail,
                },
            )));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use falcon_core::{BroadcastEventBus, WallClock};
    use falcon_db::{Pool, SqlxCameraRepo, SqlxChunkRepo, SqlxRecordingRepo, SqlxSegmentRepo};
    use falcon_storage::{ChunkStore, OpendalStorage, Spool};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::recorder::{Recorder, RecorderConfig};
    use crate::test_helpers::insert_camera;
    use falcon_ingest::{CameraIngest, FrameStream, SyntheticCameraIngest};
    use falcon_media::AlwaysRecord;
    use falcon_media::ConcatSegmentMuxer;

    /// Camera that fails the first N starts, then delegates to a synthetic.
    struct FlakyIngest {
        camera_id: CameraId,
        attempts: AtomicU32,
        fail_until: u32,
        inner: SyntheticCameraIngest,
    }
    #[async_trait]
    impl CameraIngest for FlakyIngest {
        fn camera_id(&self) -> CameraId {
            self.camera_id
        }
        async fn start(
            &self,
        ) -> Result<(falcon_media::StreamParameters, FrameStream), StreamError> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.fail_until {
                return Err(StreamError::Ingest(format!("synthetic failure #{n}")));
            }
            self.inner.start().await
        }
    }

    #[tokio::test]
    async fn supervisor_restarts_after_failure() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let camera_id = CameraId::new();
        let cam_repo = SqlxCameraRepo::new(pool.clone());
        insert_camera(&cam_repo, camera_id).await;

        let storage = Arc::new(ChunkStore::new(
            Arc::new(OpendalStorage::memory().unwrap()),
            Spool::memory(),
        ));
        let muxer = Arc::new(ConcatSegmentMuxer);
        let motion = Arc::new(AlwaysRecord);
        let segments = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let recorder = Arc::new(Recorder::new(
            RecorderConfig {
                target_segment_duration: Duration::from_millis(40),
                max_segment_duration: Duration::from_millis(200),
                ..RecorderConfig::defaults_for_camera(camera_id)
            },
            storage,
            muxer,
            motion,
            segments,
            Arc::new(SqlxChunkRepo::new(pool.clone())),
            recordings,
            bus.clone(),
        ));
        let ingest: Arc<dyn CameraIngest> = Arc::new(FlakyIngest {
            camera_id,
            attempts: AtomicU32::new(0),
            fail_until: 1,
            inner: SyntheticCameraIngest::new(camera_id)
                .with_frame_interval(Duration::from_millis(2))
                .with_keyframe_every(5)
                .with_total_frames(30),
        });
        let cams: Arc<dyn CameraRepo> = Arc::new(cam_repo);
        let clock = WallClock::shared();
        let supervisor = CameraSupervisor::new(
            SupervisorConfig {
                camera_id,
                backoff: BackoffConfig {
                    initial: Duration::from_millis(10),
                    max: Duration::from_millis(20),
                    multiplier: 1.0,
                },
                unhealthy_after_failures: 5,
                ..SupervisorConfig::default()
            },
            ingest,
            recorder,
            cams.clone(),
            bus,
            clock,
        );
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            cancel_clone.cancel();
        });
        supervisor.run(cancel).await.unwrap();
        let final_state = cams.get(camera_id).await.unwrap().unwrap();
        assert_eq!(final_state.state, CameraState::Disabled);
    }

    /// Crossing `unhealthy_after_failures` publishes exactly one
    /// `SystemHealth{Degraded}` for `camera:{id}`, and the reconnect that
    /// follows publishes exactly one `SystemHealth{Up}` — the edge-triggered
    /// `HealthSignal` contract.
    #[tokio::test]
    async fn supervisor_emits_degraded_then_recovery_health_events() {
        use futures::StreamExt as _;
        use tokio::time::timeout;

        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let camera_id = CameraId::new();
        let cam_repo = SqlxCameraRepo::new(pool.clone());
        insert_camera(&cam_repo, camera_id).await;

        let storage = Arc::new(ChunkStore::new(
            Arc::new(OpendalStorage::memory().unwrap()),
            Spool::memory(),
        ));
        let segments = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let mut sub = bus.subscribe();
        let recorder = Arc::new(Recorder::new(
            RecorderConfig {
                target_segment_duration: Duration::from_millis(40),
                max_segment_duration: Duration::from_millis(200),
                ..RecorderConfig::defaults_for_camera(camera_id)
            },
            storage,
            Arc::new(ConcatSegmentMuxer),
            Arc::new(AlwaysRecord),
            segments,
            Arc::new(SqlxChunkRepo::new(pool.clone())),
            recordings,
            bus.clone(),
        ));
        // Fail exactly `unhealthy_after_failures` starts, then stream fine.
        let ingest: Arc<dyn CameraIngest> = Arc::new(FlakyIngest {
            camera_id,
            attempts: AtomicU32::new(0),
            fail_until: 2,
            inner: SyntheticCameraIngest::new(camera_id)
                .with_frame_interval(Duration::from_millis(2))
                .with_keyframe_every(5)
                .with_total_frames(30),
        });
        let cams: Arc<dyn CameraRepo> = Arc::new(cam_repo);
        let supervisor = CameraSupervisor::new(
            SupervisorConfig {
                camera_id,
                backoff: BackoffConfig {
                    initial: Duration::from_millis(10),
                    max: Duration::from_millis(20),
                    multiplier: 1.0,
                },
                unhealthy_after_failures: 2,
                ..SupervisorConfig::default()
            },
            ingest,
            recorder,
            cams,
            bus,
            WallClock::shared(),
        );
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let run = tokio::spawn(async move { supervisor.run(cancel_clone).await });

        // Watch the bus for the Degraded → Up pair.
        let component = format!("camera:{camera_id}");
        let mut health = Vec::new();
        while health.len() < 2 {
            let Ok(Some(evt)) = timeout(Duration::from_secs(2), sub.next()).await else {
                break;
            };
            if let falcon_core::EventPayload::SystemHealth(h) = evt.payload {
                assert_eq!(h.component, component);
                health.push(h.status);
            }
        }
        cancel.cancel();
        run.await.unwrap().unwrap();

        use falcon_core::HealthStatus;
        assert_eq!(health, vec![HealthStatus::Degraded, HealthStatus::Up]);
    }

    /// The supervised chain installs `tee_keyframes` between ingest and
    /// recorder, so a subscriber to the shared `KeyframeBroadcaster` observes
    /// every keyframe the camera produces while the recorder still runs.
    #[tokio::test]
    async fn supervised_chain_broadcasts_keyframes() {
        use futures::StreamExt as _;
        use tokio::time::timeout;

        use falcon_ingest::KeyframeBroadcaster;

        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let camera_id = CameraId::new();
        let cam_repo = SqlxCameraRepo::new(pool.clone());
        insert_camera(&cam_repo, camera_id).await;

        let storage = Arc::new(ChunkStore::new(
            Arc::new(OpendalStorage::memory().unwrap()),
            Spool::memory(),
        ));
        let muxer = Arc::new(ConcatSegmentMuxer);
        let motion = Arc::new(AlwaysRecord);
        let segments = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let recorder = Arc::new(Recorder::new(
            RecorderConfig {
                target_segment_duration: Duration::from_millis(40),
                max_segment_duration: Duration::from_millis(200),
                ..RecorderConfig::defaults_for_camera(camera_id)
            },
            storage,
            muxer,
            motion,
            segments,
            Arc::new(SqlxChunkRepo::new(pool.clone())),
            recordings,
            bus.clone(),
        ));
        let ingest: Arc<dyn CameraIngest> = Arc::new(
            SyntheticCameraIngest::new(camera_id)
                .with_frame_interval(Duration::from_millis(2))
                .with_keyframe_every(5)
                .with_total_frames(20),
        );
        let cams: Arc<dyn CameraRepo> = Arc::new(cam_repo);
        let clock = WallClock::shared();

        // Shared broadcaster + a subscriber standing in for the CV scheduler.
        let broadcaster = Arc::new(KeyframeBroadcaster::new(64));
        let mut sub = broadcaster.subscribe();

        let supervisor = CameraSupervisor::new(
            SupervisorConfig {
                camera_id,
                backoff: BackoffConfig {
                    initial: Duration::from_millis(10),
                    max: Duration::from_millis(20),
                    multiplier: 1.0,
                },
                unhealthy_after_failures: 5,
                ..SupervisorConfig::default()
            },
            ingest,
            recorder,
            cams.clone(),
            bus,
            clock,
        )
        .with_keyframe_broadcaster(broadcaster);

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let run = tokio::spawn(async move { supervisor.run(cancel_clone).await });

        // Collect keyframe notices the tee republishes for the first synthetic
        // run (20 frames, keyframe every 5 => ~4 keyframes).
        let mut keys = 0;
        while let Ok(Some(notice)) = timeout(Duration::from_millis(200), sub.next()).await {
            assert_eq!(notice.camera_id, camera_id);
            keys += 1;
            if keys >= 4 {
                break;
            }
        }
        cancel.cancel();
        run.await.unwrap().unwrap();

        assert!(
            keys >= 4,
            "supervised chain should broadcast keyframes; saw {keys}"
        );
    }

    /// A backend whose chunk uploads never finish: a store stalled for as
    /// long as the test runs. Everything else is the in-memory backend.
    struct StalledStore(OpendalStorage);

    #[async_trait]
    impl falcon_storage::Storage for StalledStore {
        fn name(&self) -> &str {
            "stalled"
        }
        async fn put(
            &self,
            key: &falcon_storage::StorageKey,
            body: bytes::Bytes,
            content_type: falcon_storage::ContentType,
        ) -> Result<(), falcon_storage::StorageError> {
            if key.as_str().ends_with(".chunk") {
                std::future::pending::<()>().await;
            }
            self.0.put(key, body, content_type).await
        }
        async fn get(
            &self,
            key: &falcon_storage::StorageKey,
        ) -> Result<bytes::Bytes, falcon_storage::StorageError> {
            self.0.get(key).await
        }
        async fn delete(
            &self,
            key: &falcon_storage::StorageKey,
        ) -> Result<(), falcon_storage::StorageError> {
            self.0.delete(key).await
        }
        async fn head(
            &self,
            key: &falcon_storage::StorageKey,
        ) -> Result<Option<falcon_storage::ObjectMetadata>, falcon_storage::StorageError> {
            self.0.head(key).await
        }
        async fn list(
            &self,
            prefix: String,
            after: Option<String>,
            limit: usize,
        ) -> Result<Vec<falcon_storage::ObjectMetadata>, falcon_storage::StorageError> {
            self.0.list(prefix, after, limit).await
        }
    }

    /// A camera that serves `frames` frames (10 ms apart, a keyframe every
    /// fifth) and reports when the last one has been pulled off it.
    struct CountingIngest {
        camera_id: CameraId,
        frames: u32,
        pulled: Arc<AtomicU32>,
        drained: Arc<parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    }

    #[async_trait]
    impl CameraIngest for CountingIngest {
        fn camera_id(&self) -> CameraId {
            self.camera_id
        }
        async fn start(
            &self,
        ) -> Result<(falcon_media::StreamParameters, FrameStream), StreamError> {
            use futures::StreamExt as _;
            let (params, _) = SyntheticCameraIngest::new(self.camera_id).start().await?;
            let (pulled, drained, last) = (self.pulled.clone(), self.drained.clone(), self.frames);
            let stream = futures::stream::iter(1..=self.frames).map(move |n| {
                pulled.fetch_add(1, Ordering::SeqCst);
                if n == last
                    && let Some(tx) = drained.lock().take()
                {
                    let _ = tx.send(());
                }
                Ok(falcon_media::MediaFrame {
                    payload: bytes::Bytes::from(n.to_be_bytes().to_vec()),
                    kind: falcon_media::FrameKind::Video(falcon_media::VideoCodec::H264),
                    pts: Duration::from_millis(u64::from(n) * 10),
                    dts: Duration::from_millis(u64::from(n) * 10),
                    is_keyframe: n % 5 == 1,
                    received_at: jiff::Timestamp::now(),
                })
            });
            Ok((params, Box::pin(stream)))
        }
    }

    /// A recorder over `storage` cutting 40 ms segments into 200 ms chunks.
    async fn small_chunk_recorder(
        pool: &Pool,
        camera_id: CameraId,
        storage: Arc<dyn falcon_storage::Storage>,
        bus: Arc<dyn EventBus>,
    ) -> Arc<Recorder> {
        Arc::new(Recorder::new(
            RecorderConfig {
                target_segment_duration: Duration::from_millis(40),
                max_segment_duration: Duration::from_millis(200),
                chunk_duration: Duration::from_millis(200),
                ..RecorderConfig::defaults_for_camera(camera_id)
            },
            Arc::new(ChunkStore::new(storage, Spool::memory())),
            Arc::new(ConcatSegmentMuxer),
            Arc::new(AlwaysRecord),
            Arc::new(SqlxSegmentRepo::new(pool.clone())),
            Arc::new(SqlxChunkRepo::new(pool.clone())),
            Arc::new(SqlxRecordingRepo::new(pool.clone())),
            bus,
        ))
    }

    fn fast_backoff(camera_id: CameraId) -> SupervisorConfig {
        SupervisorConfig {
            camera_id,
            backoff: BackoffConfig {
                initial: Duration::from_millis(10),
                max: Duration::from_millis(20),
                multiplier: 1.0,
            },
            unhealthy_after_failures: 5,
            ..SupervisorConfig::default()
        }
    }

    /// Issue #46: a chain that ends after another server took its camera
    /// tells nobody the camera is disabled; one whose camera is still its
    /// own does.
    #[tokio::test]
    async fn a_chain_that_lost_its_camera_does_not_call_it_disabled() {
        use futures::FutureExt as _;

        for ours in [true, false] {
            let pool = Pool::connect_in_memory_for_tests().await.unwrap();
            let camera_id = CameraId::new();
            insert_camera(&SqlxCameraRepo::new(pool.clone()), camera_id).await;
            let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
            let mut events = bus.subscribe();
            let store = Arc::new(OpendalStorage::memory().unwrap());
            let recorder = small_chunk_recorder(&pool, camera_id, store, bus.clone()).await;
            let mut cameras = falcon_db::MockCameraRepo::new();
            cameras
                .expect_set_state()
                .withf(|_, state, _| *state == CameraState::Disabled)
                .once()
                .returning(move |_, _, _| Ok(ours));
            let supervisor = CameraSupervisor::new(
                fast_backoff(camera_id),
                Arc::new(SyntheticCameraIngest::new(camera_id)),
                recorder,
                Arc::new(cameras),
                bus,
                WallClock::shared(),
            );
            let cancel = CancellationToken::new();
            cancel.cancel();
            supervisor.run(cancel).await.unwrap();
            let told = events.next().now_or_never().flatten();
            assert_eq!(told.is_some(), ours, "{told:?}");
        }
    }

    /// #31 (a): a store that stops answering must not stall the RTSP pull.
    /// The recorder blocks on its first chunk upload, yet every frame the
    /// camera sends is still pulled off the session; a stalled pull is what
    /// makes a camera drop the session.
    #[tokio::test]
    async fn a_stalled_store_does_not_stall_the_pull() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let camera_id = CameraId::new();
        let cams = SqlxCameraRepo::new(pool.clone());
        insert_camera(&cams, camera_id).await;
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let recorder = small_chunk_recorder(
            &pool,
            camera_id,
            Arc::new(StalledStore(OpendalStorage::memory().unwrap())),
            bus.clone(),
        )
        .await;
        let (drained_tx, drained_rx) = tokio::sync::oneshot::channel();
        let pulled = Arc::new(AtomicU32::new(0));
        let ingest: Arc<dyn CameraIngest> = Arc::new(CountingIngest {
            camera_id,
            frames: 600,
            pulled: pulled.clone(),
            drained: Arc::new(parking_lot::Mutex::new(Some(drained_tx))),
        });
        let supervisor = CameraSupervisor::new(
            fast_backoff(camera_id),
            ingest,
            recorder,
            Arc::new(cams),
            bus,
            WallClock::shared(),
        );
        let run = tokio::spawn(async move { supervisor.run(CancellationToken::new()).await });

        let drained = tokio::time::timeout(Duration::from_secs(10), drained_rx).await;
        run.abort();
        assert!(
            matches!(drained, Ok(Ok(()))),
            "the pull stalled behind the store after {} of 600 frames",
            pulled.load(Ordering::SeqCst)
        );
    }

    /// A camera whose first session serves the frames a test sends and ends
    /// when the test hangs up. Its second start reports itself and never
    /// connects.
    struct ScriptedIngest {
        camera_id: CameraId,
        frames: parking_lot::Mutex<Option<tokio::sync::mpsc::Receiver<falcon_media::MediaFrame>>>,
        restarted: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait]
    impl CameraIngest for ScriptedIngest {
        fn camera_id(&self) -> CameraId {
            self.camera_id
        }
        async fn start(
            &self,
        ) -> Result<(falcon_media::StreamParameters, FrameStream), StreamError> {
            let frames = self.frames.lock().take();
            let Some(frames) = frames else {
                if let Some(tx) = self.restarted.lock().take() {
                    let _ = tx.send(());
                }
                return std::future::pending().await;
            };
            let (params, _) = SyntheticCameraIngest::new(self.camera_id).start().await?;
            let stream = futures::stream::unfold(frames, |mut frames| async move {
                frames.recv().await.map(|frame| (Ok(frame), frames))
            });
            Ok((params, Box::pin(stream)))
        }
    }

    /// adr/0067: the meter counts video frames only towards the frame rate
    /// and every frame towards the bitrate, and reads nothing once the
    /// session ends.
    #[tokio::test]
    async fn the_meter_follows_the_session_and_tells_video_from_audio() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let camera_id = CameraId::new();
        let cams = SqlxCameraRepo::new(pool.clone());
        insert_camera(&cams, camera_id).await;
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let recorder = small_chunk_recorder(
            &pool,
            camera_id,
            Arc::new(OpendalStorage::memory().unwrap()),
            bus.clone(),
        )
        .await;
        let (frames, rx) = tokio::sync::mpsc::channel(16);
        let (restarted_tx, restarted) = tokio::sync::oneshot::channel();
        let stats = falcon_core::CameraStats::new();
        let supervisor = CameraSupervisor::new(
            fast_backoff(camera_id),
            Arc::new(ScriptedIngest {
                camera_id,
                frames: parking_lot::Mutex::new(Some(rx)),
                restarted: parking_lot::Mutex::new(Some(restarted_tx)),
            }),
            recorder,
            Arc::new(cams),
            bus,
            WallClock::shared(),
        )
        .with_meter(stats.track(camera_id));
        let run = tokio::spawn(async move { supervisor.run(CancellationToken::new()).await });

        // Each round is 1,000 bytes of video and 1,000 of audio. Rates cover
        // whole seconds only, so feed the camera until one has passed.
        let feed = async {
            for n in 0u64.. {
                for kind in [
                    FrameKind::Video(falcon_media::VideoCodec::H264),
                    FrameKind::Audio(falcon_media::AudioCodec::Pcm),
                ] {
                    let pts = Duration::from_millis(n * 10);
                    let frame = falcon_media::MediaFrame {
                        payload: bytes::Bytes::from_static(&[0; 1_000]),
                        kind,
                        pts,
                        dts: pts,
                        is_keyframe: n.is_multiple_of(5),
                        received_at: jiff::Timestamp::now(),
                    };
                    frames.send(frame).await.unwrap();
                }
                let stream = stats.snapshot(camera_id).unwrap().stream;
                if let Some(rate) = stream.filter(|r| r.frames_per_second > 0.0) {
                    return rate;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            unreachable!("the feed is endless")
        };
        let rate = tokio::time::timeout(Duration::from_secs(20), feed)
            .await
            .unwrap();
        // 16,000 bits a round over one video frame; a round split by a
        // second's boundary moves it a little, counting audio halves it.
        let per_frame = rate.bits_per_second / rate.frames_per_second;
        assert!((per_frame - 16_000.0).abs() < 4_000.0, "{rate:?}");

        drop(frames);
        tokio::time::timeout(Duration::from_secs(10), restarted)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stats.snapshot(camera_id).unwrap().stream, None);
        run.abort();
    }

    /// #31: a store stalled long enough to fill the write queue degrades
    /// the camera's `camera:{id}` health component, so footage being
    /// dropped is visible while the session itself stays connected.
    #[tokio::test]
    async fn write_queue_drops_degrade_the_cameras_health() {
        use futures::StreamExt as _;

        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let camera_id = CameraId::new();
        let cams = SqlxCameraRepo::new(pool.clone());
        insert_camera(&cams, camera_id).await;
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(1024));
        let mut sub = bus.subscribe();
        let recorder = small_chunk_recorder(
            &pool,
            camera_id,
            Arc::new(StalledStore(OpendalStorage::memory().unwrap())),
            bus.clone(),
        )
        .await;
        let ingest: Arc<dyn CameraIngest> = Arc::new(CountingIngest {
            camera_id,
            frames: 600,
            pulled: Arc::new(AtomicU32::new(0)),
            drained: Arc::new(parking_lot::Mutex::new(None)),
        });
        let supervisor = CameraSupervisor::new(
            SupervisorConfig {
                write_queue_frames: 8,
                ..fast_backoff(camera_id)
            },
            ingest,
            recorder,
            Arc::new(cams),
            bus,
            WallClock::shared(),
        );
        let run = tokio::spawn(async move { supervisor.run(CancellationToken::new()).await });

        let component = format!("camera:{camera_id}");
        let degraded = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(evt) = sub.next().await {
                if let falcon_core::EventPayload::SystemHealth(h) = evt.payload
                    && h.component == component
                    && h.status == falcon_core::HealthStatus::Degraded
                {
                    return true;
                }
            }
            false
        })
        .await;
        run.abort();
        assert_eq!(
            degraded,
            Ok(true),
            "the write queue dropped frames but the camera stayed healthy"
        );
    }

    /// A camera that takes every session and never sends video: each ends as
    /// `ends` says, on a read timeout or cleanly.
    struct SilentIngest {
        camera_id: CameraId,
        times_out: bool,
    }

    #[async_trait]
    impl CameraIngest for SilentIngest {
        fn camera_id(&self) -> CameraId {
            self.camera_id
        }
        async fn start(
            &self,
        ) -> Result<(falcon_media::StreamParameters, FrameStream), StreamError> {
            let (params, _) = SyntheticCameraIngest::new(self.camera_id).start().await?;
            let end = self.times_out.then_some(Err(StreamError::Timeout {
                phase: "read",
                after: Duration::from_secs(30),
            }));
            Ok((params, Box::pin(futures::stream::iter(end))))
        }
    }

    /// Keeps the delays it is asked to sleep, and sleeps none of them.
    #[derive(Default)]
    struct DelayClock {
        delays: parking_lot::Mutex<Vec<Duration>>,
    }

    #[async_trait]
    impl Clock for DelayClock {
        fn now(&self) -> jiff::Timestamp {
            jiff::Timestamp::now()
        }
        async fn sleep(&self, dur: Duration) {
            self.delays.lock().push(dur);
            tokio::task::yield_now().await;
        }
    }

    /// Opening a session is not delivering: a camera that takes every one
    /// and sends no video is never healthy, becomes unhealthy after as many
    /// as one that refuses them, and is asked ever less often.
    #[tokio::test]
    async fn a_camera_that_sends_no_video_becomes_unhealthy() {
        for times_out in [true, false] {
            let pool = Pool::connect_in_memory_for_tests().await.unwrap();
            let camera_id = CameraId::new();
            let cams = SqlxCameraRepo::new(pool.clone());
            insert_camera(&cams, camera_id).await;
            let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(1024));
            let mut events = bus.subscribe();
            let store = Arc::new(OpendalStorage::memory().unwrap());
            let recorder = small_chunk_recorder(&pool, camera_id, store, bus.clone()).await;
            let clock = Arc::new(DelayClock::default());
            let supervisor = CameraSupervisor::new(
                SupervisorConfig {
                    camera_id,
                    unhealthy_after_failures: 4,
                    ..SupervisorConfig::default()
                },
                Arc::new(SilentIngest {
                    camera_id,
                    times_out,
                }),
                recorder,
                Arc::new(cams),
                bus,
                clock.clone(),
            );
            let cancel = CancellationToken::new();
            let run = tokio::spawn({
                let cancel = cancel.clone();
                async move { supervisor.run(cancel).await }
            });

            let mut states = Vec::new();
            let unhealthy = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(event) = events.next().await {
                    if let EventPayload::CameraStateChanged(change) = event.payload {
                        states.push(change.state);
                        if change.state == CameraState::Unhealthy {
                            break;
                        }
                    }
                }
            })
            .await;
            cancel.cancel();
            run.await.unwrap().unwrap();

            assert!(
                unhealthy.is_ok(),
                "never unhealthy (times out: {times_out})"
            );
            assert!(!states.contains(&CameraState::Healthy), "{states:?}");
            // Jittered over [d/2, d], so the third is at least the first's most.
            let delays = clock.delays.lock().clone();
            assert!(delays.get(2) >= Some(&Duration::from_secs(2)), "{delays:?}");
        }
    }

    /// A camera whose first `start` panics, as a malformed DESCRIBE hitting
    /// a parser bug would, and whose later starts serve a synthetic stream.
    /// Reports its second start.
    struct PanickingStartIngest {
        starts: AtomicU32,
        inner: SyntheticCameraIngest,
        restarted: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait]
    impl CameraIngest for PanickingStartIngest {
        fn camera_id(&self) -> CameraId {
            self.inner.camera_id()
        }
        #[allow(clippy::panic)]
        async fn start(
            &self,
        ) -> Result<(falcon_media::StreamParameters, FrameStream), StreamError> {
            if self.starts.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("synthetic DESCRIBE parser panic");
            }
            if let Some(tx) = self.restarted.lock().take() {
                let _ = tx.send(());
            }
            self.inner.start().await
        }
    }

    /// adr/0054: a panic in `ingest.start` is a failed connection. The
    /// supervisor survives it, reconnects, and records the session after.
    #[tokio::test]
    async fn a_panic_in_ingest_start_is_a_failed_connection() {
        use futures::StreamExt as _;

        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let camera_id = CameraId::new();
        let cams = SqlxCameraRepo::new(pool.clone());
        insert_camera(&cams, camera_id).await;
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(256));
        let mut sub = bus.subscribe();
        let recorder = small_chunk_recorder(
            &pool,
            camera_id,
            Arc::new(OpendalStorage::memory().unwrap()),
            bus.clone(),
        )
        .await;
        let (restarted_tx, restarted_rx) = tokio::sync::oneshot::channel();
        let ingest: Arc<dyn CameraIngest> = Arc::new(PanickingStartIngest {
            starts: AtomicU32::new(0),
            inner: SyntheticCameraIngest::new(camera_id)
                .with_frame_interval(Duration::from_millis(2))
                .with_keyframe_every(5)
                .with_total_frames(200),
            restarted: parking_lot::Mutex::new(Some(restarted_tx)),
        });
        let supervisor = CameraSupervisor::new(
            fast_backoff(camera_id),
            ingest,
            recorder,
            Arc::new(cams),
            bus,
            WallClock::shared(),
        );
        let cancel = CancellationToken::new();
        let run = tokio::spawn({
            let cancel = cancel.clone();
            async move { supervisor.run(cancel).await }
        });

        let restarted = tokio::time::timeout(Duration::from_secs(10), restarted_rx).await;
        let recorded = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(evt) = sub.next().await {
                if let falcon_core::EventPayload::SegmentWritten(s) = &evt.payload
                    && s.camera_id == camera_id
                {
                    return true;
                }
            }
            false
        })
        .await;
        let alive = !run.is_finished();
        cancel.cancel();
        let ended = run.await;

        assert!(
            matches!(restarted, Ok(Ok(()))),
            "the camera was never reconnected after its start panicked"
        );
        assert!(alive, "the supervisor died with its ingest's start");
        assert_eq!(recorded, Ok(true), "nothing was recorded after the panic");
        assert!(matches!(ended, Ok(Ok(()))), "{ended:?}");
    }

    /// A gate whose first verdict panics, as a gate or muxer bug inside the
    /// recorder would; every later frame is recorded.
    #[derive(Default)]
    struct PanicOnceGate {
        panicked: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl falcon_media::MotionGate for PanicOnceGate {
        #[allow(clippy::panic)]
        async fn decide(
            &self,
            _frame: &falcon_media::MediaFrame,
        ) -> Result<falcon_media::MotionDecision, StreamError> {
            if !self.panicked.swap(true, Ordering::SeqCst) {
                panic!("synthetic recorder panic");
            }
            Ok(falcon_media::MotionDecision::Record)
        }
        fn name(&self) -> &'static str {
            "panic_once"
        }
    }

    /// A synthetic camera that reports its second start.
    struct ReportingIngest {
        starts: AtomicU32,
        inner: SyntheticCameraIngest,
        restarted: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait]
    impl CameraIngest for ReportingIngest {
        fn camera_id(&self) -> CameraId {
            self.inner.camera_id()
        }
        async fn start(
            &self,
        ) -> Result<(falcon_media::StreamParameters, FrameStream), StreamError> {
            if self.starts.fetch_add(1, Ordering::SeqCst) >= 1
                && let Some(tx) = self.restarted.lock().take()
            {
                let _ = tx.send(());
            }
            self.inner.start().await
        }
    }

    /// adr/0054: a panic inside `Recorder::run` itself, not the pull, fails
    /// the session alone: the supervisor reconnects and records again.
    #[tokio::test]
    async fn a_panic_in_the_recorder_fails_only_its_session() {
        use futures::StreamExt as _;

        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let camera_id = CameraId::new();
        let cams = SqlxCameraRepo::new(pool.clone());
        insert_camera(&cams, camera_id).await;
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(256));
        let mut sub = bus.subscribe();
        let gate = Arc::new(PanicOnceGate::default());
        let recorder = Arc::new(Recorder::new(
            RecorderConfig {
                target_segment_duration: Duration::from_millis(40),
                max_segment_duration: Duration::from_millis(200),
                chunk_duration: Duration::from_millis(200),
                ..RecorderConfig::defaults_for_camera(camera_id)
            },
            Arc::new(ChunkStore::new(
                Arc::new(OpendalStorage::memory().unwrap()),
                Spool::memory(),
            )),
            Arc::new(ConcatSegmentMuxer),
            gate.clone(),
            Arc::new(SqlxSegmentRepo::new(pool.clone())),
            Arc::new(SqlxChunkRepo::new(pool.clone())),
            Arc::new(SqlxRecordingRepo::new(pool.clone())),
            bus.clone(),
        ));
        let (restarted_tx, restarted_rx) = tokio::sync::oneshot::channel();
        let ingest: Arc<dyn CameraIngest> = Arc::new(ReportingIngest {
            starts: AtomicU32::new(0),
            inner: SyntheticCameraIngest::new(camera_id)
                .with_frame_interval(Duration::from_millis(2))
                .with_keyframe_every(5)
                .with_total_frames(200),
            restarted: parking_lot::Mutex::new(Some(restarted_tx)),
        });
        let supervisor = CameraSupervisor::new(
            fast_backoff(camera_id),
            ingest,
            recorder,
            Arc::new(cams),
            bus,
            WallClock::shared(),
        );
        let cancel = CancellationToken::new();
        let run = tokio::spawn({
            let cancel = cancel.clone();
            async move { supervisor.run(cancel).await }
        });

        let restarted = tokio::time::timeout(Duration::from_secs(10), restarted_rx).await;
        let recorded = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(evt) = sub.next().await {
                if let falcon_core::EventPayload::SegmentWritten(s) = &evt.payload
                    && s.camera_id == camera_id
                {
                    return true;
                }
            }
            false
        })
        .await;
        let alive = !run.is_finished();
        cancel.cancel();
        let ended = run.await;

        assert!(
            gate.panicked.load(Ordering::SeqCst),
            "the recorder never reached its gate"
        );
        assert!(
            matches!(restarted, Ok(Ok(()))),
            "the camera was never reconnected after its recorder panicked"
        );
        assert!(alive, "the supervisor died with its recorder");
        assert_eq!(recorded, Ok(true), "nothing was recorded after the panic");
        assert!(matches!(ended, Ok(Ok(()))), "{ended:?}");
    }

    /// A camera whose stream panics on its first poll, as a demuxer or
    /// decoder bug would, and reports its second start.
    struct PanickingIngest {
        camera_id: CameraId,
        starts: AtomicU32,
        restarted: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait]
    impl CameraIngest for PanickingIngest {
        fn camera_id(&self) -> CameraId {
            self.camera_id
        }
        #[allow(clippy::panic)]
        async fn start(
            &self,
        ) -> Result<(falcon_media::StreamParameters, FrameStream), StreamError> {
            if self.starts.fetch_add(1, Ordering::SeqCst) >= 1
                && let Some(tx) = self.restarted.lock().take()
            {
                let _ = tx.send(());
            }
            let (params, _) = SyntheticCameraIngest::new(self.camera_id).start().await?;
            let stream = futures::stream::poll_fn(
                |_| -> std::task::Poll<Option<Result<falcon_media::MediaFrame, StreamError>>> {
                    panic!("synthetic decoder panic")
                },
            );
            Ok((params, Box::pin(stream)))
        }
    }

    /// Reconnect delays double to the cap, each jittered over the upper half
    /// of its base, and a healthy connection starts them again.
    #[test]
    fn reconnect_delays_are_jittered_within_the_backoff() {
        let config = BackoffConfig {
            initial: Duration::from_millis(100),
            max: Duration::from_millis(800),
            multiplier: 2.0,
        };
        let mut backoff = config.start();
        let mut base = config.initial;
        for _ in 0..6 {
            let delay = backoff.next_delay();
            assert!(delay >= base / 2 && delay <= base, "{delay:?} for {base:?}");
            base = (base * 2).min(config.max);
        }
        backoff.reset();
        assert!(backoff.next_delay() <= config.initial);
    }

    /// #31 (c): a panic in one camera's chain is contained to that camera.
    /// Its supervisor restarts the chain like any other failure, and the
    /// camera beside it keeps recording.
    #[tokio::test]
    async fn a_panicking_chain_restarts_and_spares_the_other_cameras() {
        use futures::StreamExt as _;

        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let (broken, healthy) = (CameraId::new(), CameraId::new());
        insert_camera(&cams, broken).await;
        insert_camera(&cams, healthy).await;
        let cams: Arc<dyn CameraRepo> = Arc::new(cams);
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(256));
        let mut sub = bus.subscribe();
        let memory =
            || -> Arc<dyn falcon_storage::Storage> { Arc::new(OpendalStorage::memory().unwrap()) };

        let (restarted_tx, restarted_rx) = tokio::sync::oneshot::channel();
        let broken_chain = CameraSupervisor::new(
            fast_backoff(broken),
            Arc::new(PanickingIngest {
                camera_id: broken,
                starts: AtomicU32::new(0),
                restarted: parking_lot::Mutex::new(Some(restarted_tx)),
            }),
            small_chunk_recorder(&pool, broken, memory(), bus.clone()).await,
            cams.clone(),
            bus.clone(),
            WallClock::shared(),
        );
        let healthy_chain = CameraSupervisor::new(
            fast_backoff(healthy),
            Arc::new(
                SyntheticCameraIngest::new(healthy)
                    .with_frame_interval(Duration::from_millis(2))
                    .with_keyframe_every(5)
                    .with_total_frames(200),
            ),
            small_chunk_recorder(&pool, healthy, memory(), bus.clone()).await,
            cams,
            bus,
            WallClock::shared(),
        );
        let cancel = CancellationToken::new();
        let broken_run = tokio::spawn({
            let cancel = cancel.clone();
            async move { broken_chain.run(cancel).await }
        });
        let healthy_run = tokio::spawn({
            let cancel = cancel.clone();
            async move { healthy_chain.run(cancel).await }
        });

        let restarted = tokio::time::timeout(Duration::from_secs(10), restarted_rx).await;
        let recorded = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(evt) = sub.next().await {
                if let falcon_core::EventPayload::SegmentWritten(s) = &evt.payload
                    && s.camera_id == healthy
                {
                    return true;
                }
            }
            false
        })
        .await;
        let broken_alive = !broken_run.is_finished();
        cancel.cancel();
        let _ = healthy_run.await;
        let _ = broken_run.await;

        assert!(
            matches!(restarted, Ok(Ok(()))),
            "the panicking camera's chain was never restarted"
        );
        assert!(broken_alive, "the panicking camera's supervisor died");
        assert_eq!(
            recorded,
            Ok(true),
            "the camera beside the panicking one stopped recording"
        );
    }
}
