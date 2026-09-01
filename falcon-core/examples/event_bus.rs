//! The event bus: fan-out, and what happens when a subscriber falls behind.
//!
//! ```text
//! cargo run -p falcon-core --example event_bus
//! ```
//!
//! The bus is the spine of Falcon's decoupling ([core/event-bus.md]): the
//! recorder, supervisor and CV scheduler publish; HLS, MQTT and GraphQL
//! subscriptions consume. Two properties surprise people, and both are
//! deliberate, so this example demonstrates them rather than describing
//! them:
//!
//! 1. **Publishing with no subscribers is a no-op, not an error.** A
//!    producer never learns or cares whether anyone is listening.
//! 2. **A slow subscriber loses events rather than blocking the producer.**
//!    It is not disconnected; it receives a synthetic `Lagged { lost }`
//!    marker in-stream, so loss is visible at the point it happened rather
//!    than inferred later from a gap.

use std::sync::Arc;

use falcon_core::{
    BroadcastEventBus, CameraId, CameraState, CameraStateChangedEvent, Event, EventBus,
    EventPayload,
};
use tokio_stream::StreamExt as _;

#[tokio::main]
async fn main() {
    // A deliberately tiny bus so lag is reachable in a few lines. Server
    // wiring uses a far larger capacity (core/event-bus.md).
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(4));
    let camera_id = CameraId::new();

    // 1. Nobody is listening yet. This is a no-op, not an error.
    bus.publish(state_change(camera_id, CameraState::Connecting));
    println!("published with no subscribers: fine, and dropped");

    // 2. Fan-out: every subscriber gets every event.
    let mut a = bus.subscribe();
    let mut b = bus.subscribe();
    bus.publish(state_change(camera_id, CameraState::Healthy));

    for (name, sub) in [("a", &mut a), ("b", &mut b)] {
        match sub.next().await {
            Some(evt) => println!("subscriber {name} saw {}", describe(&evt)),
            None => println!("subscriber {name} closed"),
        }
    }

    // 3. Lag. `b` stops reading; the producer keeps going and is never
    //    blocked. Overrunning the ring costs `b` events, not the producer
    //    throughput -- "recording never waits for delivery".
    for _ in 0..16 {
        bus.publish(state_change(camera_id, CameraState::Degraded));
    }
    println!("published 16 more while subscriber b was not reading");

    // `b` is told what it lost, in-stream, at the point it happened.
    let mut lost_total = 0u64;
    let mut delivered = 0usize;
    while let Ok(Some(evt)) =
        tokio::time::timeout(std::time::Duration::from_millis(50), b.next()).await
    {
        match evt.payload {
            EventPayload::Lagged { lost } => lost_total += lost,
            _ => delivered += 1,
        }
    }
    println!("subscriber b: {delivered} delivered, {lost_total} reported lost");
    println!("it was never disconnected, and the producer never blocked");
}

fn state_change(camera_id: CameraId, state: CameraState) -> Event {
    Event::new(EventPayload::CameraStateChanged(CameraStateChangedEvent {
        camera_id,
        state,
        detail: None,
    }))
}

fn describe(evt: &Event) -> String {
    match &evt.payload {
        EventPayload::CameraStateChanged(c) => format!("camera {:?}", c.state),
        other => format!("{other:?}"),
    }
}
