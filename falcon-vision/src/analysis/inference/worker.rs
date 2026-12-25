//! The thread that runs queued regions in batches.

use std::panic::AssertUnwindSafe;
use std::time::Instant;

use falcon_core::CameraId;
use image::RgbImage;
use metrics::{counter, histogram};
use tracing::warn;

use super::{InferenceError, Shared, State};
use crate::analysis::frame::PixelRect;
use crate::analysis::merge::merge_across_regions;
use crate::detector::{BoundingBox, Detection};
use crate::error::CvError;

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

pub(super) fn worker(shared: &Shared) {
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
