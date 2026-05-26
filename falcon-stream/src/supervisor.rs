//! Per-camera supervisor.
//!
//! Each [`CameraSupervisor`] wraps a single [`CameraIngest`] and a
//! [`Recorder`] and keeps them alive across upstream disconnects, with
//! exponential backoff between restarts and DB state updates so the
//! GraphQL API can show the right camera state.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use falcon_core::event_bus::{
    CameraState, CameraStateChangedEvent, EventBus, EventPayload, HealthStatus, SystemHealthEvent,
};
use falcon_core::{CameraId, Clock, Event};
use falcon_db::{CameraDbState, CameraRepo};
use metrics::counter;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

use crate::error::StreamError;
use crate::ingest::CameraIngest;
use crate::recorder::Recorder;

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
        }
    }

    /// Run forever until `cancel` is tripped. Each iteration opens the
    /// camera, drives the recorder, and on failure waits with exponential
    /// backoff before retrying.
    #[instrument(skip_all, fields(camera_id = %self.config.camera_id))]
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), StreamError> {
        let mut consecutive_failures: u32 = 0;
        let mut delay = self.config.backoff.initial;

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
                    consecutive_failures = 0;
                    delay = self.config.backoff.initial;
                    match self.recorder.run(params, stream, cancel.clone()).await {
                        Ok(_recording_id) => {
                            info!("ingest ended cleanly; will reconnect");
                        }
                        Err(StreamError::Shutdown) => {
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
                self.event_bus
                    .publish(Event::new(EventPayload::SystemHealth(SystemHealthEvent {
                        component: format!("camera:{}", self.config.camera_id),
                        status: HealthStatus::Degraded,
                        detail: Some(format!(
                            "{consecutive_failures} consecutive ingest failures"
                        )),
                    })));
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
        let db_state = match state {
            CameraState::Connecting => CameraDbState::Connecting,
            CameraState::Healthy => CameraDbState::Healthy,
            CameraState::Degraded => CameraDbState::Degraded,
            CameraState::Unhealthy => CameraDbState::Unhealthy,
            CameraState::Disabled => CameraDbState::Disabled,
        };
        if let Err(e) = self
            .cameras
            .set_state(self.config.camera_id, db_state, detail.clone())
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
        let _ = self.clock.now(); // surface clock usage; supports TestClock paths
        let _ = Utc::now();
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
    use falcon_db::{Pool, SqlxCameraRepo, SqlxRecordingRepo, SqlxSegmentRepo};
    use falcon_storage::OpendalStorage;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::ingest::{CameraIngest, FrameStream, SyntheticCameraIngest};
    use crate::motion::AlwaysRecord;
    use crate::muxer::ConcatSegmentMuxer;
    use crate::recorder::{Recorder, RecorderConfig};
    use crate::test_helpers::insert_camera;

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
        ) -> Result<(crate::frame::StreamParameters, FrameStream), StreamError> {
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

        let storage = Arc::new(OpendalStorage::memory().unwrap());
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
        assert_eq!(final_state.state, CameraDbState::Disabled);
    }
}
