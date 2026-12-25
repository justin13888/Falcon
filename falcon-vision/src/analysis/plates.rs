//! Licence plates on tracked vehicles only (adr/0080): a plate is looked for
//! in a confirmed vehicle's crop, never in the whole frame, so a scene
//! without vehicles costs nothing. It is reported once per vehicle, when
//! several frames agree on its text.
//!
//! Looks run beside analysis, one at a time across every camera, and
//! [`Pace`] bounds what they cost together. A frame offered while a look is
//! running, or before the next is due, is not looked at.

mod tally;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use falcon_core::CameraId;
use futures::FutureExt as _;
use image::RgbImage;
use metrics::counter;
use parking_lot::Mutex;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, warn};

use self::tally::Tally;
use super::emit::{AnalysisOutputs, plate_read};
use super::faces::Moment;
use super::frame::YuvFrame;
use super::regions::rect_of;
use crate::detector::BoundingBox;
use crate::error::CvError;

/// The tracked objects whose plates are looked for. Motorcycles are left out:
/// most of their plates have two lines, which no reader here can read.
const VEHICLES: [&str; 3] = ["car", "truck", "bus"];
/// How long all plate reading rests after a look, as a multiple of the time
/// the look took: a share of one core of 1 / (1 + this).
const REST: u32 = 3;
/// Looks one vehicle gets as fast as [`Pace`] allows. After them it is looked
/// at no more often than every [`PATIENT_GAP`]: a parked car whose plate
/// faces away would otherwise cost the full share for as long as it stands.
const EAGER_LOOKS: u32 = 20;
const PATIENT_GAP: Duration = Duration::from_secs(5);
/// How long a stopping analyzer waits for the last look to be stored.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// A plate found and read in one image.
#[derive(Debug, Clone, PartialEq)]
pub struct PlateRead {
    /// In the image's pixels.
    pub bbox: BoundingBox,
    /// `A` to `Z` and `0` to `9`, without spaces or separators.
    pub text: String,
    /// How sure the reader is of the character it is least sure of.
    pub confidence: f32,
}

/// Finds and reads a vehicle's plate.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait PlateReader: Send + Sync + 'static {
    /// The clearest plate in `vehicle`, a crop of one, or `None` when there
    /// is none or it is not one line of Latin letters and digits.
    async fn read_plate(&self, vehicle: RgbImage) -> Result<Option<PlateRead>, CvError>;
    /// Stable name for logs.
    fn name(&self) -> &'static str;
}

/// What it takes to report a plate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlateRules {
    /// Least confidence of a read that counts.
    pub min_confidence: f32,
    /// Reads of one text that report it, if they are also more than half of
    /// all that counted.
    pub match_frames: u32,
}

/// Plate reading as every camera shares it.
#[derive(Clone)]
pub struct PlateStack {
    reader: Arc<dyn PlateReader>,
    rules: PlateRules,
    pace: Arc<Pace>,
}

impl PlateStack {
    /// Clones share the limit on what plate reading costs, so hand clones of
    /// one stack to every camera.
    #[must_use]
    pub fn new(reader: Arc<dyn PlateReader>, rules: PlateRules) -> Self {
        Self {
            reader,
            rules,
            pace: Arc::default(),
        }
    }
}

impl std::fmt::Debug for PlateStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlateStack")
            .field("reader", &self.reader.name())
            .field("rules", &self.rules)
            .finish_non_exhaustive()
    }
}

/// Bounds what plate reading costs, whatever the machine and however many
/// cameras: one look at a time, and after each a rest [`REST`] times as long.
/// The reader runs on one thread, so looks take at most a quarter of a core.
#[derive(Debug, Default)]
struct Pace {
    state: Mutex<PaceState>,
}

#[derive(Debug, Default, Clone, Copy)]
enum PaceState {
    #[default]
    Ready,
    Looking,
    RestingUntil(Instant),
}

impl Pace {
    /// Start a look, if one may start now. It is over when the turn drops.
    fn take(self: &Arc<Self>) -> Option<Turn> {
        let now = Instant::now();
        let mut state = self.state.lock();
        match *state {
            PaceState::Looking => return None,
            PaceState::RestingUntil(at) if now < at => return None,
            PaceState::Ready | PaceState::RestingUntil(_) => {}
        }
        *state = PaceState::Looking;
        Some(Turn {
            pace: Arc::clone(self),
            started: now,
        })
    }
}

/// The look that is running. Dropped on every way out, a panic included, so
/// plate reading never stays blocked.
struct Turn {
    pace: Arc<Pace>,
    started: Instant,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let now = Instant::now();
        let rest = now.duration_since(self.started).saturating_mul(REST);
        *self.pace.state.lock() = PaceState::RestingUntil(now + rest);
    }
}

/// What is known of one tracked vehicle's plate.
struct Vehicle {
    looks: u32,
    last_look: Instant,
    tally: Tally,
    /// Reported, or given up on.
    settled: bool,
}

impl Vehicle {
    fn wants_a_look(&self, now: Instant) -> bool {
        !self.settled
            && (self.looks < EAGER_LOOKS || now.duration_since(self.last_look) >= PATIENT_GAP)
    }
}

/// One camera's plates, as the analyzer sees them.
pub(super) struct PlateWatch {
    camera_id: CameraId,
    outputs: AnalysisOutputs,
    /// `None` when plates are not read.
    stack: Option<PlateStack>,
    /// By track. Shared with the look that is running.
    vehicles: Arc<Mutex<HashMap<u64, Vehicle>>>,
    looking: Option<JoinHandle<()>>,
}

impl PlateWatch {
    pub(super) fn new(
        camera_id: CameraId,
        stack: Option<PlateStack>,
        outputs: &AnalysisOutputs,
    ) -> Self {
        Self {
            camera_id,
            outputs: outputs.clone(),
            stack,
            vehicles: Arc::default(),
            looking: None,
        }
    }

    /// Have the plate of one of `tracked`, the confirmed objects matched in
    /// `frame`, looked at, if it is time for another look. The vehicle
    /// looked at least goes first, so one whose plate cannot be read, parked
    /// in view for hours, never keeps a passing one waiting.
    pub(super) fn offer<'a>(
        &mut self,
        frame: &YuvFrame,
        moment: Moment,
        tracked: impl Iterator<Item = (u64, &'a str, BoundingBox)>,
    ) {
        let Some(stack) = &self.stack else {
            return;
        };
        if let Some(looking) = &mut self.looking {
            match looking.now_or_never() {
                None => return,
                Some(Ok(())) => {}
                Some(Err(e)) => {
                    warn!(camera_id = %self.camera_id, error = %e, "looking at a plate failed");
                }
            }
            self.looking = None;
        }
        let now = Instant::now();
        let mut vehicles = self.vehicles.lock();
        let next = tracked
            .filter(|(_, label, _)| VEHICLES.contains(label))
            .filter_map(|(track, _, bbox)| match vehicles.get(&track) {
                Some(vehicle) if !vehicle.wants_a_look(now) => None,
                known => Some((known.map_or(0, |v| v.looks), track, bbox)),
            })
            .min_by_key(|(looks, track, _)| (*looks, *track));
        let Some((_, track, bbox)) = next else {
            return;
        };
        let Some(turn) = stack.pace.take() else {
            return;
        };
        let vehicle = vehicles.entry(track).or_insert_with(|| Vehicle {
            looks: 0,
            last_look: now,
            tally: Tally::new(stack.rules.match_frames),
            settled: false,
        });
        vehicle.looks = vehicle.looks.saturating_add(1);
        vehicle.last_look = now;
        drop(vehicles);
        let look = Look {
            camera_id: self.camera_id,
            outputs: self.outputs.clone(),
            reader: stack.reader.clone(),
            min_confidence: stack.rules.min_confidence,
            vehicles: self.vehicles.clone(),
            track,
            bbox,
            frame: frame.clone(),
            moment,
        };
        self.looking = Some(tokio::spawn(look.run(turn)));
    }

    /// `track` is over. A look at it still running reports nothing.
    pub(super) fn lost(&mut self, track: u64) {
        self.vehicles.lock().remove(&track);
    }

    /// Analysis is stopping: wait for a look that is running, but no longer
    /// than [`STOP_GRACE`].
    pub(super) async fn finish(self) {
        let Some(mut looking) = self.looking else {
            return;
        };
        if tokio::time::timeout(STOP_GRACE, &mut looking)
            .await
            .is_err()
        {
            looking.abort();
            warn!(camera_id = %self.camera_id,
                "a plate still being looked at when analysis stopped was lost");
        }
    }
}

/// One look at one vehicle.
struct Look {
    camera_id: CameraId,
    outputs: AnalysisOutputs,
    reader: Arc<dyn PlateReader>,
    min_confidence: f32,
    vehicles: Arc<Mutex<HashMap<u64, Vehicle>>>,
    track: u64,
    bbox: BoundingBox,
    frame: YuvFrame,
    moment: Moment,
}

impl Look {
    async fn run(self, turn: Turn) {
        let rect = rect_of(&self.bbox).clamp_to(self.frame.width(), self.frame.height());
        let crop = self.frame.crop_rgb(rect);
        let read = self.reader.read_plate(crop).await;
        // Storing what was read costs no core, so it is not paced.
        drop(turn);
        counter!("falcon_vision_plate_looks_total").increment(1);
        let mut read = match read {
            // Written to refuse NaN too.
            Ok(Some(read)) if read.confidence >= self.min_confidence => read,
            Ok(_) => return,
            Err(e) => {
                debug!(camera_id = %self.camera_id, error = %e, "plate reading failed");
                return;
            }
        };
        let agreed = {
            let mut vehicles = self.vehicles.lock();
            let Some(vehicle) = vehicles.get_mut(&self.track) else {
                return;
            };
            let finding = vehicle.tally.count(&read.text, read.confidence);
            vehicle.settled = finding != tally::Finding::Open;
            finding
        };
        let tally::Finding::Agreed(confidence) = agreed else {
            return;
        };
        let (dx, dy) = (rect.x as f32, rect.y as f32);
        read.confidence = confidence;
        read.bbox = BoundingBox {
            xmin: read.bbox.xmin + dx,
            ymin: read.bbox.ymin + dy,
            xmax: read.bbox.xmax + dx,
            ymax: read.bbox.ymax + dy,
        };
        plate_read(&self.outputs, self.camera_id, read, self.moment).await;
    }
}

#[cfg(test)]
mod tests;
