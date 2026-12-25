//! The thread that scores queued buffers in batches.

use std::panic::AssertUnwindSafe;
use std::time::Instant;

use falcon_core::CameraId;
use metrics::{counter, histogram};
use tracing::warn;

use super::{AudioBatchError, ClassScores, Shared, State};
use crate::error::CvError;

/// One window of a batch and the buffer it belongs to.
struct BatchItem {
    camera: CameraId,
    id: u64,
    slot: usize,
}

/// Take up to `max_batch` windows, one per camera per turn, each camera's
/// buffers oldest first.
fn take_batch(state: &mut State, max_batch: usize) -> (Vec<BatchItem>, Vec<Vec<f32>>) {
    let mut items = Vec::new();
    let mut windows = Vec::new();
    while items.len() < max_batch {
        let Some(camera) = state.turn.pop_front() else {
            break;
        };
        let Some(queue) = state.cameras.get_mut(&camera) else {
            continue;
        };
        let Some(request) = queue.iter_mut().find(|r| !r.queued.is_empty()) else {
            continue;
        };
        let Some((slot, window)) = request.queued.pop_front() else {
            continue;
        };
        request.in_flight += 1;
        items.push(BatchItem {
            camera,
            id: request.id,
            slot,
        });
        windows.push(window);
        if queue.iter().any(|r| !r.queued.is_empty()) {
            state.turn.push_back(camera);
        }
    }
    (items, windows)
}

pub(super) fn worker(shared: &Shared) {
    loop {
        let (items, windows) = {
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
        let name = shared.scorer.name();
        let started = Instant::now();
        let result =
            std::panic::catch_unwind(AssertUnwindSafe(|| shared.scorer.score_batch(&windows)))
                .unwrap_or_else(|_| Err(CvError::Scheduler("audio scorer panicked".into())));
        histogram!("falcon_cv_audio_batch_seconds", "scorer" => name)
            .record(started.elapsed().as_secs_f64());
        histogram!("falcon_cv_audio_batch_windows").record(items.len() as f64);
        let result = match result {
            Ok(scores) if scores.len() == items.len() => Ok(scores),
            Ok(scores) => Err(format!(
                "scorer returned {} results for {} windows",
                scores.len(),
                items.len()
            )),
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = &result {
            warn!(scorer = name, error = %e, "audio batch failed");
            counter!("falcon_cv_audio_batch_failures_total").increment(1);
        }
        complete(shared, items, &result);
    }
}

/// Fold a batch's scores into their buffers and reply to every buffer the
/// batch finished. A failed batch fails every buffer it held a window of.
fn complete(shared: &Shared, items: Vec<BatchItem>, result: &Result<Vec<ClassScores>, String>) {
    let framing = shared.scorer.framing();
    let mut state = shared.state.lock();
    for (index, item) in items.into_iter().enumerate() {
        let Some(queue) = state.cameras.get_mut(&item.camera) else {
            continue;
        };
        // Gone means already answered: failed earlier in this batch, or
        // the scheduler closed.
        let Some(position) = queue.iter().position(|r| r.id == item.id) else {
            continue;
        };
        let scores = match result {
            Ok(all) => all.get(index).copied(),
            Err(_) => None,
        };
        let Some(scores) = scores else {
            let error = match result {
                Err(e) => e.clone(),
                Ok(_) => "missing result".to_string(),
            };
            if let Some(mut failed) = queue.remove(position) {
                failed.reply(Err(AudioBatchError::Failed(error)));
            }
            if queue.is_empty() {
                state.cameras.remove(&item.camera);
            }
            continue;
        };
        let Some(request) = queue.get_mut(position) else {
            continue;
        };
        request.in_flight = request.in_flight.saturating_sub(1);
        if let Some(slot) = request.scores.get_mut(item.slot) {
            *slot = Some(scores);
        }
        if request.in_flight == 0
            && request.queued.is_empty()
            && let Some(mut done) = queue.remove(position)
        {
            let events = done
                .starts
                .iter()
                .zip(&done.scores)
                .filter_map(|(&start, scores)| scores.map(|s| framing.window_events(start, &s)))
                .flatten()
                .collect();
            done.reply(Ok(events));
        }
        if queue.is_empty() {
            state.cameras.remove(&item.camera);
        }
    }
}
