//! Cross-camera micro-batching for sound-event classification
//! (adr/0020-audio-classification.pkl: YAMNet runs on batched windows).
//!
//! Each camera's analysis buffer splits into overlapping windows. One
//! dedicated OS thread takes windows round-robin across cameras, one window
//! per camera per turn, into runs of up to `max_batch` windows, so a single
//! model invocation is shared by every camera with audio waiting and no
//! camera can starve another. This mirrors the detector's
//! [`InferenceScheduler`](crate::InferenceScheduler).
//!
//! A batch scores each window exactly as a run of that window alone would:
//! windows are scored independently and mapped to events by the same
//! [`YamnetConfig`] framing either way.

mod worker;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use async_trait::async_trait;
use falcon_core::{AudioClass, CameraId};
use metrics::counter;
use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;

use super::{AudioClassifier, SoundEvent};
use crate::error::CvError;
use crate::ort_yamnet::YamnetConfig;

use worker::worker;

/// One window's score per Falcon audio class, in
/// [`YAMNET_CLASS_GROUPS`](crate::YAMNET_CLASS_GROUPS) order.
pub type ClassScores = [(AudioClass, f32); 4];

/// A window scorer the batch scheduler runs synchronously, on its own
/// thread, over a batch of equal-length windows.
pub trait BatchAudioScorer: Send + Sync + 'static {
    /// Score each window. Returns one entry per input, in order. The score
    /// of a window must not depend on the other windows in its batch.
    fn score_batch(&self, windows: &[Vec<f32>]) -> Result<Vec<ClassScores>, CvError>;

    /// How buffers split into windows, and the threshold that turns a
    /// window's scores into events.
    fn framing(&self) -> &YamnetConfig;

    /// Stable name for metric labels.
    fn name(&self) -> &'static str;
}

/// Tuning for [`AudioBatchScheduler`].
#[derive(Debug, Clone)]
pub struct AudioBatchConfig {
    /// Most windows, across cameras, in one scorer run.
    pub max_batch: usize,
    /// Most buffers one camera may have waiting or classifying. A camera
    /// over the limit sheds its oldest buffer not yet started.
    pub max_pending_per_camera: usize,
}

impl Default for AudioBatchConfig {
    fn default() -> Self {
        Self {
            // One camera's 4.8 s buffer is 9 windows: a lone camera's
            // buffer is one run.
            max_batch: 9,
            max_pending_per_camera: 2,
        }
    }
}

/// Why a buffer produced no events.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AudioBatchError {
    /// The camera had too many buffers pending; this one was dropped.
    #[error("shed: the camera's audio classification is falling behind")]
    Shed,
    /// The scheduler is shutting down.
    #[error("audio batch scheduler closed")]
    Closed,
    /// The scorer failed on a batch holding one of this buffer's windows.
    #[error("audio scoring failed: {0}")]
    Failed(String),
}

type Reply = oneshot::Sender<Result<Vec<SoundEvent>, AudioBatchError>>;

/// One submitted buffer.
struct Request {
    id: u64,
    /// Windows not yet taken into a batch, with their slot in `starts`.
    queued: VecDeque<(usize, Vec<f32>)>,
    /// Each window's start sample in the buffer.
    starts: Vec<usize>,
    scores: Vec<Option<ClassScores>>,
    in_flight: usize,
    reply: Option<Reply>,
}

impl Request {
    fn started(&self) -> bool {
        self.queued.len() < self.starts.len()
    }

    fn reply(&mut self, result: Result<Vec<SoundEvent>, AudioBatchError>) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(result);
        }
    }
}

#[derive(Default)]
struct State {
    /// Each camera's buffers, oldest first.
    cameras: HashMap<CameraId, VecDeque<Request>>,
    /// Cameras with queued windows, in turn order.
    turn: VecDeque<CameraId>,
    next_id: u64,
    closed: bool,
}

struct Shared {
    state: Mutex<State>,
    work: Condvar,
    scorer: Arc<dyn BatchAudioScorer>,
    max_batch: usize,
}

/// Round-robin, micro-batching audio classification on a dedicated thread.
pub struct AudioBatchScheduler {
    shared: Arc<Shared>,
    max_pending: usize,
    _worker: std::thread::JoinHandle<()>,
}

impl std::fmt::Debug for AudioBatchScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioBatchScheduler")
            .field("scorer", &self.shared.scorer.name())
            .field("max_batch", &self.shared.max_batch)
            .field("max_pending_per_camera", &self.max_pending)
            .finish_non_exhaustive()
    }
}

impl AudioBatchScheduler {
    /// Start the scheduler's thread. One thread: the scorer serialises its
    /// runs on one session, so a second thread would only wait.
    ///
    /// # Errors
    ///
    /// [`CvError::Io`] when the thread cannot be spawned.
    pub fn start(
        scorer: Arc<dyn BatchAudioScorer>,
        config: AudioBatchConfig,
    ) -> Result<Self, CvError> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            work: Condvar::new(),
            scorer,
            max_batch: config.max_batch.max(1),
        });
        let worker = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("falcon-audio-batch".to_string())
                .spawn(move || worker(&shared))?
        };
        Ok(Self {
            shared,
            max_pending: config.max_pending_per_camera.max(1),
            _worker: worker,
        })
    }

    /// Submit one analysis buffer from `camera`. Resolves with the events of
    /// every full window in it, in window order. A buffer with no full
    /// window resolves at once with no events.
    pub fn submit(
        &self,
        camera: CameraId,
        pcm: &[f32],
    ) -> oneshot::Receiver<Result<Vec<SoundEvent>, AudioBatchError>> {
        let (tx, rx) = oneshot::channel();
        let framing = self.shared.scorer.framing();
        let starts: Vec<usize> = framing.window_starts(pcm.len()).collect();
        if starts.is_empty() {
            let _ = tx.send(Ok(Vec::new()));
            return rx;
        }
        let queued: Option<VecDeque<(usize, Vec<f32>)>> = starts
            .iter()
            .enumerate()
            .map(|(slot, &start)| {
                pcm.get(start..start + framing.window_samples)
                    .map(|w| (slot, w.to_vec()))
            })
            .collect();
        let Some(queued) = queued else {
            let _ = tx.send(Err(AudioBatchError::Failed(
                "window bounds arithmetic broke".into(),
            )));
            return rx;
        };
        let mut state = self.shared.state.lock();
        if state.closed {
            let _ = tx.send(Err(AudioBatchError::Closed));
            return rx;
        }
        state.next_id += 1;
        let request = Request {
            id: state.next_id,
            queued,
            scores: vec![None; starts.len()],
            starts,
            in_flight: 0,
            reply: Some(tx),
        };
        let queue = state.cameras.entry(camera).or_default();
        if queue.len() >= self.max_pending {
            counter!("falcon_cv_audio_buffers_shed_total").increment(1);
            match queue.iter().position(|r| !r.started()) {
                // Stale audio is worth less than fresh: drop the oldest
                // buffer no window of which has run yet.
                Some(oldest) => {
                    if let Some(mut shed) = queue.remove(oldest) {
                        shed.reply(Err(AudioBatchError::Shed));
                    }
                }
                None => {
                    let mut request = request;
                    request.reply(Err(AudioBatchError::Shed));
                    return rx;
                }
            }
        }
        queue.push_back(request);
        if !state.turn.contains(&camera) {
            state.turn.push_back(camera);
        }
        drop(state);
        self.shared.work.notify_one();
        rx
    }

    /// Stop the scheduler: pending buffers resolve
    /// [`AudioBatchError::Closed`], and the thread exits after its current
    /// batch.
    pub fn close(&self) {
        let mut state = self.shared.state.lock();
        state.closed = true;
        state.turn.clear();
        for (_, queue) in state.cameras.drain() {
            for mut request in queue {
                request.reply(Err(AudioBatchError::Closed));
            }
        }
        drop(state);
        self.shared.work.notify_all();
    }
}

impl Drop for AudioBatchScheduler {
    fn drop(&mut self) {
        self.close();
    }
}

#[async_trait]
impl AudioClassifier for AudioBatchScheduler {
    async fn classify(&self, camera_id: CameraId, pcm: &[f32]) -> Result<Vec<SoundEvent>, CvError> {
        self.submit(camera_id, pcm)
            .await
            .map_err(|_| CvError::Scheduler("audio batch scheduler dropped the buffer".into()))?
            .map_err(|e| CvError::Scheduler(e.to_string()))
    }

    fn classes(&self) -> &[AudioClass] {
        &AudioClass::ALL
    }

    fn name(&self) -> &'static str {
        self.shared.scorer.name()
    }
}

#[cfg(test)]
mod tests;
