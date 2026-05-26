//! Per-camera keyframe broadcaster.
//!
//! The recorder consumes the entire frame stream, but the CV pipeline only
//! wants keyframes. The broadcaster acts as a fan-out so multiple consumers
//! (CV scheduler, future webhooks, etc.) can subscribe to the same stream
//! without interfering with the recorder.
//!
//! Subscribers receive a [`tokio_stream::Stream`] of [`KeyframeNotice`]s;
//! lagging subscribers silently drop messages and resume from the latest
//! available one.

use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use falcon_core::CameraId;
use futures::Stream;
use tokio::sync::broadcast;
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::BroadcastStream;

use crate::frame::{StreamParameters, VideoCodec};

#[derive(Debug, Clone)]
pub struct KeyframeNotice {
    pub camera_id: CameraId,
    pub codec: VideoCodec,
    /// Annex-B framed access unit.
    pub payload: Bytes,
    pub received_at: DateTime<Utc>,
    /// Copy of the stream parameters at the time of subscription. The CV
    /// pipeline needs these to decode the access unit. Cheap because the
    /// `Bytes` inside are reference-counted.
    pub params: Arc<StreamParameters>,
}

#[derive(Clone)]
pub struct KeyframeBroadcaster {
    sender: broadcast::Sender<KeyframeNotice>,
}

impl std::fmt::Debug for KeyframeBroadcaster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyframeBroadcaster")
            .field("receivers", &self.sender.receiver_count())
            .finish()
    }
}

pub type KeyframeStream = Pin<Box<dyn Stream<Item = KeyframeNotice> + Send + 'static>>;

impl KeyframeBroadcaster {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (sender, _rx) = broadcast::channel(capacity);
        Self { sender }
    }

    pub fn publish(&self, notice: KeyframeNotice) {
        // Drop on no subscribers; expected during startup.
        let _ = self.sender.send(notice);
    }

    #[must_use]
    pub fn subscribe(&self) -> KeyframeStream {
        let rx = self.sender.subscribe();
        let stream = BroadcastStream::new(rx).filter_map(Result::ok);
        Box::pin(stream)
    }
}

impl Default for KeyframeBroadcaster {
    fn default() -> Self {
        Self::new(64)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;
    use tokio_stream::StreamExt as _;

    use super::*;

    fn notice() -> KeyframeNotice {
        KeyframeNotice {
            camera_id: CameraId::new(),
            codec: VideoCodec::H264,
            payload: Bytes::from_static(b"key"),
            received_at: Utc::now(),
            params: Arc::new(StreamParameters::default()),
        }
    }

    #[tokio::test]
    async fn delivers_to_multiple_subscribers() {
        let bcaster = KeyframeBroadcaster::new(16);
        let mut a = bcaster.subscribe();
        let mut b = bcaster.subscribe();
        bcaster.publish(notice());
        let got_a = timeout(Duration::from_millis(100), a.next())
            .await
            .unwrap()
            .unwrap();
        let got_b = timeout(Duration::from_millis(100), b.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got_a.payload, got_b.payload);
    }

    #[tokio::test]
    async fn publish_without_subscribers_is_safe() {
        let bcaster = KeyframeBroadcaster::new(4);
        bcaster.publish(notice());
    }
}
