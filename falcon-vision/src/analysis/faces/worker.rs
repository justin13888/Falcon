//! Looking at tracked people's faces beside analysis, never in its way
//! (adr/0074).
//!
//! [`FaceWatch`] lives in the analyzer. It hands frames to a task of its own
//! and drops the ones that come while that task is busy, so however slow the
//! face models are, detections, review items and alerts are not held up.

mod watch;

use std::collections::HashMap;
use std::time::Duration;

use falcon_core::{
    CameraId, FaceLabel, FaceSightingId, FaceSightingRow, RecordingId, ReviewItemId, SegmentId,
    UnassignedFace, UnassignedFaceId,
};
use jiff::Timestamp;
use metrics::counter;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::tally::{Finding, Tally};
use super::{FaceStack, SeenFace};
use crate::analysis::emit::{AnalysisOutputs, face_matched, face_seen, record_sighting};
use crate::analysis::stills::encode_jpeg;
use crate::detector::BoundingBox;
use crate::face::{FaceEmbedding, FaceMatch};

pub(in crate::analysis) use watch::FaceWatch;
use watch::{Look, Message};

/// Looks in a row that show no usable face before a person is looked at only
/// every [`RETRY_EVERY`]: most of them have their back turned.
const FRUITLESS_LOOKS: u32 = 3;
/// Media time between the looks at such a person.
const RETRY_EVERY: Duration = Duration::from_secs(1);
/// How long a stopping analyzer waits for the last faces to be stored.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// JPEG quality of a kept face.
const THUMBNAIL_QUALITY: u8 = 90;

/// When a frame was looked at and what was going on then.
#[derive(Debug, Clone, Copy)]
pub(in crate::analysis) struct Moment {
    pub(in crate::analysis) at: Timestamp,
    pub(in crate::analysis) recording_id: Option<RecordingId>,
    pub(in crate::analysis) segment_id: Option<SegmentId>,
    pub(in crate::analysis) review_item_id: Option<ReviewItemId>,
}

/// The best usable view of somebody's face so far.
struct Best {
    quality: f32,
    seen_at: Timestamp,
    embedding: FaceEmbedding,
    crop: image::DynamicImage,
}

/// What is known of one tracked person.
struct Person {
    tally: Tally,
    /// `Some` once a face was seen.
    sighting: Option<FaceSightingRow>,
    /// Kept only while there is a memory to give it to.
    best: Option<Best>,
    /// Looks in a row without a usable face.
    fruitless: u32,
    /// The media time of the last look.
    looked_at: Duration,
    /// Nothing more is to be learnt.
    settled: bool,
}

impl Person {
    fn due(&self, pts: Duration) -> bool {
        !self.settled
            && (self.fruitless < FRUITLESS_LOOKS || pts.abs_diff(self.looked_at) >= RETRY_EVERY)
    }
}

/// The task: every person in view and what their frames added up to.
struct Worker {
    camera_id: CameraId,
    stack: FaceStack,
    outputs: AnalysisOutputs,
    people: HashMap<u64, Person>,
}

impl Worker {
    async fn run(mut self, mut inbox: mpsc::UnboundedReceiver<Message>) {
        while let Some(message) = inbox.recv().await {
            match message {
                Message::Look(look) => {
                    for (track, bbox) in &look.people {
                        self.look(*track, bbox, &look).await;
                    }
                }
                Message::During(track, item) => self.link(track, item).await,
                Message::Lost(track) => {
                    if let Some(person) = self.people.remove(&track) {
                        self.keep(person).await;
                    }
                }
            }
        }
        for (_, person) in std::mem::take(&mut self.people) {
            self.keep(person).await;
        }
    }

    /// Link what was seen of a person's face to a review item that opened
    /// since. A face first seen later names its item itself.
    async fn link(&self, track: u64, item: ReviewItemId) {
        let sighting = self.people.get(&track).and_then(|p| p.sighting.as_ref());
        if let Some(sighting) = sighting {
            let linked = FaceSightingRow {
                review_item_id: Some(item),
                ..sighting.clone()
            };
            record_sighting(&self.outputs, &linked).await;
        }
    }

    async fn look(&mut self, track: u64, bbox: &BoundingBox, look: &Look) {
        let pts = look.frame.pts();
        let mut person = self.people.remove(&track).unwrap_or_else(|| Person {
            tally: Tally::new(self.stack.rules.match_frames),
            sighting: None,
            best: None,
            fruitless: 0,
            looked_at: Duration::ZERO,
            settled: false,
        });
        if person.due(pts) {
            person.looked_at = pts;
            self.look_closely(&mut person, bbox, look).await;
        }
        self.people.insert(track, person);
    }

    async fn look_closely(&self, person: &mut Person, bbox: &BoundingBox, look: &Look) {
        person.fruitless = person.fruitless.saturating_add(1);
        let Some(face) = self.stack.find(&look.frame, bbox).await else {
            return;
        };
        // That a face is there is recorded first, whatever comes of it.
        let sighting = match &mut person.sighting {
            Some(sighting) => sighting,
            none => {
                let first = none.insert(self.first_sighting(&face, look.moment));
                counter!("falcon_vision_faces_seen_total").increment(1);
                face_seen(&self.outputs, first, None).await;
                first
            }
        };
        let Some(crop) = face.usable else {
            return;
        };
        let (embedding, verdict) = match self.stack.judge(crop.clone()).await {
            Ok(judged) => judged,
            Err(e) => {
                debug!(camera_id = %self.camera_id, error = %e, "face embedding or matching failed");
                return;
            }
        };
        person.fruitless = 0;
        if self.stack.memory.is_some()
            && person
                .best
                .as_ref()
                .is_none_or(|b| face.quality > b.quality)
        {
            person.best = Some(Best {
                quality: face.quality,
                seen_at: look.moment.at,
                embedding,
                crop,
            });
        }
        match person.tally.count(verdict) {
            Finding::Open => {}
            Finding::Known(found) => {
                person.settled = true;
                // Somebody who is enrolled is not to be enrolled again, and
                // one just deleted is not to be kept.
                person.best = None;
                self.known(sighting, &found, face.bbox, look.moment).await;
            }
            Finding::Unknown => {
                person.settled = true;
                sighting.label = FaceLabel::Unknown;
                face_seen(&self.outputs, sighting, None).await;
                self.remember(sighting.id, person.best.take()).await;
            }
            Finding::GaveUp => {
                person.settled = true;
                self.remember(sighting.id, person.best.take()).await;
            }
        }
    }

    fn first_sighting(&self, face: &SeenFace, moment: Moment) -> FaceSightingRow {
        FaceSightingRow {
            id: FaceSightingId::new(),
            camera_id: self.camera_id,
            recording_id: moment.recording_id,
            segment_id: moment.segment_id,
            review_item_id: moment.review_item_id,
            occurred_at: moment.at,
            label: FaceLabel::CantTell,
            identity_id: None,
            confidence: face.confidence,
            bbox: face.bbox.as_array(),
        }
    }

    async fn known(
        &self,
        sighting: &mut FaceSightingRow,
        found: &FaceMatch,
        bbox: BoundingBox,
        moment: Moment,
    ) {
        let name = match self.outputs.gallery.get_identity(found.identity_id).await {
            Ok(Some(identity)) => identity.name,
            // Deleted while they were in view.
            Ok(None) => return,
            Err(e) => {
                warn!(camera_id = %self.camera_id, error = %e, "a known face's name was not read");
                "unknown".to_owned()
            }
        };
        sighting.label = FaceLabel::Known;
        sighting.identity_id = Some(found.identity_id);
        face_seen(&self.outputs, sighting, Some(name.clone())).await;
        face_matched(&self.outputs, self.camera_id, found, name, bbox, moment).await;
    }

    /// `person` is out of view: keep their face unless it is known, or was
    /// kept already.
    async fn keep(&self, person: Person) {
        if let Some(sighting) = &person.sighting {
            self.remember(sighting.id, person.best).await;
        }
    }

    async fn remember(&self, sighting_id: FaceSightingId, best: Option<Best>) {
        let (Some(memory), Some(best)) = (&self.stack.memory, best) else {
            return;
        };
        let face = UnassignedFace {
            id: UnassignedFaceId::new(),
            sighting_id,
            camera_id: self.camera_id,
            seen_at: best.seen_at,
            embedding: best.embedding,
        };
        let kept = match encode_jpeg(&best.crop.into_rgb8(), THUMBNAIL_QUALITY) {
            Ok(jpeg) => memory
                .remember(&face, jpeg.into())
                .await
                .map_err(Into::into),
            Err(e) => Err(e),
        };
        if let Err(e) = kept {
            warn!(camera_id = %self.camera_id, error = %e, "a face was not kept");
            counter!("falcon_vision_faces_not_kept_total").increment(1);
        }
    }
}

#[cfg(test)]
mod tests;
