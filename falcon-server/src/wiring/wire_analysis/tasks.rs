//! The supervised tasks of one camera's analysis.

use std::sync::Arc;

use falcon_core::{CameraConfig, CameraId, CameraMeter};
use falcon_ingest::{CameraIngest, KeyframeStream, SubstreamBackoff, run_substream};
use falcon_vision::{
    AnalysisAccessUnit, AnalysisFeed, CameraAnalyzer, CameraAnalyzerConfig, DeviceMotion,
};
use futures::StreamExt as _;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use super::units::{unit_from_frame, unit_from_keyframe};
use super::{ANALYSIS_FEED_CAPACITY, ANALYZER_RESTART_CAUSE, AnalysisRig, ChainTask};

impl AnalysisRig {
    /// The tasks analysing `cfg`, each named for supervision and given as
    /// the factory supervision makes it with: the analyzer, and the task
    /// feeding it, from the substream when the camera has one and from the
    /// main stream's `keyframes` otherwise. Empty when the camera opted out
    /// of detection. `device` is the camera's
    /// [`device_motion`](super::device_motion), which its ONVIF event driver
    /// delivers into; `meter` is told of its analysis (adr/0060).
    pub(crate) fn camera_tasks(
        &self,
        cfg: &CameraConfig,
        substream: Option<Arc<dyn CameraIngest>>,
        keyframes: Option<KeyframeStream>,
        device: Option<Arc<DeviceMotion>>,
        meter: &Arc<CameraMeter>,
        cancel: &CancellationToken,
    ) -> Vec<(&'static str, ChainTask)> {
        if !cfg.detection_enabled {
            return Vec::new();
        }
        // The analysis channel exists once per chain. Its feed and its
        // receiver sit behind locks so a feed or an analyzer made again
        // after one died sends and reads on where the last one stopped,
        // as the process-wide scheduler and audio analyzer do.
        let (feed, rx) = AnalysisFeed::channel(cfg.id, ANALYSIS_FEED_CAPACITY);
        let feed = Arc::new(parking_lot::Mutex::new(feed));
        let feed_task: (&'static str, ChainTask) = match (substream, keyframes) {
            (Some(ingest), _) => {
                let cancel = cancel.clone();
                (
                    "analysis-substream",
                    Box::new(move || {
                        let feed = feed.clone();
                        Some(Box::pin(run_substream(
                            ingest.clone(),
                            SubstreamBackoff::default(),
                            cancel.clone(),
                            move |frame| {
                                if let Some(unit) = unit_from_frame(frame) {
                                    feed.lock().push(unit);
                                }
                            },
                        )) as BoxFuture<'static, ()>)
                    }),
                )
            }
            (None, Some(keyframes)) => {
                let cancel = cancel.clone();
                let keyframes = Arc::new(tokio::sync::Mutex::new(keyframes));
                (
                    "analysis-keyframes",
                    Box::new(move || {
                        let (feed, keyframes) = (feed.clone(), keyframes.clone());
                        let cancel = cancel.clone();
                        Some(Box::pin(async move {
                            let mut keyframes = keyframes.lock_owned().await;
                            loop {
                                tokio::select! {
                                    () = cancel.cancelled() => break,
                                    notice = keyframes.next() => match notice {
                                        Some(n) => {
                                            feed.lock().push(unit_from_keyframe(&n));
                                        }
                                        None => break,
                                    },
                                }
                            }
                        }) as BoxFuture<'static, ()>)
                    }),
                )
            }
            // Nothing to analyse: an analyzer with no feed would end at
            // once and be made again for ever.
            (None, None) => return Vec::new(),
        };
        let config = self.analyzer_config(cfg, device);
        let analyzer = self.restartable_analyzer(cfg.id, config, rx, meter, cancel);
        vec![("camera-analyzer", analyzer), feed_task]
    }

    /// The camera's analyzer as a factory that makes a fresh analyzer over
    /// the shared `rx` each time supervision asks (#31, adr/0054). Every
    /// analyzer after the first degrades `cv:camera:{id}` under
    /// [`ANALYZER_RESTART_CAUSE`] until it has run [`falcon_core::RESTART_MAX`]
    /// without ending; a new analyzer closes the review items the dead one
    /// left open before writing its own.
    pub(super) fn restartable_analyzer(
        &self,
        camera: CameraId,
        config: CameraAnalyzerConfig,
        rx: tokio::sync::mpsc::Receiver<AnalysisAccessUnit>,
        meter: &Arc<CameraMeter>,
        cancel: &CancellationToken,
    ) -> ChainTask {
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        let signal = self.health.component(format!("cv:camera:{camera}"));
        let (scheduler, outputs, health) = (
            self.scheduler.clone(),
            self.outputs.clone(),
            self.health.clone(),
        );
        let (meter, cancel) = (meter.clone(), cancel.clone());
        let mut made = false;
        Box::new(move || {
            let restarted = std::mem::replace(&mut made, true);
            if restarted {
                signal.degrade_cause(
                    ANALYZER_RESTART_CAUSE,
                    "camera analyzer ended unexpectedly and was restarted",
                );
            }
            let analyzer = CameraAnalyzer::new(
                camera,
                config.clone(),
                scheduler.clone(),
                outputs.clone(),
                &health,
            )
            .with_meter(meter.clone());
            let (rx, cancel, signal) = (rx.clone(), cancel.clone(), signal.clone());
            Some(Box::pin(async move {
                let mut rx = rx.lock_owned().await;
                let run = analyzer.run(&mut rx, cancel);
                tokio::pin!(run);
                if restarted {
                    let stable = tokio::select! {
                        () = &mut run => false,
                        () = tokio::time::sleep(falcon_core::RESTART_MAX) => true,
                    };
                    signal.recover_cause(
                        ANALYZER_RESTART_CAUSE,
                        "restarted camera analyzer ran stably or stopped",
                    );
                    if !stable {
                        return;
                    }
                }
                run.await;
            }))
        })
    }
}
