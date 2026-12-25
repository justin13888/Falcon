//! The one global inference scheduler (adr/0011-cpu-only-analysis.pkl).
//!
//! Every camera's analyzer submits the regions of its latest frame here.
//! Dedicated OS threads, outside the async runtime, take regions
//! round-robin across cameras, one region per camera per turn, into
//! micro-batches of up to `max_batch`, so a camera with a busy scene cannot
//! starve a quiet one and a batch amortises one model invocation over
//! several cameras. Each camera has at most one request outstanding: a new
//! submission supersedes a pending one, so a slow pool sheds stale frames
//! instead of queueing them.

mod worker;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use falcon_core::CameraId;
use image::RgbImage;
use metrics::counter;
use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;

use super::frame::{PixelRect, YuvFrame};
use crate::detector::{BoundingBox, Detection};
use crate::error::CvError;

use worker::worker;

/// A detector the inference pool runs synchronously, on its own threads,
/// over a batch of crops.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
pub trait BatchDetector: Send + Sync + 'static {
    /// Detect objects in each crop. Returns one list per input, in order,
    /// with boxes in that crop's pixel coordinates.
    fn detect_batch(&self, crops: &[RgbImage]) -> Result<Vec<Vec<Detection>>, CvError>;

    /// The square input side the model runs at; regions are at least this
    /// large.
    fn input_size(&self) -> u32;

    /// Stable name for metric labels.
    fn name(&self) -> &'static str;
}

/// One region of a frame and its pixels.
#[derive(Debug, Clone)]
pub struct RegionCrop {
    /// Where the crop sits in the frame.
    pub rect: PixelRect,
    /// The frame's width and height: an object that ends at the frame's
    /// edge is whole, one that ends at the crop's is cut off.
    pub frame: (u32, u32),
    pub pixels: RgbImage,
}

impl RegionCrop {
    /// Cut `rect` out of `frame`.
    #[must_use]
    pub fn cut(frame: &YuvFrame, rect: PixelRect) -> Self {
        Self {
            rect,
            frame: (frame.width(), frame.height()),
            pixels: frame.crop_rgb(rect),
        }
    }
}

/// What inference found in one request.
#[derive(Debug, Clone, Default)]
pub struct InferenceOutcome {
    /// Detections across every region, in frame coordinates, one per
    /// object: copies from overlapping regions and pieces cut at a seam
    /// are folded together, and one still cut off by a region's edge has its
    /// confidence capped (adr/0059).
    pub detections: Vec<Detection>,
    /// The regions that were inferred, in frame coordinates.
    pub covered: Vec<BoundingBox>,
    /// Time from submission to completion.
    pub latency: Duration,
}

/// Why a request produced no outcome.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InferenceError {
    /// The same camera submitted a newer request before this one started.
    #[error("superseded by a newer frame from the same camera")]
    Superseded,
    /// The scheduler is shutting down.
    #[error("inference scheduler closed")]
    Closed,
    /// The detector failed on a batch holding this request.
    #[error("inference failed: {0}")]
    Failed(String),
}

/// Tuning for [`InferenceScheduler`].
#[derive(Debug, Clone)]
pub struct InferenceSchedulerConfig {
    /// Most regions in one detector call.
    pub max_batch: usize,
    /// Pool threads calling the detector. One thread whose runtime uses
    /// several intra-op threads batches best; more threads only help a
    /// detector that runs calls in parallel.
    pub workers: usize,
}

impl Default for InferenceSchedulerConfig {
    fn default() -> Self {
        Self {
            max_batch: 4,
            workers: 1,
        }
    }
}

type Reply = oneshot::Sender<Result<InferenceOutcome, InferenceError>>;

struct Pending {
    generation: u64,
    queued: VecDeque<RegionCrop>,
    in_flight: usize,
    /// The size of the frame the regions were cut from.
    frame: (u32, u32),
    /// Each region's detections in frame coordinates, with the region,
    /// folded into one per object once the last region is back.
    found: Vec<(Detection, PixelRect)>,
    outcome: InferenceOutcome,
    submitted: Instant,
    reply: Option<Reply>,
}

#[derive(Default)]
struct State {
    pending: HashMap<CameraId, Pending>,
    /// Cameras with queued regions, in turn order.
    turn: VecDeque<CameraId>,
    next_generation: u64,
    closed: bool,
}

struct Shared {
    state: Mutex<State>,
    work: Condvar,
    detector: Arc<dyn BatchDetector>,
    max_batch: usize,
}

/// Round-robin, micro-batching inference on a dedicated thread pool.
pub struct InferenceScheduler {
    shared: Arc<Shared>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for InferenceScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InferenceScheduler")
            .field("detector", &self.shared.detector.name())
            .field("max_batch", &self.shared.max_batch)
            .field("workers", &self.workers.len())
            .finish()
    }
}

impl InferenceScheduler {
    /// Start the pool's threads.
    ///
    /// # Errors
    ///
    /// [`CvError::Io`] when a thread cannot be spawned.
    pub fn start(
        detector: Arc<dyn BatchDetector>,
        config: InferenceSchedulerConfig,
    ) -> Result<Self, CvError> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            work: Condvar::new(),
            detector,
            max_batch: config.max_batch.max(1),
        });
        let workers = (0..config.workers.max(1))
            .map(|i| {
                let shared = shared.clone();
                std::thread::Builder::new()
                    .name(format!("falcon-inference-{i}"))
                    .spawn(move || worker(&shared))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { shared, workers })
    }

    /// The model's square input side.
    #[must_use]
    pub fn input_size(&self) -> u32 {
        self.shared.detector.input_size()
    }

    /// Submit one frame's regions for `camera`. Resolves when every region
    /// has been inferred. A request still waiting when the same camera
    /// submits again resolves [`InferenceError::Superseded`]. An empty
    /// region list resolves at once with an empty outcome.
    pub fn submit(
        &self,
        camera: CameraId,
        regions: Vec<RegionCrop>,
    ) -> oneshot::Receiver<Result<InferenceOutcome, InferenceError>> {
        let (tx, rx) = oneshot::channel();
        if regions.is_empty() {
            let _ = tx.send(Ok(InferenceOutcome::default()));
            return rx;
        }
        let mut state = self.shared.state.lock();
        if state.closed {
            let _ = tx.send(Err(InferenceError::Closed));
            return rx;
        }
        state.next_generation += 1;
        let generation = state.next_generation;
        let pending = Pending {
            generation,
            frame: regions.first().map_or((0, 0), |r| r.frame),
            queued: regions.into(),
            in_flight: 0,
            found: Vec::new(),
            outcome: InferenceOutcome::default(),
            submitted: Instant::now(),
            reply: Some(tx),
        };
        if let Some(mut old) = state.pending.insert(camera, pending) {
            counter!("falcon_vision_inference_superseded_total").increment(1);
            if let Some(reply) = old.reply.take() {
                let _ = reply.send(Err(InferenceError::Superseded));
            }
        }
        if !state.turn.contains(&camera) {
            state.turn.push_back(camera);
        }
        drop(state);
        self.shared.work.notify_one();
        rx
    }

    /// Drop a camera's pending request, e.g. when its chain stops.
    pub fn forget(&self, camera: CameraId) {
        let mut state = self.shared.state.lock();
        state.turn.retain(|c| *c != camera);
        if let Some(mut old) = state.pending.remove(&camera)
            && let Some(reply) = old.reply.take()
        {
            let _ = reply.send(Err(InferenceError::Closed));
        }
    }

    /// Stop the pool: pending requests resolve [`InferenceError::Closed`],
    /// and the threads exit after their current batch.
    pub fn close(&self) {
        let mut state = self.shared.state.lock();
        state.closed = true;
        state.turn.clear();
        for (_, mut pending) in state.pending.drain() {
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err(InferenceError::Closed));
            }
        }
        drop(state);
        self.shared.work.notify_all();
    }
}

impl Drop for InferenceScheduler {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests;
