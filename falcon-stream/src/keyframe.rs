//! Per-camera keyframe broadcaster.
//!
//! The recorder consumes the entire frame stream, but the CV pipeline only
//! wants keyframes. The broadcaster acts as a fan-out so multiple consumers
//! (CV scheduler, future webhooks, etc.) can subscribe to the same stream
//! without interfering with the recorder.
//!
//! Subscribers receive a [`tokio_stream::Stream`] of [`KeyframeNotice`]s;
//! lagging subscribers drop the oldest messages and resume from the latest
//! available one. Drops are never silent: a camera-labelled broadcaster
//! counts every lost keyframe (`falcon_keyframes_lagged_total{camera}`) and,
//! when a [`HealthSignal`] is attached, degrades the `cv:keyframes:{id}`
//! component until delivery has been clean again for
//! [`RECOVER_AFTER_CLEAN_DELIVERIES`] keyframes.

use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use falcon_core::{CameraId, HealthSignal};
use futures::Stream;
use metrics::counter;
use tokio::sync::broadcast;
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::BroadcastStream;
use tracing::warn;

use crate::frame::{StreamParameters, VideoCodec};

/// A lagged subscriber recovers its health component after this many
/// consecutive keyframes delivered without a further drop.
pub const RECOVER_AFTER_CLEAN_DELIVERIES: u32 = 100;

#[derive(Debug, Clone)]
pub struct KeyframeNotice {
    pub camera_id: CameraId,
    pub codec: VideoCodec,
    /// Annex-B framed access unit.
    pub payload: Bytes,
    /// The keyframe's presentation timestamp, copied from the frame. Media
    /// time, not wall clock: the motion gate's verdict rendezvous and
    /// cooldown arithmetic key on it ([stream/recording] `LumaDeltaGate`),
    /// matching the recorder's own PTS-based timing (D2).
    pub pts: std::time::Duration,
    pub received_at: DateTime<Utc>,
    /// Copy of the stream parameters at the time of subscription. The CV
    /// pipeline needs these to decode the access unit. Cheap because the
    /// `Bytes` inside are reference-counted.
    pub params: Arc<StreamParameters>,
}

#[derive(Clone)]
pub struct KeyframeBroadcaster {
    sender: broadcast::Sender<KeyframeNotice>,
    capacity: usize,
    /// Camera label for the lag metric; `None` on unlabelled broadcasters
    /// (tests, ad-hoc fan-out), which count lag without a `camera` label.
    camera: Option<String>,
    /// When present, subscriber lag degrades this component and sustained
    /// clean delivery recovers it (core/event-bus.md component table).
    health: Option<Arc<HealthSignal>>,
}

impl std::fmt::Debug for KeyframeBroadcaster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyframeBroadcaster")
            .field("receivers", &self.sender.receiver_count())
            .field("camera", &self.camera)
            .finish_non_exhaustive()
    }
}

pub type KeyframeStream = Pin<Box<dyn Stream<Item = KeyframeNotice> + Send + 'static>>;

impl KeyframeBroadcaster {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (sender, _rx) = broadcast::channel(capacity);
        Self {
            sender,
            capacity,
            camera: None,
            health: None,
        }
    }

    /// A broadcaster dedicated to one camera: lag is counted under that
    /// camera's label, so a slow CV consumer on one camera never hides — or
    /// pollutes — another camera's loss accounting.
    #[must_use]
    pub fn for_camera(camera_id: CameraId, capacity: usize) -> Self {
        let mut this = Self::new(capacity);
        this.camera = Some(camera_id.to_string());
        this
    }

    /// Attach the health component that subscriber lag degrades.
    #[must_use]
    pub fn with_health(mut self, health: HealthSignal) -> Self {
        self.health = Some(Arc::new(health));
        self
    }

    pub fn publish(&self, notice: KeyframeNotice) {
        // Drop on no subscribers; expected during startup.
        let _ = self.sender.send(notice);
    }

    #[must_use]
    pub fn subscribe(&self) -> KeyframeStream {
        let rx = self.sender.subscribe();
        let camera = self.camera.clone();
        let health = self.health.clone();
        let capacity = self.capacity;
        let mut clean_since_lag: u32 = 0;
        let mut lagging = false;
        let stream = BroadcastStream::new(rx).filter_map(move |res| match res {
            Ok(notice) => {
                if lagging {
                    clean_since_lag = clean_since_lag.saturating_add(1);
                    if clean_since_lag >= RECOVER_AFTER_CLEAN_DELIVERIES {
                        lagging = false;
                        if let Some(health) = &health {
                            health.recover(format!(
                                "keyframe delivery clean for \
                                 {RECOVER_AFTER_CLEAN_DELIVERIES} keyframes"
                            ));
                        }
                    }
                }
                Some(notice)
            }
            Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(n)) => {
                match &camera {
                    Some(camera) => {
                        counter!("falcon_keyframes_lagged_total", "camera" => camera.clone())
                            .increment(n);
                    }
                    None => counter!("falcon_keyframes_lagged_total").increment(n),
                }
                warn!(
                    lost = n,
                    camera = camera.as_deref().unwrap_or("unlabelled"),
                    capacity,
                    "keyframe subscriber lagged; oldest keyframes dropped \
                     (consumer slower than keyframe rate; ring capacity above)"
                );
                lagging = true;
                clean_since_lag = 0;
                if let Some(health) = &health {
                    health.degrade(format!(
                        "keyframe subscriber dropped {n} keyframes \
                         (ring capacity {capacity}); detections are being skipped"
                    ));
                }
                None
            }
        });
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
            pts: Duration::ZERO,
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

    /// S44: subscriber lag degrades the attached health component once, and
    /// sustained clean delivery afterwards recovers it once.
    #[tokio::test]
    async fn lag_degrades_and_clean_delivery_recovers() {
        use falcon_core::event_bus::{HealthStatus, SystemHealthEvent};
        use falcon_core::{BroadcastEventBus, EventBus, EventPayload, HealthSignal};

        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(512));
        let mut health_sub = bus.subscribe();
        let camera_id = CameraId::new();
        let bcaster = KeyframeBroadcaster::for_camera(camera_id, 4)
            .with_health(HealthSignal::new(format!("cv:keyframes:{camera_id}"), bus));

        let mut sub = bcaster.subscribe();
        // Overflow the capacity-4 ring before polling: the subscriber's next
        // poll observes Lagged and must degrade.
        for _ in 0..20 {
            bcaster.publish(KeyframeNotice {
                camera_id,
                ..notice()
            });
        }
        // Drain what survived the overflow (the ring keeps the newest 4).
        let mut delivered = 0;
        while let Ok(Some(_)) = timeout(Duration::from_millis(50), sub.next()).await {
            delivered += 1;
        }
        assert!(delivered <= 4, "ring must cap survivors; got {delivered}");

        // Deliver enough clean keyframes to cross the recovery threshold.
        for _ in 0..RECOVER_AFTER_CLEAN_DELIVERIES {
            bcaster.publish(KeyframeNotice {
                camera_id,
                ..notice()
            });
            let got = timeout(Duration::from_millis(100), sub.next())
                .await
                .expect("timely delivery")
                .expect("stream open");
            assert_eq!(got.camera_id, camera_id);
        }

        let mut statuses = Vec::new();
        while let Ok(Some(evt)) = timeout(Duration::from_millis(50), health_sub.next()).await {
            if let EventPayload::SystemHealth(SystemHealthEvent {
                component, status, ..
            }) = evt.payload
            {
                assert_eq!(component, format!("cv:keyframes:{camera_id}"));
                statuses.push(status);
            }
        }
        assert_eq!(statuses, vec![HealthStatus::Degraded, HealthStatus::Up]);
    }

    /// S44: with one broadcaster per camera, lag on one camera's subscriber
    /// neither degrades nor drops keyframes for another camera.
    #[tokio::test]
    async fn per_camera_broadcasters_isolate_lag() {
        use falcon_core::event_bus::SystemHealthEvent;
        use falcon_core::{BroadcastEventBus, EventBus, EventPayload, HealthSignal};

        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(512));
        let mut health_sub = bus.subscribe();
        let cam_a = CameraId::new();
        let cam_b = CameraId::new();
        let bcaster_a = KeyframeBroadcaster::for_camera(cam_a, 4).with_health(HealthSignal::new(
            format!("cv:keyframes:{cam_a}"),
            bus.clone(),
        ));
        let bcaster_b = KeyframeBroadcaster::for_camera(cam_b, 4)
            .with_health(HealthSignal::new(format!("cv:keyframes:{cam_b}"), bus));

        let sub_a = bcaster_a.subscribe();
        let sub_b = bcaster_b.subscribe();
        let mut merged = futures::stream::select_all([sub_a, sub_b]);

        // Overflow camera A only; camera B publishes within capacity.
        for _ in 0..20 {
            bcaster_a.publish(KeyframeNotice {
                camera_id: cam_a,
                ..notice()
            });
        }
        for _ in 0..3 {
            bcaster_b.publish(KeyframeNotice {
                camera_id: cam_b,
                ..notice()
            });
        }

        let mut from_b = 0;
        while let Ok(Some(n)) = timeout(Duration::from_millis(50), merged.next()).await {
            if n.camera_id == cam_b {
                from_b += 1;
            }
        }
        assert_eq!(from_b, 3, "camera B must lose nothing to camera A's lag");

        let mut degraded_components = Vec::new();
        while let Ok(Some(evt)) = timeout(Duration::from_millis(50), health_sub.next()).await {
            if let EventPayload::SystemHealth(SystemHealthEvent { component, .. }) = evt.payload {
                degraded_components.push(component);
            }
        }
        assert_eq!(degraded_components, vec![format!("cv:keyframes:{cam_a}")]);
    }
}
