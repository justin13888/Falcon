//! Per-camera supervisor.
//!
//! Each [`CameraSupervisor`] wraps a single [`CameraIngest`] and a
//! [`Recorder`] and keeps them alive across upstream disconnects, with
//! exponential backoff between restarts and DB state updates so the
//! GraphQL API can show the right camera state.

use std::sync::Arc;
use std::time::Duration;

use falcon_core::{CameraId, Clock, Event};
use falcon_core::{CameraState, CameraStateChangedEvent, EventBus, EventPayload, HealthSignal};
use falcon_db::CameraRepo;
use metrics::counter;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

use falcon_media::StreamError;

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
    /// in the DB so the GraphQL API can surface it.
    pub unhealthy_after_failures: u32,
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

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            camera_id: CameraId::new(),
            backoff: BackoffConfig::default(),
            unhealthy_after_failures: 3,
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
    /// without touching the recording path (stream/keyframes.md,
    /// stream/supervision.md).
    keyframe_broadcaster: Option<Arc<KeyframeBroadcaster>>,
    /// When present, the stream is additionally wrapped with
    /// [`falcon_ingest::tee_audio`] so audio frames fan out to the sound
    /// classification consumer — non-blocking `try_send`, so the analyzer
    /// can never backpressure recording (cv/audio.md D3).
    audio_tee: Option<tokio::sync::mpsc::Sender<falcon_ingest::AudioFrameNotice>>,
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
        }
    }

    /// Install the keyframe tee: every ingest frame stream is wrapped with
    /// [`tee_keyframes`] before it reaches the recorder, republishing each
    /// keyframe on `broadcaster` for the CV pipeline. Without this the chain
    /// records but broadcasts nothing (stream/supervision.md Design,
    /// stream/keyframes.md).
    #[must_use]
    pub fn with_keyframe_broadcaster(mut self, broadcaster: Arc<KeyframeBroadcaster>) -> Self {
        self.keyframe_broadcaster = Some(broadcaster);
        self
    }

    /// Install the audio tee: every ingest frame stream is additionally
    /// wrapped with [`falcon_ingest::tee_audio`], republishing each audio
    /// frame to the sound-event classification consumer (cv/audio.md;
    /// [stream/recording] "Audio track" — a separate tee, structurally
    /// isolated from recording). A camera with no audio stream simply
    /// produces no notices.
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
        let mut delay = self.config.backoff.initial;
        // Edge-triggered `camera:{id}` health component (core/event-bus.md):
        // one Degraded on crossing `unhealthy_after_failures`, one Up on the
        // reconnect that follows — never a repeat per retry iteration.
        let health = HealthSignal::new(
            format!("camera:{}", self.config.camera_id),
            self.event_bus.clone(),
        );

        loop {
            if cancel.is_cancelled() {
                self.mark_state(CameraState::Disabled, Some("shutdown".into()))
                    .await;
                return Ok(());
            }

            self.mark_state(CameraState::Connecting, None).await;
            match self.ingest.start().await {
                Ok((params, stream)) => {
                    self.mark_state(CameraState::Healthy, None).await;
                    health.recover(format!(
                        "reconnected after {consecutive_failures} consecutive failures"
                    ));
                    consecutive_failures = 0;
                    delay = self.config.backoff.initial;
                    // Install the keyframe tee inside the supervised chain:
                    // ingest -> tee_keyframes -> recorder. The tee publishes
                    // every keyframe on the shared broadcaster (feeding the CV
                    // scheduler) and passes all frames through untouched, so
                    // recording is never blocked or altered
                    // (stream/keyframes.md Design, stream/supervision.md).
                    let stream: FrameStream = match &self.keyframe_broadcaster {
                        Some(broadcaster) => Box::pin(tee_keyframes(
                            self.config.camera_id,
                            Arc::new(params.clone()),
                            broadcaster.clone(),
                            stream,
                        )),
                        None => stream,
                    };
                    // Audio tee (cv/audio.md): fan audio frames out to the
                    // classification consumer. Composes with the keyframe
                    // tee; both pass every frame through untouched.
                    let stream: FrameStream = match &self.audio_tee {
                        Some(tx) => Box::pin(falcon_ingest::tee_audio(
                            self.config.camera_id,
                            Arc::new(params.clone()),
                            tx.clone(),
                            stream,
                        )),
                        None => stream,
                    };
                    match self.recorder.run(params, stream, cancel.clone()).await {
                        Ok(_recording_id) => {
                            info!("ingest ended cleanly; will reconnect");
                        }
                        Err(RecordError::Stream(StreamError::Shutdown)) => {
                            self.mark_state(CameraState::Disabled, Some("shutdown".into()))
                                .await;
                            return Ok(());
                        }
                        Err(err) => {
                            warn!(%err, "recorder loop failed; will retry");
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
            debug!(?delay, "backing off before reconnect");
            tokio::select! {
                () = cancel.cancelled() => {
                    self.mark_state(CameraState::Disabled, Some("shutdown".into())).await;
                    return Ok(());
                }
                () = self.clock.sleep(delay) => {}
            }
            delay = compute_next_delay(delay, &self.config.backoff);
        }
    }

    async fn mark_state(&self, state: CameraState, detail: Option<String>) {
        if let Err(e) = self
            .cameras
            .set_state(self.config.camera_id, state, detail.clone())
            .await
        {
            error!(%e, "failed to persist camera state");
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

fn compute_next_delay(current: Duration, config: &BackoffConfig) -> Duration {
    let next_ms =
        (current.as_secs_f64() * 1000.0 * config.multiplier).min(config.max.as_secs_f64() * 1000.0);
    Duration::from_millis(next_ms as u64)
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

    /// S43: crossing `unhealthy_after_failures` publishes exactly one
    /// `SystemHealth{Degraded}` for `camera:{id}`, and the reconnect that
    /// follows publishes exactly one `SystemHealth{Up}` — the edge-triggered
    /// `HealthSignal` contract (core/event-bus.md).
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

    /// S21: the supervised chain installs `tee_keyframes` between ingest and
    /// recorder, so a subscriber to the shared `KeyframeBroadcaster` observes
    /// every keyframe the camera produces while the recorder still runs
    /// (stream/keyframes.md Design, stream/supervision.md Design).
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
}
