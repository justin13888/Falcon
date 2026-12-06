//! The opaque secrets Falcon issues: session tokens, API tokens and the
//! first-run setup token.
//!
//! A secret is a kind prefix and 32 random bytes, hex-encoded, so every
//! one is an RFC 6750 `b64token` and its kind is visible without a lookup.
//! Only its SHA-256 is stored: 256 random bits need no slow hash.

use sha2::{Digest as _, Sha256};

/// What a secret grants, read from its prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    /// A login session (`falcon_s_`).
    Session,
    /// A scoped API token (`falcon_t_`).
    ApiToken,
}

impl SecretKind {
    const fn prefix(self) -> &'static str {
        match self {
            Self::Session => "falcon_s_",
            Self::ApiToken => "falcon_t_",
        }
    }

    /// The kind `secret` claims by its prefix, or `None` for a string that
    /// is not a Falcon secret (an OIDC JWT, say).
    #[must_use]
    pub fn of(secret: &str) -> Option<Self> {
        [Self::Session, Self::ApiToken]
            .into_iter()
            .find(|kind| secret.starts_with(kind.prefix()))
    }
}

/// A fresh secret of `kind`.
#[must_use]
pub fn generate(kind: SecretKind) -> String {
    format!(
        "{}{}",
        kind.prefix(),
        hex::encode(rand::random::<[u8; 32]>())
    )
}

/// The first-run setup token: a bare 32-byte hex secret, typed once.
#[must_use]
pub(crate) fn generate_setup_token() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

/// The stored form of a secret: lowercase hex SHA-256.
#[must_use]
pub fn digest(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_carry_their_kind_and_are_unique() {
        for kind in [SecretKind::Session, SecretKind::ApiToken] {
            let a = generate(kind);
            assert_eq!(SecretKind::of(&a), Some(kind));
            assert_ne!(a, generate(kind));
            assert_eq!(a.len(), kind.prefix().len() + 64);
        }
        assert_eq!(SecretKind::of("eyJhbGciOi.x.y"), None);
        assert_eq!(generate_setup_token().len(), 64);
    }

    #[test]
    fn digest_is_stable_hex_sha256() {
        assert_eq!(
            digest("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(digest("falcon_s_a"), digest("falcon_s_b"));
    }
}
