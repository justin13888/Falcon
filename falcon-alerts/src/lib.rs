//! Falcon alerts (adr/0004, adr/0043): per-user rules over review items,
//! and delivery of the notifications they raise with no public relay in
//! the path.
//!
//! - [`PublishingReviewSink`] puts every review item analysis writes on the
//!   bus.
//! - [`AlertEngine`] checks each one against every enabled rule under the
//!   arming mode in force, applies cooldown, dedup and quiet hours, records
//!   the notification with one outbox delivery per channel, and publishes
//!   it, which is how SSE clients receive it. It also sends test
//!   notifications ([`falcon_core::AlertNotifier`]).
//! - [`OutboxWorker`] sends each delivery, an HMAC-signed webhook or a
//!   UnifiedPush message, retrying with backoff.
//!
//! It consumes only `falcon-core` ports and events, never another
//! subsystem (adr/0029).

mod engine;
mod outbox;
mod review_sink;
mod rules;
mod schedule;
mod send;
mod signature;
#[cfg(test)]
mod testing;

pub use engine::AlertEngine;
pub use outbox::{
    BATCH, CONCURRENCY, FIRST_RETRY, LEASE, MAX_ATTEMPTS, MAX_RETRY, OutboxWorker, POLL, RETENTION,
    retry_delay,
};
pub use review_sink::PublishingReviewSink;
pub use rules::{MAX_TEXT_CHARS, describe, matches};
pub use schedule::{effective_mode, in_quiet_hours, latest_transition};
pub use send::{
    DELIVERY_HEADER, EVENT_HEADER, HttpSender, Outcome, PushPayload, REQUEST_TIMEOUT, Sender,
    WEBHOOK_EVENT, WebhookPayload,
};
pub use signature::{SIGNATURE_HEADER, SignatureError, sign, verify};
