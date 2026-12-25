//! In-process event bus.
//!
//! Producers publish typed [`Event`]s; consumers subscribe and receive a
//! [`tokio_stream::Stream`] of events. Events are broadcast (every active
//! subscriber sees every event) and bounded (slow consumers drop messages,
//! reported via a `Lagged` event).
//!
//! The [`EventBus`] trait exists so the rest of the system depends on a
//! mockable abstraction rather than the concrete `tokio::sync::broadcast`
//! type. In production we use [`BroadcastEventBus`].

mod events;
mod health;

use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures::Stream;
use tokio::sync::broadcast;
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::BroadcastStream;

pub use events::{
    AudioClass, AudioEvent, CameraState, CameraStateChangedEvent, DetectionEvent, Event,
    EventPayload, EvictionLimit, FaceMatchEvent, FaceSeenEvent, FootageEvictedEvent, HealthStatus,
    SegmentWrittenEvent, SystemHealthEvent,
};
pub use health::{HealthRegistry, HealthSignal};

/// Boxed dynamically-typed event stream returned by [`EventBus::subscribe`].
pub type EventStream = Pin<Box<dyn Stream<Item = Event> + Send + 'static>>;

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait EventBus: Send + Sync + 'static {
    /// Publish an event. Errors only when no subscribers remain AND no
    /// downstream cares -- we treat `broadcast::error::SendError` as soft,
    /// because events are typically optional.
    fn publish(&self, event: Event);

    /// Subscribe to all events. Lagging subscribers receive a
    /// `EventPayload::Lagged { lost }` event instead of being dropped.
    fn subscribe(&self) -> EventStream;
}

/// `tokio::sync::broadcast`-backed event bus.
#[derive(Debug, Clone)]
pub struct BroadcastEventBus {
    sender: broadcast::Sender<Event>,
}

impl BroadcastEventBus {
    /// `capacity` is the per-subscriber backlog. A reasonable default for
    /// production is 1024.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (sender, _rx) = broadcast::channel(capacity);
        Self { sender }
    }

    /// Convenience constructor returning an `Arc<dyn EventBus>`.
    #[must_use]
    pub fn shared(capacity: usize) -> Arc<dyn EventBus> {
        Arc::new(Self::new(capacity))
    }
}

impl Default for BroadcastEventBus {
    fn default() -> Self {
        Self::new(1024)
    }
}

#[async_trait]
impl EventBus for BroadcastEventBus {
    fn publish(&self, event: Event) {
        // SendError just means there are no subscribers; that's expected
        // (e.g., during startup or in unit tests).
        let _ = self.sender.send(event);
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_event_bus_receivers").set(self.sender.receiver_count() as f64);
    }

    fn subscribe(&self) -> EventStream {
        let rx = self.sender.subscribe();
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_event_bus_receivers").set(self.sender.receiver_count() as f64);
        let stream = BroadcastStream::new(rx).filter_map(|res| match res {
            Ok(event) => Some(event),
            Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(n)) => {
                // A lag is silent data loss for this subscriber; count every
                // lost event so operators can size the bus capacity
                // ([core/observability] catalog).
                metrics::counter!("falcon_event_bus_lagged_events_total").increment(n);
                Some(Event::new(EventPayload::Lagged { lost: n }))
            }
        });
        Box::pin(stream)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
