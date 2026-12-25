//! How fast footage arrives, and what a pass evicted.

use std::collections::HashMap;
use std::time::Duration;

use falcon_core::{CameraId, EvictionLimit, FootageEvictedEvent};
use falcon_db::{CameraWrites, Chunk, ChunkTier};
use metrics::counter;

use super::{CHECK_INTERVAL, EVICTION_PASS_CAP};

/// The shortest span a camera's bitrate is measured over: one short chunk
/// after a reconnect is mostly its keyframe.
const MIN_RATE_SPAN: Duration = Duration::from_secs(10);

/// What the cameras together write a second.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct WriteRate {
    pub(super) bytes: f64,
    chunks: f64,
}

impl WriteRate {
    /// Measured from what each camera sealed over `window`. A camera's bytes
    /// are spread over its own footage rather than the window, so one that
    /// has just started counts in full.
    #[allow(clippy::cast_precision_loss)]
    pub(super) fn measured(writes: &[CameraWrites], window: Duration) -> Self {
        let chunks: u64 = writes.iter().map(|w| w.chunks).sum();
        Self {
            bytes: writes
                .iter()
                .map(|w| {
                    let span = Duration::try_from(w.ended_at.duration_since(w.started_at))
                        .unwrap_or_default()
                        .max(MIN_RATE_SPAN);
                    w.bytes as f64 / span.as_secs_f64()
                })
                .sum(),
            chunks: chunks as f64 / window.max(MIN_RATE_SPAN).as_secs_f64(),
        }
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub(super) fn bytes_over(self, span: Duration) -> u64 {
        // `as` saturates.
        (self.bytes * span.as_secs_f64()).ceil() as u64
    }

    /// The most chunks one pass deletes: four check intervals' worth of what
    /// the cameras seal, so eviction outpaces them whatever the fleet and
    /// chunk length, yet a pass's load stays in proportion to theirs.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub(super) fn pass_cap(self) -> u32 {
        let sealed = self.chunks * CHECK_INTERVAL.as_secs_f64();
        EVICTION_PASS_CAP.max((sealed * 4.0).ceil() as u32)
    }
}

/// What one pass deleted, by camera.
#[derive(Debug, Default)]
pub(super) struct Evicted {
    pub(super) chunks: u32,
    pub(super) bytes: u64,
    pub(super) cameras: HashMap<CameraId, FootageEvictedEvent>,
}

impl Evicted {
    pub(super) fn add(&mut self, limit: EvictionLimit, chunk: &Chunk) {
        counter!("falcon_storage_evicted_chunks_total",
            "camera" => chunk.camera_id.to_string(), "tier" => chunk.tier.as_str())
        .increment(1);
        counter!("falcon_storage_evicted_bytes_total",
            "camera" => chunk.camera_id.to_string())
        .increment(chunk.size_bytes);
        self.chunks += 1;
        self.bytes = self.bytes.saturating_add(chunk.size_bytes);
        let camera = self
            .cameras
            .entry(chunk.camera_id)
            .or_insert_with(|| FootageEvictedEvent {
                camera_id: chunk.camera_id,
                limit,
                chunks: 0,
                event_chunks: 0,
                bytes: 0,
                started_at: chunk.started_at,
                ended_at: chunk.ended_at,
            });
        camera.chunks += 1;
        camera.event_chunks += u64::from(chunk.tier == ChunkTier::Event);
        camera.bytes = camera.bytes.saturating_add(chunk.size_bytes);
        camera.started_at = camera.started_at.min(chunk.started_at);
        camera.ended_at = camera.ended_at.max(chunk.ended_at);
    }
}
