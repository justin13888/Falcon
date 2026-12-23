//! Webhook signatures (adr/0043).
//!
//! Each webhook request carries `X-Falcon-Signature: t=<unix seconds>,
//! v1=<hex>`, where the hex is HMAC-SHA256, keyed by the channel's secret,
//! over `<t>.<body>`: the timestamp, a full stop and the exact body bytes.
//! A receiver recomputes it, compares in constant time, and refuses a `t`
//! too far from its own clock, so a captured request cannot be replayed
//! later.

use hmac::{Hmac, KeyInit, Mac as _};
use sha2::Sha256;

/// The request header that carries the signature.
pub const SIGNATURE_HEADER: &str = "X-Falcon-Signature";

/// The signature scheme's version tag.
const SCHEME: &str = "v1";

fn mac(secret: &[u8], timestamp: i64, body: &[u8]) -> Hmac<Sha256> {
    // HMAC accepts a key of any length, so the fallback is never taken.
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret)
        .unwrap_or_else(|_| <Hmac<Sha256> as KeyInit>::new(&Default::default()));
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    mac
}

/// The `X-Falcon-Signature` value for `body` sent at `timestamp`.
#[must_use]
pub fn sign(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    let tag = mac(secret, timestamp, body).finalize().into_bytes();
    format!("t={timestamp},{SCHEME}={}", hex::encode(tag))
}

/// Why a signature was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SignatureError {
    #[error("the signature header is malformed")]
    Malformed,
    #[error("the signature's timestamp is outside the tolerance")]
    Stale,
    #[error("the signature does not match the body")]
    Mismatch,
}

/// Check a `X-Falcon-Signature` value against `body`, refusing one whose
/// timestamp is more than `tolerance_seconds` from `now`. What a webhook
/// receiver does; Falcon itself only signs.
///
/// # Errors
///
/// [`SignatureError`] saying why the signature was refused.
pub fn verify(
    secret: &[u8],
    header: &str,
    body: &[u8],
    now: i64,
    tolerance_seconds: i64,
) -> Result<(), SignatureError> {
    let mut timestamp = None;
    let mut tag = None;
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", t)) => timestamp = t.parse::<i64>().ok(),
            Some((SCHEME, v)) => tag = hex::decode(v).ok(),
            _ => {}
        }
    }
    let (Some(timestamp), Some(tag)) = (timestamp, tag) else {
        return Err(SignatureError::Malformed);
    };
    if now.abs_diff(timestamp) > tolerance_seconds.unsigned_abs() {
        return Err(SignatureError::Stale);
    }
    mac(secret, timestamp, body)
        .verify_slice(&tag)
        .map_err(|_| SignatureError::Mismatch)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// A known answer computed independently of this module:
    /// HMAC-SHA256("key", "1.{}") from Python's hmac module.
    #[test]
    fn known_answer() {
        assert_eq!(
            sign(b"key", 1, b"{}"),
            "t=1,v1=1ba6b8171186efc613e8bcc0cbdab2748f24984d7c5a84faa2637afa0e40d224"
        );
    }

    proptest! {
        #[test]
        fn a_signature_verifies_and_any_change_breaks_it(
            secret in proptest::collection::vec(any::<u8>(), 0..64),
            body in proptest::collection::vec(any::<u8>(), 0..256),
            t in 0i64..4_000_000_000,
            flip in any::<usize>(),
        ) {
            let header = sign(&secret, t, &body);
            prop_assert_eq!(verify(&secret, &header, &body, t + 299, 300), Ok(()));
            prop_assert_eq!(verify(&secret, &header, &body, t + 301, 300), Err(SignatureError::Stale));
            let mut other = body.clone();
            if other.is_empty() {
                other.push(0);
            } else {
                let i = flip % other.len();
                if let Some(b) = other.get_mut(i) { *b ^= 1; }
            }
            prop_assert_eq!(verify(&secret, &header, &other, t, 300), Err(SignatureError::Mismatch));
            let mut wrong = secret.clone();
            wrong.push(1);
            prop_assert_eq!(verify(&wrong, &header, &body, t, 300), Err(SignatureError::Mismatch));
        }
    }

    #[test]
    fn malformed_headers_are_refused() {
        for header in ["", "t=1", "v1=00", "t=x,v1=00", "t=1,v1=zz"] {
            assert_eq!(
                verify(b"k", header, b"", 1, 300),
                Err(SignatureError::Malformed),
                "{header}"
            );
        }
    }
}
