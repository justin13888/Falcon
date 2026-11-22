//! Falcon alerts: delivering domain events off the bus to external
//! consumers. Today that is the MQTT / Home Assistant publisher
//! (server/mqtt.md); it consumes only `falcon-core` events, never another
//! subsystem (adr/0029-crate-topology.pkl).

mod mqtt;

pub use mqtt::run_publisher;
