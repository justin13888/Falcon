//! Finding and matching faces in a decoded keyframe.

use falcon_core::{CameraId, Event, EventId, EventPayload, FaceMatchEvent, FaceMatchRow};
use image::DynamicImage;
use metrics::counter;
use tracing::{debug, warn};

use super::DetectionScheduler;
use crate::deferred::DeferredWrite;
use crate::error::CvError;
use crate::face_align::align_face;

impl DetectionScheduler {
    pub(super) async fn run_face_pipeline(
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
            let Some(crop) = face.landmarks.and_then(|l| align_face(&image, &l)) else {
                debug!("a face has no landmarks to align it by; not matched");
                continue;
            };
            let embedding = embedder.embed(crop).await?;
            let Some(m) = matcher.match_face(&embedding).await?.matched() else {
                continue;
            };
            let identity = self.gallery.get_identity(m.identity_id).await?;
            let name = identity
                .map(|i| i.name)
                .unwrap_or_else(|| "unknown".to_string());
            let now = self.clock.now();
            // One read for both the row and the envelope, as in
            // `emit_detections`.
            let (recording_id, segment_id) = self.footage_for(camera_id);
            let row = FaceMatchRow {
                id: EventId::new(),
                camera_id,
                recording_id,
                review_item_id: None,
                segment_id,
                identity_id: m.identity_id,
                enrollment_id: m.enrollment_id,
                occurred_at: now,
                similarity: m.similarity,
                bbox: face.bbox.as_array(),
                acknowledged_at: None,
            };
            if let Err(e) = self.sink.record_face_match(&row).await {
                match &self.deferred {
                    Some(queue) => {
                        warn!(error = %e, row_id = %row.id,
                            "face match insert failed; deferring row for retry");
                        queue.enqueue(DeferredWrite::FaceMatch(row.clone()));
                    }
                    None => return Err(e.into()),
                }
            }
            // Publish with the persisted row's identity (see api/graphql.md);
            // deferred rows still publish immediately (see emit_detections).
            self.event_bus.publish(Event::with_identity(
                row.id,
                row.occurred_at,
                EventPayload::FaceMatchEvent(FaceMatchEvent {
                    camera_id,
                    recording_id,
                    segment_id,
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
