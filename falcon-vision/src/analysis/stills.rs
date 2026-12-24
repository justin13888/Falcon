//! Still frames cut from the frames analysis decodes (adr/0065): a snapshot
//! of the frame each review item opened on, a thumbnail of its best object,
//! and preview sheets for scrubbing the timeline.
//!
//! [`StillCapture`] lives in the analyzer and only picks frames, which are
//! cheap to share. A task per analyzer converts, scales, encodes and stores
//! them behind a bounded queue, so a slow disk costs stills and never
//! analysis.

mod jpeg;
#[cfg(test)]
mod tests;
mod writer;

use std::sync::Arc;
use std::time::Duration;

use falcon_core::{CameraId, MaskConfig, ReviewItemId, ReviewItemRow, StillKind, StillStore};
use jiff::{SignedDuration, Timestamp};
use metrics::counter;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::warn;

pub(super) use self::jpeg::encode as encode_jpeg;
use self::writer::Writer;
use super::decode::SubstreamDecoder;
use super::frame::{PixelRect, YuvFrame};
use super::mask::FrameMask;
use super::regions::rect_of;
use super::tracker::Track;
use crate::error::CvError;

/// Stills waiting for the writer. Each holds a whole decoded frame.
const QUEUE: usize = 4;
/// Time between a preview's tiles.
const TILE_EVERY: SignedDuration = SignedDuration::from_secs(10);
/// How long a stopping analyzer waits for its last stills to be stored.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// JPEG quality of an on-demand snapshot, which is looked at full size.
const KEYFRAME_QUALITY: u8 = 85;

/// One still to make, and when its frame was received.
struct Job {
    frame: YuvFrame,
    at: Timestamp,
    what: What,
}

enum What {
    Snapshot(ReviewItemId),
    Thumbnail {
        item: ReviewItemId,
        label: String,
        object: PixelRect,
    },
    Tile,
}

impl What {
    fn kind(&self) -> StillKind {
        match self {
            Self::Snapshot(_) => StillKind::Snapshot,
            Self::Thumbnail { .. } => StillKind::Thumbnail,
            Self::Tile => StillKind::Preview,
        }
    }
}

/// Count and log a still that was not kept.
fn dropped(camera_id: CameraId, kind: StillKind, why: &dyn std::fmt::Display) {
    warn!(camera_id = %camera_id, kind = kind.as_str(), error = %why, "still frame not kept");
    counter!("falcon_vision_stills_dropped_total", "kind" => kind.as_str()).increment(1);
}

/// One confirmed object matched in a frame.
pub(super) struct Sighting<'a> {
    pub(super) track: &'a Track,
    /// Whether it moved, had motion over it or was just confirmed.
    pub(super) active: bool,
    /// How confident this frame's detection was.
    pub(super) score: f32,
}

impl Sighting<'_> {
    /// How good a view of the object this is: one that shows activity beats
    /// one that does not, then confidence and size decide. The square root
    /// keeps a near, doubtful object from always beating a sure one.
    fn rank(&self, frame: &YuvFrame) -> (bool, f32) {
        let whole = frame.width() as f32 * frame.height() as f32;
        let share = (self.track.bbox.area() / whole).clamp(0.0, 1.0);
        (self.active, self.score * share.sqrt())
    }
}

/// The best view so far of any object in the open review item.
struct Best {
    rank: (bool, f32),
    label: String,
    object: PixelRect,
    frame: YuvFrame,
    at: Timestamp,
}

/// Picks the frames one camera's stills are made of.
pub(super) struct StillCapture {
    camera_id: CameraId,
    /// `None` when stills are not kept.
    queue: Option<(mpsc::Sender<Job>, JoinHandle<()>)>,
    last_tile: Option<Timestamp>,
    open: Option<(ReviewItemId, Option<Best>)>,
}

impl StillCapture {
    /// Start the task that stores into `store`, or capture nothing without
    /// one.
    pub(super) fn start(camera_id: CameraId, store: Option<Arc<dyn StillStore>>) -> Self {
        let queue = store.map(|store| {
            let (tx, rx) = mpsc::channel(QUEUE);
            (tx, tokio::spawn(Writer::new(camera_id, store).run(rx)))
        });
        Self {
            camera_id,
            queue,
            last_tile: None,
            open: None,
        }
    }

    /// Offer a decoded, masked frame to the preview.
    pub(super) fn frame(&mut self, frame: &YuvFrame, at: Timestamp) {
        // A clock set back starts over rather than waiting to catch up.
        let due = self.last_tile.is_none_or(|last| {
            let since = at.duration_since(last);
            since.is_negative() || since >= TILE_EVERY
        });
        if self.queue.is_some() && due {
            self.last_tile = Some(at);
            self.submit(Job {
                frame: frame.clone(),
                at,
                what: What::Tile,
            });
        }
    }

    /// Take in what the review grouper made of one inferred frame: the rows
    /// it `changed`, the item now `open`, and the objects sighted.
    pub(super) fn observe<'a>(
        &mut self,
        changed: &[ReviewItemRow],
        open: Option<ReviewItemId>,
        (frame, at): (&YuvFrame, Timestamp),
        sightings: impl Iterator<Item = Sighting<'a>>,
    ) {
        if self.queue.is_none() {
            return;
        }
        self.closed(changed);
        let Some(item) = open else {
            return;
        };
        if self.open.as_ref().is_none_or(|(id, _)| *id != item) {
            self.submit(Job {
                frame: frame.clone(),
                at,
                what: What::Snapshot(item),
            });
            self.open = Some((item, None));
        }
        let Some((_, best)) = &mut self.open else {
            return;
        };
        for sighting in sightings {
            let (rank, track) = (sighting.rank(frame), sighting.track);
            if best.as_ref().is_none_or(|b| rank > b.rank) {
                *best = Some(Best {
                    rank,
                    label: track.label.clone(),
                    object: rect_of(&track.bbox),
                    frame: frame.clone(),
                    at,
                });
            }
        }
    }

    /// Store the thumbnail of the open item if `rows` closes it.
    pub(super) fn closed(&mut self, rows: &[ReviewItemRow]) {
        if let Some(job) = self.take_closed(rows) {
            self.submit(job);
        }
    }

    fn take_closed(&mut self, rows: &[ReviewItemRow]) -> Option<Job> {
        let (item, best) = self
            .open
            .take_if(|(id, _)| rows.iter().any(|r| r.id == *id && r.ended_at.is_some()))?;
        best.map(|best| Job {
            frame: best.frame,
            at: best.at,
            what: What::Thumbnail {
                item,
                label: best.label,
                object: best.object,
            },
        })
    }

    /// Analysis is stopping and `rows` are the last review rows: store the
    /// last thumbnail and the open preview, giving up after
    /// [`STOP_GRACE`].
    pub(super) async fn finish(mut self, rows: &[ReviewItemRow]) {
        let last = self.take_closed(rows);
        let Some((queue, task)) = self.queue.take() else {
            return;
        };
        let abort = task.abort_handle();
        let camera_id = self.camera_id;
        let stored = tokio::time::timeout(STOP_GRACE, async move {
            if let Some(job) = last {
                let kind = job.what.kind();
                if queue.send(job).await.is_err() {
                    dropped(camera_id, kind, &"the writer stopped");
                }
            }
            drop(queue);
            // A panic there is the task's own to report.
            let _ = task.await;
        })
        .await;
        if stored.is_err() {
            abort.abort();
            warn!(camera_id = %camera_id, "stills still being stored when analysis stopped were lost");
        }
    }

    fn submit(&self, job: Job) {
        if let Some((queue, _)) = &self.queue {
            let kind = job.what.kind();
            if let Err(e) = queue.try_send(job) {
                dropped(self.camera_id, kind, &e);
            }
        }
    }
}

/// Decode one self-contained H.264 keyframe, parameter sets in-band, and
/// encode it at full size as a JPEG with `masks` applied (adr/0065). It
/// blocks for the decode, so call it on a blocking thread.
///
/// # Errors
///
/// [`CvError::NalDecode`] when the keyframe does not decode to a picture,
/// and [`CvError::Image`] when that does not encode.
pub fn keyframe_jpeg(access_unit: &[u8], masks: &[MaskConfig]) -> Result<Vec<u8>, CvError> {
    let frame = SubstreamDecoder::new()?
        .decode(access_unit, Duration::ZERO, true)?
        .ok_or(CvError::NalDecode("the keyframe holds no whole picture"))?;
    jpeg::encode(
        &FrameMask::new(masks).apply(frame).to_rgb(),
        KEYFRAME_QUALITY,
    )
}
