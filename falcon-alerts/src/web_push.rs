//! Web Push (adr/0094): what a browser's push service needs to take a
//! message, and to pass it on unread.
//!
//! The message is encrypted for the one browser that subscribed (RFC 8291),
//! and each request is signed by this server's own key (RFC 8292), the only
//! one the browser's subscription accepts.

use std::sync::Arc;

use async_trait::async_trait;
use aws_lc_rs::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::agreement::{ECDH_P256, PrivateKey, UnparsedPublicKey, agree};
use aws_lc_rs::error::Unspecified;
use aws_lc_rs::hkdf::{HKDF_SHA256, KeyType, Prk, Salt};
use aws_lc_rs::rand::{SystemRandom, fill};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use falcon_core::PortError;
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use url::{Host, Url};

/// The push services of the browsers that have one, by the domain their
/// endpoints are under. A subscription comes from a browser, so any account
/// may add one, and the server sends nowhere else for it.
const SERVICES: [&str; 4] = [
    "fcm.googleapis.com",
    "push.services.mozilla.com",
    "push.apple.com",
    "notify.windows.com",
];

/// The longest message every push service takes (RFC 8291, section 4).
const MAX_PLAINTEXT: usize = 3993;
/// The one record's size, as the header states it.
const RECORD_SIZE: u32 = 4096;
/// How long a signature is good for: RFC 8292 allows a day.
const SIGNATURE_LIFETIME: SignedDuration = SignedDuration::from_hours(12);
/// Whom a push service can turn to: the project, as the operator's address
/// is nobody else's business.
const CONTACT: &str = "https://github.com/justin13888/Falcon";

/// Why a subscription is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SubscriptionError {
    #[error("the endpoint is not an https URL of a known browser's push service")]
    Endpoint,
    #[error("the subscription's keys are malformed")]
    Keys,
}

/// Where one browser takes messages, and the keys it reads them with.
#[derive(Clone, PartialEq, Eq)]
pub struct Subscription {
    /// Whoever has it can address the browser, though not write to it
    /// without the server's key.
    pub endpoint: String,
    /// The browser's public key, base64url.
    pub p256dh: String,
    /// The secret it shares with this server, base64url.
    pub auth: String,
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription").finish_non_exhaustive()
    }
}

impl Subscription {
    /// Check that messages can be sent to it, and may be.
    ///
    /// # Errors
    ///
    /// [`SubscriptionError`] naming the part refused.
    pub fn check(&self) -> Result<(), SubscriptionError> {
        origin(&self.endpoint)?;
        encrypt(b"", self).map(drop)
    }
}

/// The origin of a known push service's `endpoint`.
fn origin(endpoint: &str) -> Result<String, SubscriptionError> {
    let url = Url::parse(endpoint).map_err(|_| SubscriptionError::Endpoint)?;
    let known = match url.host() {
        Some(Host::Domain(host)) => SERVICES.iter().any(|service| {
            host.strip_suffix(service)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        }),
        _ => false,
    };
    let plain = url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    if known && plain {
        Ok(url.origin().ascii_serialization())
    } else {
        Err(SubscriptionError::Endpoint)
    }
}

/// This server's identity towards push services, made once per
/// installation. A subscription is bound to it: with another key, every
/// device has to subscribe again.
pub struct ServerKey {
    pair: EcdsaKeyPair,
}

impl std::fmt::Debug for ServerKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerKey").finish_non_exhaustive()
    }
}

impl ServerKey {
    /// A new key in PKCS #8, to be sealed and stored.
    ///
    /// # Errors
    ///
    /// When the cryptographic library fails.
    pub fn generate() -> Result<Vec<u8>, Unspecified> {
        let document =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())?;
        Ok(document.as_ref().to_vec())
    }

    /// The key [`Self::generate`] made.
    ///
    /// # Errors
    ///
    /// When `pkcs8` is not such a key.
    pub fn from_pkcs8(pkcs8: &[u8]) -> Result<Self, Unspecified> {
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8)
            .map(|pair| Self { pair })
            .map_err(|_| Unspecified)
    }

    /// The public key a browser subscribes with (`applicationServerKey`),
    /// base64url.
    #[must_use]
    pub fn public(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.pair.public_key())
    }

    /// The `Authorization` header of a request to `endpoint` at `now`.
    pub(crate) fn authorization(
        &self,
        endpoint: &str,
        now: Timestamp,
    ) -> Result<String, SubscriptionError> {
        #[derive(Serialize)]
        struct Claims<'a> {
            aud: String,
            exp: i64,
            sub: &'a str,
        }
        let claims = Claims {
            aud: origin(endpoint)?,
            exp: now.as_second().saturating_add(SIGNATURE_LIFETIME.as_secs()),
            sub: CONTACT,
        };
        let claims = serde_json::to_vec(&claims).map_err(|_| SubscriptionError::Endpoint)?;
        let signed = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#),
            URL_SAFE_NO_PAD.encode(claims)
        );
        let signature = self
            .pair
            .sign(&SystemRandom::new(), signed.as_bytes())
            .map_err(|_| SubscriptionError::Keys)?;
        Ok(format!(
            "vapid t={signed}.{}, k={}",
            URL_SAFE_NO_PAD.encode(signature.as_ref()),
            self.public()
        ))
    }
}

/// Where the server's key is kept.
#[async_trait]
pub trait ServerKeySource: Send + Sync + 'static {
    /// The installation's key, made on first use.
    async fn server_key(&self) -> Result<Arc<ServerKey>, PortError>;
}

/// `message` as only the browser that made `subscription` can read it: the
/// body of a request with `Content-Encoding: aes128gcm`. One over 3993
/// bytes is refused.
pub(crate) fn encrypt(
    message: &[u8],
    subscription: &Subscription,
) -> Result<Vec<u8>, SubscriptionError> {
    let mut salt = [0; 16];
    let sealed = fill(&mut salt)
        .and_then(|()| PrivateKey::generate(&ECDH_P256))
        .map_err(|_| SubscriptionError::Keys)?;
    encrypt_with(message, subscription, &sealed, &salt)
}

fn encrypt_with(
    message: &[u8],
    subscription: &Subscription,
    own: &PrivateKey,
    salt: &[u8; 16],
) -> Result<Vec<u8>, SubscriptionError> {
    let decode = |text: &str| {
        URL_SAFE_NO_PAD
            .decode(text.trim_end_matches('='))
            .map_err(|_| SubscriptionError::Keys)
    };
    let theirs = decode(&subscription.p256dh)?;
    let auth = decode(&subscription.auth)?;
    if theirs.len() != 65 || auth.len() != 16 || message.len() > MAX_PLAINTEXT {
        return Err(SubscriptionError::Keys);
    }
    seal(message, &theirs, &auth, own, salt).map_err(|_| SubscriptionError::Keys)
}

fn seal(
    message: &[u8],
    theirs: &[u8],
    auth: &[u8],
    own: &PrivateKey,
    salt: &[u8; 16],
) -> Result<Vec<u8>, Unspecified> {
    let public = own.compute_public_key()?;
    let public = public.as_ref();
    let input: [u8; 32] = agree(
        own,
        UnparsedPublicKey::new(&ECDH_P256, theirs),
        Unspecified,
        |shared| {
            let secret = Salt::new(HKDF_SHA256, auth).extract(shared);
            derive(&secret, &[b"WebPush: info\0", theirs, public])
        },
    )?;
    let secret = Salt::new(HKDF_SHA256, salt).extract(&input);
    let key: [u8; 16] = derive(&secret, &[b"Content-Encoding: aes128gcm\0"])?;
    let nonce: [u8; 12] = derive(&secret, &[b"Content-Encoding: nonce\0"])?;

    // The delimiter of the last record, with no padding after it.
    let mut record = [message, &[2]].concat();
    LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key)?).seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::empty(),
        &mut record,
    )?;
    let public_len = u8::try_from(public.len()).map_err(|_| Unspecified)?;
    Ok([
        salt.as_slice(),
        &RECORD_SIZE.to_be_bytes(),
        &[public_len],
        public,
        &record,
    ]
    .concat())
}

/// The length of a derived key.
struct Length(usize);

impl KeyType for Length {
    fn len(&self) -> usize {
        self.0
    }
}

fn derive<const N: usize>(secret: &Prk, info: &[&[u8]]) -> Result<[u8; N], Unspecified> {
    let mut out = [0; N];
    secret.expand(info, Length(N))?.fill(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests;
