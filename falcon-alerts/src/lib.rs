//! Falcon alerts (adr/0004, adr/0072): per-user rules over review items and
//! faults of the system, and delivery of the notifications they raise. Only
//! a browser's own push service is ever in the path, and it cannot read
//! what it passes on (adr/0094).
//!
//! - [`PublishingReviewSink`] puts every review item analysis writes on the
//!   bus.
//! - [`AlertEngine`] checks each one against every enabled rule under the
//!   arming mode in force, applies cooldown, dedup and quiet hours, records
//!   the notification with one outbox delivery per channel, and publishes
//!   it, which is how SSE clients receive it. It also sends test
//!   notifications ([`falcon_core::AlertNotifier`]).
//! - [`FaultMonitor`] watches the cameras, the stores and the off-site
//!   copies, and has the engine raise what goes wrong the same way, whether
//!   or not anything is armed.
//! - [`OutboxWorker`] sends each delivery, an HMAC-signed webhook, a
//!   UnifiedPush message or an encrypted one to a browser, retrying with backoff.
//!
//! It consumes only `falcon-core` ports and events, never another
//! subsystem (adr/0077).

mod engine;
mod faults;
mod outbox;
mod review_sink;
mod rules;
mod send;
mod signature;
#[cfg(test)]
mod testing;
mod web_push;

pub use engine::AlertEngine;
pub use faults::{
    CHECK_INTERVAL, FaultMonitor, GAP_AFTER, LAG_AFTER, LAG_CHECK_INTERVAL, SILENT_AFTER,
};
pub use outbox::{
    BATCH, CONCURRENCY, FIRST_RETRY, LEASE, MAX_ATTEMPTS, MAX_RETRY, OutboxWorker, POLL, RETENTION,
    retry_delay,
};
pub use review_sink::PublishingReviewSink;
pub use rules::{MAX_TEXT_CHARS, describe, matches};
pub use send::{
    DELIVERY_HEADER, EVENT_HEADER, HttpSender, Outcome, PushPayload, REQUEST_TIMEOUT, Sender,
    WEBHOOK_EVENT, WebhookPayload,
};
pub use signature::{SIGNATURE_HEADER, SignatureError, sign, verify};
pub use web_push::{ServerKey, ServerKeySource, Subscription, SubscriptionError};
