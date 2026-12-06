//! Falcon alerts: delivering domain events off the bus to external
//! consumers. It consumes only `falcon-core` events, never another
//! subsystem (adr/0029-crate-topology.pkl).
//!
//! Empty for now: the MQTT / Home Assistant publisher it used to hold is
//! removed (adr/0003-remove-home-assistant-mqtt.pkl), and the alert-rule
//! engine with SSE, UnifiedPush and signed-webhook delivery
//! (adr/0004-notifications.pkl) lands here next.
