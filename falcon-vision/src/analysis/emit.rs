//! What analysis reports: persisting and publishing detection and face
//! events, and persisting review items, through the `falcon-core` ports
//! (adr/0029-crate-topology.pkl, adr/0038).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use falcon_core::{
    CameraId, Clock, DetectionEvent, DetectionEventRow, DetectionSink, Event, EventBus, EventId,
    EventPayload, FaceGallery, FaceMatchEvent, FaceMatchRow, RecordingCursors, RecordingId,
    ReviewItemId, ReviewSink, SegmentId, StillStore,
};
use metrics::counter;
use tracing::warn;

use super::tracker::Track;
use crate::deferred::{DeferredWrite, DeferredWriteQueue};
use crate::detector::BoundingBox;
use crate::error::CvError;
use crate::face::FaceMatch;

/// The process-wide outputs every camera's analyzer writes to.
#[derive(Clone)]
pub struct AnalysisOutputs {
    pub sink: Arc<dyn DetectionSink>,
    /// Where review items are written (adr/0038).
    pub reviews: Arc<dyn ReviewSink>,
    pub gallery: Arc<dyn FaceGallery>,
    pub event_bus: Arc<dyn EventBus>,
    pub clock: Arc<dyn Clock>,
    /// Where each camera's recording is, to link events to footage.
    pub cursors: Option<RecordingCursors>,
    /// Rows whose insert failed wait here for a retry instead of being lost.
    pub deferred: Option<Arc<DeferredWriteQueue>>,
    /// Where still frames are kept (adr/0065); `None` keeps none.
    pub stills: Option<Arc<dyn StillStore>>,
}

impl std::fmt::Debug for AnalysisOutputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnalysisOutputs").finish_non_exhaustive()
    }
}

/// Per-camera emission state: the (label) debounce.
#[derive(Debug)]
pub(crate) struct Emitter {
    camera_id: CameraId,
    debounce: Duration,
    last_emit: HashMap<String, Instant>,
}

impl Emitter {
    pub(crate) fn new(camera_id: CameraId, debounce: Duration) -> Self {
        Self {
            camera_id,
            debounce,
            last_emit: HashMap::new(),
        }
    }

    pub(crate) fn footage(
        &self,
        outputs: &AnalysisOutputs,
    ) -> (Option<RecordingId>, Option<SegmentId>) {
        outputs
            .cursors
            .as_ref()
            .and_then(|c| c.get(self.camera_id))
            .map_or((None, None), |p| (Some(p.recording_id), Some(p.segment_id)))
    }

    /// Report a newly confirmed track as one detection event under
    /// `review_item_id`, unless the same label was reported within the
    /// debounce. Returns whether it was reported.
    ///
    /// # Errors
    ///
    /// [`CvError::Persistence`] when the insert fails and no deferred queue
    /// can hold the row.
    pub(crate) async fn track_confirmed(
        &mut self,
        outputs: &AnalysisOutputs,
        track: &Track,
        review_item_id: Option<ReviewItemId>,
    ) -> Result<bool, CvError> {
        let now = Instant::now();
        if self
            .last_emit
            .get(&track.label)
            .is_some_and(|last| now.duration_since(*last) < self.debounce)
        {
            counter!("falcon_vision_detections_debounced_total").increment(1);
            return Ok(false);
        }
        let (recording_id, segment_id) = self.footage(outputs);
        let row = DetectionEventRow {
            id: EventId::new(),
            camera_id: self.camera_id,
            recording_id,
            segment_id,
            occurred_at: outputs.clock.now(),
            label: track.label.clone(),
            confidence: track.confidence,
            bbox: track.bbox.as_array(),
            acknowledged_at: None,
            review_item_id,
        };
        if let Err(e) = outputs.sink.insert_detection(&row).await {
            match &outputs.deferred {
                Some(queue) => {
                    warn!(error = %e, row_id = %row.id, "detection insert failed; deferring");
                    queue.enqueue(DeferredWrite::Detection(row.clone()));
                }
                None => return Err(e.into()),
            }
        }
        self.last_emit.insert(track.label.clone(), now);
        outputs.event_bus.publish(Event::with_identity(
            row.id,
            row.occurred_at,
            EventPayload::DetectionEvent(DetectionEvent {
                camera_id: self.camera_id,
                recording_id,
                segment_id,
                label: row.label.clone(),
                confidence: row.confidence,
                bbox: row.bbox,
                review_item_id,
            }),
        ));
        counter!("falcon_cv_detection_events_total", "label" => row.label).increment(1);
        Ok(true)
    }

    /// Report a face match found on a tracked person while `review_item_id`
    /// was open.
    ///
    /// # Errors
    ///
    /// [`CvError::Persistence`] when the gallery lookup fails, or the insert
    /// fails with no deferred queue.
    pub(crate) async fn face_matched(
        &self,
        outputs: &AnalysisOutputs,
        found: &FaceMatch,
        bbox: BoundingBox,
        review_item_id: Option<ReviewItemId>,
    ) -> Result<(), CvError> {
        let name = outputs
            .gallery
            .get_identity(found.identity_id)
            .await?
            .map_or_else(|| "unknown".to_string(), |i| i.name);
        let (recording_id, segment_id) = self.footage(outputs);
        let row = FaceMatchRow {
            id: EventId::new(),
            camera_id: self.camera_id,
            recording_id,
            review_item_id,
            segment_id,
            identity_id: found.identity_id,
            enrollment_id: found.enrollment_id,
            occurred_at: outputs.clock.now(),
            similarity: found.similarity,
            bbox: bbox.as_array(),
            acknowledged_at: None,
        };
        if let Err(e) = outputs.sink.record_face_match(&row).await {
            match &outputs.deferred {
                Some(queue) => {
                    warn!(error = %e, row_id = %row.id, "face match insert failed; deferring");
                    queue.enqueue(DeferredWrite::FaceMatch(row.clone()));
                }
                None => return Err(e.into()),
            }
        }
        outputs.event_bus.publish(Event::with_identity(
            row.id,
            row.occurred_at,
            EventPayload::FaceMatchEvent(FaceMatchEvent {
                camera_id: self.camera_id,
                recording_id,
                segment_id,
                identity_id: found.identity_id,
                enrollment_id: found.enrollment_id,
                identity_name: name,
                similarity: found.similarity,
                bbox: row.bbox,
            }),
        ));
        counter!("falcon_cv_face_matches_total").increment(1);
        Ok(())
    }
}
