//! Stream pipeline: connects a [`CameraIngest`](crate::ingest::CameraIngest)
//! to the [`Recorder`](crate::recorder::Recorder) and the
//! [`KeyframeBroadcaster`] in one place.
//!
//! In practice the supervisor opens the ingest and hands the stream to the
//! recorder; this module exists for the tee-to-broadcaster path that the
//! supervisor uses to fan out keyframes to the CV pipeline.

use std::sync::Arc;

use futures::{Stream, StreamExt as _};

use crate::error::StreamError;
use crate::frame::{FrameKind, MediaFrame, StreamParameters};
use crate::ingest::FrameStream;
use crate::keyframe::{KeyframeBroadcaster, KeyframeNotice};

/// Wrap a frame stream so every keyframe is republished on `broadcaster`
/// before being yielded to the caller (typically the recorder).
pub fn tee_keyframes(
    camera_id: falcon_core::CameraId,
    params: Arc<StreamParameters>,
    broadcaster: Arc<KeyframeBroadcaster>,
    mut frames: FrameStream,
) -> impl Stream<Item = Result<MediaFrame, StreamError>> + Send {
    async_stream::stream! {
        while let Some(item) = frames.next().await {
            if let Ok(ref frame) = item {
                if frame.is_keyframe {
                    if let FrameKind::Video(codec) = frame.kind {
                        broadcaster.publish(KeyframeNotice {
                            camera_id,
                            codec,
                            payload: frame.payload.clone(),
                            pts: frame.pts,
                            received_at: frame.received_at,
                            params: params.clone(),
                        });
                    }
                }
            }
            yield item;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use futures::StreamExt as _;
    use tokio::time::timeout;

    use super::*;
    use crate::ingest::{CameraIngest, SyntheticCameraIngest};

    #[tokio::test]
    async fn tee_republishes_keyframes() {
        let camera_id = falcon_core::CameraId::new();
        let ingest = SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(1))
            .with_keyframe_every(5)
            .with_total_frames(20);
        let (params, stream) = ingest.start().await.unwrap();
        let broadcaster = Arc::new(KeyframeBroadcaster::new(32));
        let mut sub = broadcaster.subscribe();
        let mut teed = Box::pin(tee_keyframes(
            camera_id,
            Arc::new(params),
            broadcaster.clone(),
            stream,
        ));
        let mut frames_seen = 0;
        while let Some(_f) = teed.next().await {
            frames_seen += 1;
        }
        let mut keys = 0;
        while let Ok(Some(_n)) = timeout(Duration::from_millis(20), sub.next()).await {
            keys += 1;
        }
        assert!(frames_seen > 0);
        assert!((4..=5).contains(&keys), "expected ~4 keyframes, saw {keys}");
    }
}
