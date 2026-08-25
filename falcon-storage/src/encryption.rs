//! Authenticated encryption for segment payloads.
//!
//! Wire format (concatenated bytes):
//!   `[ 24 bytes XChaCha20 nonce | ciphertext + 16-byte Poly1305 tag ]`
//!
//! Each segment uses a fresh random nonce. Per-segment subkeys are derived
//! from the master key + AAD via HKDF-SHA-256 so the master never directly
//! encrypts user data — this means master-key rotation only requires
//! reading the master key once per segment, and the same nonce reuse risk
//! is bounded per subkey rather than across the whole dataset.

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use rand::RngCore;
use sha2::Sha256;
use tracing::instrument;
use zeroize::Zeroizing;

use crate::error::EncryptionError;
use crate::key_vault::KeyVault;

/// Symmetric, authenticated segment encryption.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait SegmentEncryption: Send + Sync + 'static {
    /// Seal `plaintext` with `aad` as additional authenticated data. The
    /// returned `Bytes` is opaque; only [`Self::open`] can recover it.
    async fn seal(&self, plaintext: Bytes, aad: &[u8]) -> Result<Bytes, EncryptionError>;

    /// Reverse of [`Self::seal`]. The `aad` MUST match the one used at
    /// seal time; differing AAD causes authentication failure.
    async fn open(&self, sealed: Bytes, aad: &[u8]) -> Result<Bytes, EncryptionError>;
}

/// XChaCha20-Poly1305 implementation.
#[derive(Clone)]
pub struct ChaCha20Encryption {
    vault: Arc<dyn KeyVault>,
    /// HKDF info string -- bumped if the wire format ever changes so old
    /// data fails to decrypt loudly rather than silently producing garbage.
    info: &'static [u8],
}

const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const HKDF_INFO_V1: &[u8] = b"falcon-segment-encryption-v1";

impl ChaCha20Encryption {
    pub fn new(vault: Arc<dyn KeyVault>) -> Self {
        Self {
            vault,
            info: HKDF_INFO_V1,
        }
    }

    /// Derived subkeys are key material too: the returned buffer is wrapped
    /// in [`Zeroizing`] so every intermediate copy held by `seal`/`open` is
    /// wiped on drop (docs/storage/encryption.md D6).
    fn derive_subkey(
        &self,
        master: &[u8; 32],
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
    ) -> Zeroizing<[u8; 32]> {
        // Salt = nonce; info = static + AAD. HKDF-Expand outputs 32 bytes.
        let hk = Hkdf::<Sha256>::new(Some(nonce), master);
        let mut subkey = Zeroizing::new([0u8; 32]);
        // The HKDF expand call needs a single info buffer; concatenate.
        let mut info_buf = Vec::with_capacity(self.info.len() + aad.len());
        info_buf.extend_from_slice(self.info);
        info_buf.extend_from_slice(aad);
        // expand is infallible for output_len <= 255*hash_len, which it is
        // here. We pattern-match instead of `expect` to avoid a clippy denial.
        if hk.expand(&info_buf, subkey.as_mut()).is_err() {
            unreachable!("HKDF-SHA-256 expand of 32 bytes is infallible");
        }
        subkey
    }
}

impl std::fmt::Debug for ChaCha20Encryption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChaCha20Encryption").finish_non_exhaustive()
    }
}

#[async_trait]
impl SegmentEncryption for ChaCha20Encryption {
    #[instrument(skip(self, plaintext, aad), fields(plaintext_len = plaintext.len(), aad_len = aad.len()))]
    async fn seal(&self, plaintext: Bytes, aad: &[u8]) -> Result<Bytes, EncryptionError> {
        let master = self.vault.current_key().await?;
        let mut nonce = [0u8; NONCE_LEN];
        rand::thread_rng().fill_bytes(&mut nonce);
        let subkey = self.derive_subkey(master.as_bytes(), &nonce, aad);
        let cipher = XChaCha20Poly1305::new(Key::from_slice(&*subkey));
        let xnonce = XNonce::from_slice(&nonce);
        let mut ciphertext = cipher
            .encrypt(xnonce, plaintext.as_ref())
            .map_err(|_| EncryptionError::SealFailed)?;
        // Output: nonce || ciphertext_with_tag
        let mut out = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        out.extend_from_slice(&nonce);
        out.append(&mut ciphertext);
        Ok(Bytes::from(out))
    }

    #[instrument(skip(self, sealed, aad), fields(sealed_len = sealed.len(), aad_len = aad.len()))]
    async fn open(&self, sealed: Bytes, aad: &[u8]) -> Result<Bytes, EncryptionError> {
        let min_len = NONCE_LEN + TAG_LEN;
        if sealed.len() < min_len {
            return Err(EncryptionError::PayloadTooShort {
                got: sealed.len(),
                need: min_len,
            });
        }
        let master = self.vault.current_key().await?;
        let (nonce_bytes, ciphertext) = sealed.split_at(NONCE_LEN);
        let nonce_arr: [u8; NONCE_LEN] =
            nonce_bytes
                .try_into()
                .map_err(|_| EncryptionError::PayloadTooShort {
                    got: sealed.len(),
                    need: min_len,
                })?;
        let subkey = self.derive_subkey(master.as_bytes(), &nonce_arr, aad);
        let cipher = XChaCha20Poly1305::new(Key::from_slice(&*subkey));
        let xnonce = XNonce::from_slice(&nonce_arr);
        let plaintext = cipher
            .decrypt(xnonce, ciphertext)
            .map_err(|_| EncryptionError::OpenFailed)?;
        Ok(Bytes::from(plaintext))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    use crate::key_vault::SecretKey;

    struct StaticVault {
        key: [u8; 32],
    }
    #[async_trait]
    impl KeyVault for StaticVault {
        async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
            SecretKey::from_slice(&self.key)
        }
    }

    fn enc() -> ChaCha20Encryption {
        let vault = Arc::new(StaticVault { key: [9u8; 32] });
        ChaCha20Encryption::new(vault)
    }

    #[tokio::test]
    async fn round_trip() {
        let e = enc();
        let plaintext = Bytes::from_static(b"hello segment");
        let aad = b"camera-1/segment-42";
        let sealed = e.seal(plaintext.clone(), aad).await.unwrap();
        assert_ne!(sealed, plaintext, "sealed must not equal plaintext");
        let opened = e.open(sealed, aad).await.unwrap();
        assert_eq!(opened, plaintext);
    }

    #[tokio::test]
    async fn different_aad_fails_authentication() {
        let e = enc();
        let plaintext = Bytes::from_static(b"hello segment");
        let sealed = e.seal(plaintext.clone(), b"aad-A").await.unwrap();
        let err = e.open(sealed, b"aad-B").await.unwrap_err();
        assert!(matches!(err, EncryptionError::OpenFailed));
    }

    #[tokio::test]
    async fn tampered_ciphertext_fails() {
        let e = enc();
        let plaintext = Bytes::from_static(b"hello segment");
        let mut sealed = e.seal(plaintext, b"aad").await.unwrap().to_vec();
        // Flip a bit beyond the nonce.
        sealed[NONCE_LEN + 2] ^= 0x01;
        let err = e.open(Bytes::from(sealed), b"aad").await.unwrap_err();
        assert!(matches!(err, EncryptionError::OpenFailed));
    }

    #[tokio::test]
    async fn payload_too_short() {
        let e = enc();
        let err = e
            .open(Bytes::from_static(b"short"), b"aad")
            .await
            .unwrap_err();
        assert!(matches!(err, EncryptionError::PayloadTooShort { .. }));
    }

    #[tokio::test]
    async fn nonces_are_unique_across_seal_calls() {
        let e = enc();
        let a = e.seal(Bytes::from_static(b"x"), b"aad").await.unwrap();
        let b = e.seal(Bytes::from_static(b"x"), b"aad").await.unwrap();
        assert_ne!(&a[..NONCE_LEN], &b[..NONCE_LEN], "fresh nonces required");
    }
}
