//! One keyframe's path: codec gate, decode, motion gates.

use tracing::{instrument, warn};

use super::{DetectionScheduler, SchedulerKeyframe};

impl DetectionScheduler {
    /// Decode `kf` once and hand its image to the motion gates.
    #[instrument(skip(self, kf), fields(camera_id = %kf.camera_id, bytes = kf.payload.len()))]
    pub(super) async fn handle_one(&self, kf: &SchedulerKeyframe) {
        // Codec gate — ahead of decode: a codec the backend cannot decode at
        // all is a deployment property (H.265 camera on the CPU backend), not
        // a per-keyframe failure. Excluded loudly once, then skipped silently
        // and kept out of the decode-failure count.
        if !self.decoder.supports(kf.codec) {
            self.note_unsupported_codec(kf.camera_id, kf.codec);
            return;
        }
        self.note_codec_supported(kf.camera_id);
        match self.decoder.decode(&kf.payload).await {
            Ok(image) => {
                self.note_decode_success(kf.camera_id);
                self.motion_sink
                    .keyframe_decoded(kf.camera_id, kf.pts, &image);
            }
            Err(e) => {
                warn!(camera_id = %kf.camera_id, error = %e, "keyframe decode failed");
                self.note_decode_failure(kf.camera_id);
            }
        }
    }
}
