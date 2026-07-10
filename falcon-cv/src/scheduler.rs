//! Detection scheduler.
//!
//! Subscribes to a [`KeyframeNotice`] stream coming from `falcon-stream`'s
//! `KeyframeBroadcaster`. For each keyframe:
//!
//! 1. Decode the NAL into pixels via a [`KeyframeDecoder`].
//! 2. Run object detection.
//! 3. For each detection, debounce per (camera, label) and (if novel)
//!    persist a `DetectionEventRow` and publish a `DetectionEvent` on the
//!    bus.
//! 4. If face recognition is enabled, run the face detector + embedder +
//!    matcher and emit `FaceMatchEvent`s for each successful match.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use falcon_core::{
    CameraId, Clock, DetectionEvent, Event, EventBus, EventId, EventPayload, FaceMatchEvent,
};
use falcon_db::{DetectionEventRow, DetectionRepo, FaceMatchRow, FaceRepo};
use futures::{Stream, StreamExt as _};
use image::DynamicImage;
use metrics::{counter, histogram};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, instrument, warn};

use crate::decoder::KeyframeDecoder;
use crate::detector::{Detection, ObjectDetector};
use crate::error::CvError;
use crate::face::{FaceDetector, FaceEmbedder, FaceMatcher};

/// Configuration for the scheduler.
#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    /// Skip detection runs that arrive within this window of the previous
    /// emission for the same (camera, label). Applies AFTER inference; the
    /// inference itself still runs every keyframe so latency stays low.
    pub event_debounce: Duration,
    /// Min confidence to emit a detection event.
    pub min_confidence: f32,
    /// Whether to run face recognition on the same keyframes.
    pub face_enabled: bool,
    /// Max face matches to emit per frame.
    pub max_faces_per_frame: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            event_debounce: Duration::from_secs(10),
            min_confidence: 0.45,
            face_enabled: true,
            max_faces_per_frame: 8,
        }
    }
}

/// Lightweight keyframe descriptor accepted by [`DetectionScheduler::run`].
/// Mirrors `falcon_stream::KeyframeNotice` but avoids a dependency cycle.
#[derive(Debug, Clone)]
pub struct SchedulerKeyframe {
    pub camera_id: CameraId,
    pub payload: bytes::Bytes,
}

pub struct DetectionScheduler {
    config: SchedulerConfig,
    decoder: Arc<dyn KeyframeDecoder>,
    detector: Arc<dyn ObjectDetector>,
    face_detector: Option<Arc<dyn FaceDetector>>,
    face_embedder: Option<Arc<dyn FaceEmbedder>>,
    face_matcher: Option<Arc<dyn FaceMatcher>>,
    detections_repo: Arc<dyn DetectionRepo>,
    faces_repo: Arc<dyn FaceRepo>,
    event_bus: Arc<dyn EventBus>,
    clock: Arc<dyn Clock>,
    last_emit: Mutex<HashMap<(CameraId, String), Instant>>,
}

impl std::fmt::Debug for DetectionScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DetectionScheduler")
            .field("detector", &self.detector.name())
            .field("decoder", &self.decoder.name())
            .field("face_enabled", &self.config.face_enabled)
            .finish_non_exhaustive()
    }
}

impl DetectionScheduler {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: SchedulerConfig,
        decoder: Arc<dyn KeyframeDecoder>,
        detector: Arc<dyn ObjectDetector>,
        face_detector: Option<Arc<dyn FaceDetector>>,
        face_embedder: Option<Arc<dyn FaceEmbedder>>,
        face_matcher: Option<Arc<dyn FaceMatcher>>,
        detections_repo: Arc<dyn DetectionRepo>,
        faces_repo: Arc<dyn FaceRepo>,
        event_bus: Arc<dyn EventBus>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            config,
            decoder,
            detector,
            face_detector,
            face_embedder,
            face_matcher,
            detections_repo,
            faces_repo,
            event_bus,
            clock,
            last_emit: Mutex::new(HashMap::new()),
        }
    }

    /// Drive the scheduler until `cancel` fires or the keyframe stream ends.
    #[instrument(skip_all)]
    pub async fn run<S>(&self, mut keyframes: S, cancel: CancellationToken) -> Result<(), CvError>
    where
        S: Stream<Item = SchedulerKeyframe> + Unpin + Send,
    {
        info!(
            detector = self.detector.name(),
            "detection scheduler started"
        );
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    debug!("scheduler cancellation requested");
                    return Ok(());
                }
                next = keyframes.next() => match next {
                    None => {
                        info!("keyframe stream ended");
                        return Ok(());
                    }
                    Some(kf) => {
                        if let Err(e) = self.handle_one(&kf).await {
                            warn!(camera_id = %kf.camera_id, error = %e, "keyframe handling failed");
                            counter!("falcon_cv_keyframe_errors_total").increment(1);
                        }
                    }
                }
            }
        }
    }

    #[instrument(skip(self, kf), fields(camera_id = %kf.camera_id, bytes = kf.payload.len()))]
    async fn handle_one(&self, kf: &SchedulerKeyframe) -> Result<(), CvError> {
        let started = std::time::Instant::now();
        let image = self.decoder.decode(&kf.payload).await?;
        let detect_started = std::time::Instant::now();
        let detections = self.detector.detect(image.clone()).await?;
        histogram!("falcon_cv_detect_seconds", "detector" => self.detector.name())
            .record(detect_started.elapsed().as_secs_f64());
        self.emit_detections(kf.camera_id, detections).await?;
        if self.config.face_enabled {
            if let Err(e) = self.run_face_pipeline(kf.camera_id, image).await {
                warn!(error = %e, "face pipeline failed for keyframe");
            }
        }
        histogram!("falcon_cv_keyframe_total_seconds").record(started.elapsed().as_secs_f64());
        counter!("falcon_cv_keyframes_processed_total").increment(1);
        Ok(())
    }

    async fn emit_detections(
        &self,
        camera_id: CameraId,
        detections: Vec<Detection>,
    ) -> Result<(), CvError> {
        for det in detections {
            if det.confidence < self.config.min_confidence {
                continue;
            }
            let key = (camera_id, det.label.clone());
            let now = Instant::now();
            let should_emit = {
                let mut guard = self.last_emit.lock();
                match guard.get(&key).copied() {
                    Some(last) if now.duration_since(last) < self.config.event_debounce => false,
                    _ => {
                        guard.insert(key.clone(), now);
                        true
                    }
                }
            };
            if !should_emit {
                continue;
            }
            let row = DetectionEventRow {
                id: EventId::new(),
                camera_id,
                recording_id: None,
                segment_id: None,
                occurred_at: self.clock.now(),
                label: det.label.clone(),
                confidence: det.confidence,
                bbox: det.bbox.as_array(),
                acknowledged_at: None,
            };
            self.detections_repo.insert(&row).await?;
            // Publish the envelope with the persisted row's identity so a
            // subscriber's Event.id matches the DB row (correlation /
            // acknowledgeDetection). See api/graphql.md.
            self.event_bus.publish(Event::with_identity(
                row.id,
                row.occurred_at,
                EventPayload::DetectionEvent(DetectionEvent {
                    camera_id,
                    recording_id: None,
                    segment_id: None,
                    label: det.label.clone(),
                    confidence: det.confidence,
                    bbox: det.bbox.as_array(),
                }),
            ));
            counter!("falcon_cv_detection_events_total",
                "label" => det.label.clone())
            .increment(1);
        }
        Ok(())
    }

    async fn run_face_pipeline(
        &self,
        camera_id: CameraId,
        image: DynamicImage,
    ) -> Result<(), CvError> {
        let (Some(detector), Some(embedder), Some(matcher)) =
            (&self.face_detector, &self.face_embedder, &self.face_matcher)
        else {
            return Ok(());
        };
        let faces = detector.detect_faces(image.clone()).await?;
        let mut emitted = 0usize;
        for face in faces.into_iter().take(self.config.max_faces_per_frame) {
            let crop = crop_face(&image, &face.bbox);
            let embedding = embedder.embed(crop).await?;
            let Some(m) = matcher.match_face(&embedding).await? else {
                continue;
            };
            let identity = self.faces_repo.get_identity(m.identity_id).await?;
            let name = identity
                .map(|i| i.name)
                .unwrap_or_else(|| "unknown".to_string());
            let now = self.clock.now();
            let row = FaceMatchRow {
                id: EventId::new(),
                camera_id,
                identity_id: m.identity_id,
                enrollment_id: m.enrollment_id,
                occurred_at: now,
                similarity: m.similarity,
                bbox: face.bbox.as_array(),
                acknowledged_at: None,
            };
            self.faces_repo.record_match(&row).await?;
            // Publish with the persisted row's identity (see api/graphql.md).
            self.event_bus.publish(Event::with_identity(
                row.id,
                row.occurred_at,
                EventPayload::FaceMatchEvent(FaceMatchEvent {
                    camera_id,
                    identity_id: m.identity_id,
                    enrollment_id: m.enrollment_id,
                    identity_name: name,
                    similarity: m.similarity,
                    bbox: face.bbox.as_array(),
                }),
            ));
            emitted += 1;
        }
        if emitted > 0 {
            counter!("falcon_cv_face_matches_total").increment(emitted as u64);
        }
        Ok(())
    }
}

fn crop_face(image: &DynamicImage, bbox: &crate::detector::BoundingBox) -> DynamicImage {
    let w = image.width() as f32;
    let h = image.height() as f32;
    let x0 = bbox.xmin.max(0.0).min(w - 1.0).round() as u32;
    let y0 = bbox.ymin.max(0.0).min(h - 1.0).round() as u32;
    let x1 = bbox.xmax.max(0.0).min(w).round() as u32;
    let y1 = bbox.ymax.max(0.0).min(h).round() as u32;
    if x1 <= x0 || y1 <= y0 {
        return image.clone();
    }
    image.crop_imm(x0, y0, x1 - x0, y1 - y0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::sync::Arc;

    use chrono::Utc;
    use falcon_core::{BroadcastEventBus, CameraId, EventBus, EventPayload, WallClock};
    use falcon_db::{
        FaceEnrollment, FaceIdentity, FaceRepo, Pool, SqlxDetectionRepo, SqlxFaceRepo,
    };
    use futures::stream;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::decoder::ConstantDecoder;
    use crate::detector::{BoundingBox, Detection, StubObjectDetector};
    use crate::face::{FaceDetection, StubFaceDetector, StubFaceEmbedder};
    use crate::matcher::CosineFaceMatcher;

    fn detection(label: &str, conf: f32) -> Detection {
        Detection {
            label: label.into(),
            confidence: conf,
            bbox: BoundingBox {
                xmin: 0.0,
                ymin: 0.0,
                xmax: 10.0,
                ymax: 10.0,
            },
        }
    }

    async fn scheduler_with(
        detector: Arc<dyn ObjectDetector>,
        face_detector: Option<Arc<dyn FaceDetector>>,
        face_embedder: Option<Arc<dyn FaceEmbedder>>,
        face_matcher: Option<Arc<dyn FaceMatcher>>,
        debounce: Duration,
    ) -> (
        DetectionScheduler,
        Arc<dyn DetectionRepo>,
        Arc<dyn FaceRepo>,
        Arc<dyn EventBus>,
    ) {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let detections: Arc<dyn DetectionRepo> = Arc::new(SqlxDetectionRepo::new(pool.clone()));
        let faces: Arc<dyn FaceRepo> = Arc::new(SqlxFaceRepo::new(pool));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                event_debounce: debounce,
                min_confidence: 0.5,
                face_enabled: face_detector.is_some(),
                max_faces_per_frame: 4,
            },
            Arc::new(ConstantDecoder::default()),
            detector,
            face_detector,
            face_embedder,
            face_matcher,
            detections.clone(),
            faces.clone(),
            bus.clone(),
            WallClock::shared(),
        );
        (scheduler, detections, faces, bus)
    }

    #[tokio::test]
    async fn detection_events_persisted_and_published() {
        let detector: Arc<dyn ObjectDetector> = Arc::new(StubObjectDetector::new(vec![
            detection("person", 0.9),
            detection("car", 0.8),
        ]));
        let (scheduler, det_repo, _face_repo, bus) =
            scheduler_with(detector, None, None, None, Duration::from_millis(0)).await;
        let mut sub = bus.subscribe();
        let camera_id = CameraId::new();
        let keyframes = stream::iter(vec![SchedulerKeyframe {
            camera_id,
            payload: bytes::Bytes::from_static(b"key"),
        }]);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            // Allow some events to fire then cancel.
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_clone.cancel();
        });
        scheduler.run(keyframes, cancel).await.unwrap();
        let rows = det_repo
            .list(&falcon_db::DetectionFilter::default(), 10, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);

        let mut received = Vec::new();
        while let Ok(Some(evt)) = tokio::time::timeout(
            Duration::from_millis(20),
            tokio_stream::StreamExt::next(&mut sub),
        )
        .await
        {
            if let EventPayload::DetectionEvent(d) = evt.payload {
                received.push(d.label);
            }
        }
        assert!(received.contains(&"person".to_string()));
        assert!(received.contains(&"car".to_string()));
    }

    #[tokio::test]
    async fn debounce_suppresses_repeated_labels() {
        let detector: Arc<dyn ObjectDetector> =
            Arc::new(StubObjectDetector::new(vec![detection("person", 0.9)]));
        let (scheduler, det_repo, _faces, _bus) =
            scheduler_with(detector, None, None, None, Duration::from_secs(60)).await;
        let camera_id = CameraId::new();
        let keyframes = stream::iter(vec![
            SchedulerKeyframe {
                camera_id,
                payload: bytes::Bytes::from_static(b"a"),
            },
            SchedulerKeyframe {
                camera_id,
                payload: bytes::Bytes::from_static(b"b"),
            },
            SchedulerKeyframe {
                camera_id,
                payload: bytes::Bytes::from_static(b"c"),
            },
        ]);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_clone.cancel();
        });
        scheduler.run(keyframes, cancel).await.unwrap();
        let rows = det_repo
            .list(&falcon_db::DetectionFilter::default(), 10, 0)
            .await
            .unwrap();
        // Despite 3 keyframes, only one detection persisted due to debounce.
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn face_pipeline_emits_match_event() {
        let detector: Arc<dyn ObjectDetector> = Arc::new(StubObjectDetector::new(vec![]));
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let face_repo: Arc<dyn FaceRepo> = Arc::new(SqlxFaceRepo::new(pool.clone()));
        let identity = FaceIdentity {
            id: falcon_core::FaceIdentityId::new(),
            name: "Alice".into(),
            description: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        face_repo.create_identity(&identity).await.unwrap();
        let enrollment = FaceEnrollment {
            id: falcon_core::FaceEnrollmentId::new(),
            identity_id: identity.id,
            embedding: vec![1.0, 0.0, 0.0, 0.0],
            source_storage_key: None,
            created_at: Utc::now(),
        };
        face_repo.add_enrollment(&enrollment).await.unwrap();

        let face_detector: Arc<dyn FaceDetector> = Arc::new(StubFaceDetector {
            faces: vec![FaceDetection {
                bbox: BoundingBox {
                    xmin: 0.0,
                    ymin: 0.0,
                    xmax: 50.0,
                    ymax: 50.0,
                },
                confidence: 0.95,
            }],
        });
        let face_embedder: Arc<dyn FaceEmbedder> = Arc::new(StubFaceEmbedder::one_hot(4, 0));
        let matcher = CosineFaceMatcher::new(face_repo.clone(), 0.9);
        matcher.refresh().await.unwrap();
        let face_matcher: Arc<dyn FaceMatcher> = Arc::new(matcher);

        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                face_enabled: true,
                event_debounce: Duration::from_millis(0),
                min_confidence: 0.5,
                max_faces_per_frame: 4,
            },
            Arc::new(ConstantDecoder::default()),
            detector,
            Some(face_detector),
            Some(face_embedder),
            Some(face_matcher),
            Arc::new(SqlxDetectionRepo::new(pool.clone())),
            face_repo.clone(),
            bus.clone(),
            WallClock::shared(),
        );
        let mut sub = bus.subscribe();
        let camera_id = CameraId::new();
        let keyframes = stream::iter(vec![SchedulerKeyframe {
            camera_id,
            payload: bytes::Bytes::from_static(b"k"),
        }]);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_clone.cancel();
        });
        scheduler.run(keyframes, cancel).await.unwrap();

        let mut got_match = false;
        while let Ok(Some(evt)) = tokio::time::timeout(
            Duration::from_millis(20),
            tokio_stream::StreamExt::next(&mut sub),
        )
        .await
        {
            if let EventPayload::FaceMatchEvent(m) = &evt.payload {
                assert_eq!(m.identity_name, "Alice");
                got_match = true;
            }
        }
        assert!(got_match);
        let matches = face_repo
            .list_matches_for_identity(identity.id, 10)
            .await
            .unwrap();
        assert_eq!(matches.len(), 1);
    }
}
