//! How a recorder cuts and stores.

use std::time::Duration;

use falcon_core::CameraId;
use falcon_media::CutConfig;

/// Tunables that control how the recorder slices frames into segments.
#[derive(Debug, Clone)]
pub struct RecorderConfig {
    pub camera_id: CameraId,
    /// Target segment length, measured in media time (PTS delta, not wall
    /// clock): we cut on the first keyframe once `frame.pts - first_pts`
    /// reaches this. See recording.md D2.
    pub target_segment_duration: Duration,
    /// Maximum segment length before we cut anyway, even without a keyframe.
    /// Acts as a safety net against bad ingest streams.
    pub max_segment_duration: Duration,
    /// Media length of one chunk (adr/0008): segments are appended to the
    /// open chunk until it holds at least this much, and the chunk is sealed
    /// after the segment that reaches it (`storage.chunk_duration`).
    pub chunk_duration: Duration,
    /// Storage key prefix for this camera's footage. The recorder writes
    /// each chunk under `{key_prefix}/recording-{rid}/chunk-{seq:08}.chunk`,
    /// `seq` being its first segment's sequence (init at
    /// `{key_prefix}/recording-{rid}/init.m4s`); default below is
    /// `cameras/{camera_id}/segments`.
    pub key_prefix: String,
}

impl RecorderConfig {
    #[must_use]
    pub fn defaults_for_camera(camera_id: CameraId) -> Self {
        Self {
            camera_id,
            target_segment_duration: Duration::from_secs(2),
            max_segment_duration: Duration::from_secs(8),
            chunk_duration: Duration::from_secs(60),
            key_prefix: format!("cameras/{camera_id}/segments"),
        }
    }

    /// Whole segments: the live path cuts its own parts (adr/0068).
    pub(super) fn cuts(&self) -> CutConfig {
        CutConfig {
            target: self.target_segment_duration,
            max: self.max_segment_duration,
            part: None,
        }
    }
}
