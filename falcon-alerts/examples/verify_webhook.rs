//! Receiving a Falcon webhook: checking its signature.
//!
//! ```text
//! cargo run -p falcon-alerts --example verify_webhook
//! ```
//!
//! Falcon signs every webhook request (adr/0043) with the channel's secret:
//! `X-Falcon-Signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "<t>.<body>">`.
//! A receiver recomputes the HMAC over the exact bytes it received,
//! compares in constant time, and refuses a timestamp far from its own
//! clock, so a captured request cannot be replayed later. `X-Falcon-Delivery`
//! stays the same across retries of one delivery, so a receiver that saw
//! it already can drop the repeat.

#![allow(clippy::print_stdout)]

use falcon_alerts::{SignatureError, sign, verify};

fn main() {
    let secret = b"the secret returned when the webhook was created";
    let body = br#"{"event":"alert.notification","delivery_id":"..."}"#;
    let sent_at = 1_800_000_000;

    // What Falcon sends.
    let header = sign(secret, sent_at, body);
    println!("X-Falcon-Signature: {header}");

    // What the receiver checks, allowing five minutes of clock skew.
    let tolerance = 300;
    let outcomes: [(&str, Result<(), SignatureError>); 4] = [
        (
            "as received",
            verify(secret, &header, body, sent_at + 2, tolerance),
        ),
        (
            "body altered",
            verify(secret, &header, b"{}", sent_at + 2, tolerance),
        ),
        (
            "wrong secret",
            verify(b"guess", &header, body, sent_at + 2, tolerance),
        ),
        (
            "replayed an hour later",
            verify(secret, &header, body, sent_at + 3600, tolerance),
        ),
    ];
    for (case, outcome) in outcomes {
        match outcome {
            Ok(()) => println!("{case}: accepted"),
            Err(e) => println!("{case}: refused, {e}"),
        }
    }
}
