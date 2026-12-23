//! Stream tokens (adr/0068): what a media URL carries in place of the
//! caller's own credential, which a player cannot send and a URL must not.
//!
//! A token is `{expiry}.{mac}`: the Unix second it expires at, and an
//! HMAC-SHA-256 over that and the camera it admits to. It is checked with
//! the key alone, so every media request costs one hash and no query, and
//! any replica holding the same master key accepts it.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use falcon_core::CameraId;
use hmac::{Hmac, KeyInit as _, Mac as _};
use jiff::{SignedDuration, Timestamp};
use sha2::Sha256;

use super::AuthFailureReason;

/// How long a token admits. It also bounds how long one outlives the access
/// it was issued under, as nothing revokes it sooner.
pub const STREAM_TOKEN_TTL: Duration = Duration::from_secs(10 * 60);

/// Separates these MACs from any other use of the key.
const DOMAIN: &[u8] = b"falcon-stream-token-v1\0";

/// The key stream tokens are signed with.
#[derive(Clone)]
pub struct StreamKey(Hmac<Sha256>);

impl std::fmt::Debug for StreamKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StreamKey")
    }
}

impl StreamKey {
    #[must_use]
    pub fn new(key: &[u8; 32]) -> Self {
        // An HMAC takes a key of any length, so this cannot fail.
        match Hmac::new_from_slice(key) {
            Ok(mac) => Self(mac),
            Err(_) => unreachable!("HMAC-SHA-256 takes a 32-byte key"),
        }
    }

    /// A key of this process's own: its tokens are worth nothing to another
    /// replica, or after a restart.
    #[must_use]
    pub fn random() -> Self {
        Self::new(&rand::random())
    }

    fn mac(&self, camera: CameraId, expiry: i64) -> Hmac<Sha256> {
        let mut mac = self.0.clone();
        mac.update(DOMAIN);
        mac.update(camera.as_uuid().as_bytes());
        mac.update(&expiry.to_be_bytes());
        mac
    }

    /// A token for `camera` issued at `now`, and when it expires.
    #[must_use]
    pub fn issue(&self, camera: CameraId, now: Timestamp) -> (String, Timestamp) {
        let expires_at = now
            .saturating_add(SignedDuration::try_from(STREAM_TOKEN_TTL).unwrap_or_default())
            .unwrap_or(now);
        let expiry = expires_at.as_second();
        let mac = self.mac(camera, expiry).finalize().into_bytes();
        let token = format!("{expiry}.{}", URL_SAFE_NO_PAD.encode(mac));
        // What was signed is a whole second.
        (token, Timestamp::from_second(expiry).unwrap_or(now))
    }

    /// Check that `token` admits to `camera` at `now`.
    ///
    /// # Errors
    ///
    /// [`AuthFailureReason::Malformed`] for what is no token,
    /// [`AuthFailureReason::BadSignature`] for a forged one, one under
    /// another key, or another camera's, and [`AuthFailureReason::Expired`].
    pub fn verify(
        &self,
        token: &str,
        camera: CameraId,
        now: Timestamp,
    ) -> Result<(), AuthFailureReason> {
        let (expiry, mac) = token
            .split_once('.')
            .and_then(|(expiry, mac)| {
                Some((
                    expiry.parse::<i64>().ok()?,
                    URL_SAFE_NO_PAD.decode(mac).ok()?,
                ))
            })
            .ok_or(AuthFailureReason::Malformed)?;
        // Constant-time, and before the expiry, which only a genuine token
        // is told about.
        self.mac(camera, expiry)
            .verify_slice(&mac)
            .map_err(|_| AuthFailureReason::BadSignature)?;
        if expiry <= now.as_second() {
            return Err(AuthFailureReason::Expired);
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const NOW: Timestamp = Timestamp::UNIX_EPOCH;

    #[test]
    fn a_token_admits_to_its_camera_until_it_expires() {
        let key = StreamKey::new(&[7; 32]);
        let (camera, other) = (CameraId::new(), CameraId::new());
        let (token, expires_at) = key.issue(camera, NOW);
        assert_eq!(expires_at, "1970-01-01T00:10:00Z".parse().unwrap());
        let before = expires_at - SignedDuration::from_secs(1);
        assert_eq!(key.verify(&token, camera, before), Ok(()));
        assert_eq!(
            key.verify(&token, camera, expires_at),
            Err(AuthFailureReason::Expired)
        );
        assert_eq!(
            key.verify(&token, other, NOW),
            Err(AuthFailureReason::BadSignature)
        );
        assert_eq!(
            StreamKey::random().verify(&token, camera, NOW),
            Err(AuthFailureReason::BadSignature)
        );
        // A replica with the same key agrees.
        assert_eq!(StreamKey::new(&[7; 32]).verify(&token, camera, NOW), Ok(()));
    }

    #[test]
    fn what_is_no_token_is_malformed() {
        let key = StreamKey::random();
        for token in ["", ".", "1", "x.AAAA", "1.", "1.!!", "falcon_s_00"] {
            let refused = key.verify(token, CameraId::new(), NOW).unwrap_err();
            // An empty MAC decodes, and is a wrong one.
            let expected = if token == "1." {
                AuthFailureReason::BadSignature
            } else {
                AuthFailureReason::Malformed
            };
            assert_eq!(refused, expected, "{token:?}");
        }
    }

    #[test]
    fn a_key_does_not_print() {
        assert_eq!(format!("{:?}", StreamKey::new(&[7; 32])), "StreamKey");
    }

    proptest! {
        /// No other string of the token's alphabet is accepted, a longer
        /// expiry least of all, and a token needs no escaping in a URL.
        #[test]
        fn a_changed_token_is_refused(at in 0usize..60, to in "[0-9A-Za-z_-]") {
            let key = StreamKey::new(&[7; 32]);
            let camera = CameraId::new();
            let (token, _) = key.issue(camera, "2026-01-01T00:00:00Z".parse().unwrap());
            prop_assert!(token.bytes().all(
                |b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')
            ));
            let mut changed = token.clone();
            let at = at % token.len();
            changed.replace_range(at..=at, &to);
            prop_assume!(changed != token);
            prop_assert!(key.verify(&changed, camera, NOW).is_err());
        }
    }
}
