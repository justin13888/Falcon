//! The analyzer's handle on the worker: offering it looks, without waiting.

use std::collections::HashMap;
use std::sync::Arc;

use falcon_core::{CameraId, ReviewItemId};
use metrics::counter;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinHandle;
use tracing::warn;

use super::{Moment, STOP_GRACE, Worker};
use crate::analysis::emit::AnalysisOutputs;
use crate::analysis::faces::FaceStack;
use crate::analysis::frame::YuvFrame;
use crate::detector::BoundingBox;

/// The people tracked in one frame, by track.
pub(super) struct Look {
    pub(super) frame: YuvFrame,
    pub(super) moment: Moment,
    pub(super) people: Vec<(u64, BoundingBox)>,
    /// Held until the look is over.
    _turn: OwnedSemaphorePermit,
}

pub(super) enum Message {
    Look(Look),
    /// The person is in view during this review item.
    During(u64, ReviewItemId),
    /// The track is over.
    Lost(u64),
}

pub(super) struct Running {
    /// Unbounded, but it holds at most one look, and two ids per person who
    /// left or whose review item changed during it.
    pub(super) queue: mpsc::UnboundedSender<Message>,
    task: JoinHandle<()>,
}

/// One camera's faces, as the analyzer sees them.
pub(in crate::analysis) struct FaceWatch {
    camera_id: CameraId,
    outputs: AnalysisOutputs,
    /// `None` when faces are not looked for.
    pub(super) running: Option<(FaceStack, Running)>,
    /// One permit: a look at a time.
    pub(super) idle: Arc<Semaphore>,
    /// The last review item the task was told each person was in view during.
    during: HashMap<u64, ReviewItemId>,
}

impl FaceWatch {
    /// Start the task that looks at faces through `stack`, or watch nothing
    /// without one.
    pub(in crate::analysis) fn start(
        camera_id: CameraId,
        stack: Option<FaceStack>,
        outputs: &AnalysisOutputs,
    ) -> Self {
        Self {
            camera_id,
            outputs: outputs.clone(),
            running: stack.map(|stack| {
                let running = spawn(camera_id, &stack, outputs);
                (stack, running)
            }),
            idle: Arc::new(Semaphore::new(1)),
            during: HashMap::new(),
        }
    }

    /// Have the faces of `people`, tracked in `frame`, looked at, unless the
    /// last look is still going on. That they are in view during the
    /// moment's review item counts either way.
    pub(in crate::analysis) fn offer(
        &mut self,
        frame: &YuvFrame,
        moment: Moment,
        people: impl Iterator<Item = (u64, BoundingBox)>,
    ) {
        let Some((stack, running)) = &mut self.running else {
            return;
        };
        let people: Vec<_> = people.collect();
        if people.is_empty() {
            return;
        }
        if let Some(item) = moment.review_item_id {
            for (track, _) in &people {
                if self.during.insert(*track, item) != Some(item) {
                    let _ = running.queue.send(Message::During(*track, item));
                }
            }
        }
        let Ok(turn) = Arc::clone(&self.idle).try_acquire_owned() else {
            return;
        };
        if running.queue.is_closed() {
            warn!(camera_id = %self.camera_id,
                "looking at faces panicked; starting over with the people in view");
            counter!("falcon_vision_face_worker_restarts_total").increment(1);
            *running = spawn(self.camera_id, stack, &self.outputs);
        }
        // Closed again already is a panic the next offer finds.
        let _ = running.queue.send(Message::Look(Look {
            frame: frame.clone(),
            moment,
            people,
            _turn: turn,
        }));
    }

    /// `track` is over: what was seen of its face is final.
    pub(in crate::analysis) fn lost(&mut self, track: u64) {
        self.during.remove(&track);
        if let Some((_, running)) = &self.running {
            let _ = running.queue.send(Message::Lost(track));
        }
    }

    /// Analysis is stopping: every track is over. Gives up after
    /// [`STOP_GRACE`].
    pub(in crate::analysis) async fn finish(self) {
        let Some((_, Running { queue, mut task })) = self.running else {
            return;
        };
        drop(queue);
        if tokio::time::timeout(STOP_GRACE, &mut task).await.is_err() {
            task.abort();
            warn!(camera_id = %self.camera_id,
                "faces still being looked at when analysis stopped were lost");
        }
    }
}

fn spawn(camera_id: CameraId, stack: &FaceStack, outputs: &AnalysisOutputs) -> Running {
    let (queue, inbox) = mpsc::unbounded_channel();
    let worker = Worker {
        camera_id,
        stack: stack.clone(),
        outputs: outputs.clone(),
        people: HashMap::new(),
    };
    Running {
        queue,
        task: tokio::spawn(worker.run(inbox)),
    }
}
