//! The one global inference scheduler (adr/0011-cpu-only-analysis.pkl).
//!
//! Every camera's analyzer submits the motion regions of its latest frame
//! here. Dedicated OS threads, outside the async runtime, take regions
//! round-robin across cameras, one region per camera per turn, into
//! micro-batches of up to `max_batch`, so a camera with a busy scene cannot
//! starve a quiet one and a batch amortises one model invocation over
//! several cameras. Each camera has at most one request outstanding: a new
//! submission supersedes a pending one, so a slow pool sheds stale frames
//! instead of queueing them.

use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

use falcon_core::CameraId;
use image::RgbImage;
use metrics::{counter, histogram};
use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;
use tracing::warn;

use super::frame::{PixelRect, YuvFrame};
use super::merge::merge_across_regions;
use crate::detector::{BoundingBox, Detection};
use crate::error::CvError;

/// A detector the inference pool runs synchronously, on its own threads,
/// over a batch of crops.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
pub trait BatchDetector: Send + Sync + 'static {
    /// Detect objects in each crop. Returns one list per input, in order,
    /// with boxes in that crop's pixel coordinates.
    fn detect_batch(&self, crops: &[RgbImage]) -> Result<Vec<Vec<Detection>>, CvError>;

    /// The square input side the model runs at; motion regions are at least
    /// this large.
    fn input_size(&self) -> u32;

    /// Stable name for metric labels.
    fn name(&self) -> &'static str;
}

/// One motion region of a frame and its pixels.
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
    /// confidence capped (adr/0058).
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

/// One region of a batch and whose request it belongs to.
struct BatchItem {
    camera: CameraId,
    generation: u64,
    rect: PixelRect,
}

/// Take up to `max_batch` regions, one per camera per turn.
fn take_batch(state: &mut State, max_batch: usize) -> (Vec<BatchItem>, Vec<RgbImage>) {
    let mut items = Vec::new();
    let mut crops = Vec::new();
    while items.len() < max_batch {
        let Some(camera) = state.turn.pop_front() else {
            break;
        };
        let Some(pending) = state.pending.get_mut(&camera) else {
            continue;
        };
        let Some(region) = pending.queued.pop_front() else {
            continue;
        };
        pending.in_flight += 1;
        items.push(BatchItem {
            camera,
            generation: pending.generation,
            rect: region.rect,
        });
        crops.push(region.pixels);
        if !pending.queued.is_empty() {
            state.turn.push_back(camera);
        }
    }
    (items, crops)
}

fn worker(shared: &Shared) {
    loop {
        let (items, crops) = {
            let mut state = shared.state.lock();
            loop {
                if state.closed {
                    return;
                }
                if !state.turn.is_empty() {
                    break;
                }
                shared.work.wait(&mut state);
            }
            take_batch(&mut state, shared.max_batch)
        };
        if items.is_empty() {
            continue;
        }
        let started = Instant::now();
        let result =
            std::panic::catch_unwind(AssertUnwindSafe(|| shared.detector.detect_batch(&crops)))
                .unwrap_or_else(|_| Err(CvError::Scheduler("detector panicked".into())));
        let name = shared.detector.name();
        histogram!("falcon_vision_inference_seconds", "detector" => name)
            .record(started.elapsed().as_secs_f64());
        histogram!("falcon_vision_inference_batch_size").record(items.len() as f64);
        counter!("falcon_vision_inference_regions_total").increment(items.len() as u64);
        let result = match result {
            Ok(per_crop) if per_crop.len() == items.len() => Ok(per_crop),
            Ok(per_crop) => Err(format!(
                "detector returned {} results for {} crops",
                per_crop.len(),
                items.len()
            )),
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = &result {
            warn!(detector = name, error = %e, "inference batch failed");
            counter!("falcon_vision_inference_failures_total").increment(1);
        }
        complete(shared, items, result);
    }
}

/// Fold a batch's results into its requests and reply to every request the
/// batch finished.
fn complete(shared: &Shared, items: Vec<BatchItem>, result: Result<Vec<Vec<Detection>>, String>) {
    let mut state = shared.state.lock();
    let mut per_crop = result.as_ref().ok().map(|v| v.iter());
    for item in items {
        let found = per_crop.as_mut().and_then(Iterator::next);
        if state
            .pending
            .get(&item.camera)
            .is_none_or(|p| p.generation != item.generation)
        {
            // Superseded or forgotten while in flight; its reply was sent.
            continue;
        }
        let Some(found) = found else {
            let error = match &result {
                Err(e) => e.clone(),
                Ok(_) => "missing result".to_string(),
            };
            state.turn.retain(|c| *c != item.camera);
            if let Some(mut failed) = state.pending.remove(&item.camera)
                && let Some(reply) = failed.reply.take()
            {
                let _ = reply.send(Err(InferenceError::Failed(error)));
            }
            continue;
        };
        let Some(pending) = state.pending.get_mut(&item.camera) else {
            continue;
        };
        pending.in_flight = pending.in_flight.saturating_sub(1);
        let (dx, dy) = (item.rect.x as f32, item.rect.y as f32);
        pending.found.extend(found.iter().map(|d| {
            let detection = Detection {
                label: d.label.clone(),
                confidence: d.confidence,
                bbox: BoundingBox {
                    xmin: d.bbox.xmin + dx,
                    ymin: d.bbox.ymin + dy,
                    xmax: d.bbox.xmax + dx,
                    ymax: d.bbox.ymax + dy,
                },
            };
            (detection, item.rect)
        }));
        pending.outcome.covered.push(BoundingBox {
            xmin: dx,
            ymin: dy,
            xmax: dx + item.rect.width as f32,
            ymax: dy + item.rect.height as f32,
        });
        if pending.in_flight == 0
            && pending.queued.is_empty()
            && let Some(mut done) = state.pending.remove(&item.camera)
        {
            done.outcome.detections =
                merge_across_regions(std::mem::take(&mut done.found), done.frame);
            done.outcome.latency = done.submitted.elapsed();
            histogram!("falcon_vision_inference_latency_seconds")
                .record(done.outcome.latency.as_secs_f64());
            if let Some(reply) = done.reply.take() {
                let _ = reply.send(Ok(done.outcome));
            }
        }
    }
}

#[cfg(test)]
mod tests;
