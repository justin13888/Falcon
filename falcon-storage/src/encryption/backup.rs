//! Sealing database snapshots under the master key alone (adr/0062).
//!
//! A snapshot holds the wrapped data keys, so it cannot be sealed under one
//! of them: whoever restores it has the master key and nothing else. Each
//! snapshot gets a key of its own, HKDF-SHA-256 of the master key salted
//! with the snapshot's name, and is sealed in parts:
//!
//! `[ 1 byte format (1) | 8-byte master key id | 24-byte nonce | ciphertext | 16-byte tag ]`
//!
//! XChaCha20-Poly1305, with the header, the snapshot's name and which part
//! this is as associated data: a part renamed, reordered or moved to another
//! snapshot does not open.

use chacha20poly1305::XNonce;
use chacha20poly1305::aead::{Aead, Payload};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;

use super::{Envelope, NONCE_LEN, TAG_LEN, cipher, push_field};
use crate::error::EncryptionError;
use crate::key_vault::{KekId, SecretKey};

const FORMAT_V1: u8 = 1;
const KEK_ID_LEN: usize = 8;
const OVERHEAD: usize = 1 + KEK_ID_LEN + NONCE_LEN + TAG_LEN;
const KEY_INFO: &[u8] = b"falcon-db-snapshot-v1";
const SEAL_DOMAIN: &[u8] = b"falcon-db-snapshot-seal-v1\0";

/// Which piece of a snapshot a payload is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotPart {
    /// What describes the snapshot and counts its parts.
    Manifest,
    /// Piece `n` of the database file, from zero.
    Data(u32),
}

/// Seals and opens the parts of one snapshot.
pub struct SnapshotCipher {
    name: String,
    kek_id: KekId,
    key: SecretKey,
}

impl std::fmt::Debug for SnapshotCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapshotCipher")
            .field("name", &self.name)
            .field("kek_id", &self.kek_id)
            .finish_non_exhaustive()
    }
}

impl Envelope {
    /// The cipher of the snapshot called `name`. Touches no data key, so it
    /// works before there is a database.
    ///
    /// # Errors
    ///
    /// The key vault's error.
    pub async fn snapshot_cipher(&self, name: &str) -> Result<SnapshotCipher, EncryptionError> {
        let kek = self.kek().await?;
        let mut key = Zeroizing::new([0u8; 32]);
        Hkdf::<Sha256>::new(Some(name.as_bytes()), kek.key.as_bytes())
            .expand(KEY_INFO, key.as_mut_slice())
            .map_err(|_| EncryptionError::SealFailed)?;
        Ok(SnapshotCipher {
            name: name.to_string(),
            kek_id: kek.id,
            key: SecretKey::from_slice(key.as_slice())?,
        })
    }
}

impl SnapshotCipher {
    /// Seal `plaintext` as `part`.
    ///
    /// # Errors
    ///
    /// [`EncryptionError::SealFailed`].
    pub fn seal(&self, part: SnapshotPart, plaintext: &[u8]) -> Result<Vec<u8>, EncryptionError> {
        let mut nonce = [0u8; NONCE_LEN];
        rand::fill(&mut nonce);
        let ciphertext = cipher(&self.key)
            .encrypt(
                <&XNonce>::from(&nonce),
                Payload {
                    msg: plaintext,
                    aad: &self.aad(part),
                },
            )
            .map_err(|_| EncryptionError::SealFailed)?;
        let mut out = Vec::with_capacity(OVERHEAD + plaintext.len());
        out.push(FORMAT_V1);
        out.extend_from_slice(self.kek_id.as_bytes());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// Open what [`Self::seal`] made of `part` of this snapshot.
    ///
    /// # Errors
    ///
    /// [`EncryptionError::ForeignSnapshot`] for one sealed under another
    /// master key, [`EncryptionError::PayloadTooShort`] or
    /// [`EncryptionError::UnknownFormat`] for bytes this build did not seal,
    /// and [`EncryptionError::OpenFailed`] for a part that was altered or
    /// moved.
    pub fn open(&self, part: SnapshotPart, sealed: &[u8]) -> Result<Vec<u8>, EncryptionError> {
        if sealed.len() < OVERHEAD {
            return Err(EncryptionError::PayloadTooShort {
                got: sealed.len(),
                need: OVERHEAD,
            });
        }
        let (&format, rest) = sealed.split_first().ok_or(EncryptionError::OpenFailed)?;
        if format != FORMAT_V1 {
            return Err(EncryptionError::UnknownFormat(format));
        }
        let (kek_id, rest) = rest
            .split_first_chunk::<KEK_ID_LEN>()
            .ok_or(EncryptionError::OpenFailed)?;
        if kek_id != self.kek_id.as_bytes() {
            return Err(EncryptionError::ForeignSnapshot {
                snapshot: self.name.clone(),
                sealed_under: hex::encode(kek_id),
                configured: self.kek_id.to_string(),
            });
        }
        let (nonce, ciphertext) = rest
            .split_first_chunk::<NONCE_LEN>()
            .ok_or(EncryptionError::OpenFailed)?;
        cipher(&self.key)
            .decrypt(
                <&XNonce>::from(nonce),
                Payload {
                    msg: ciphertext,
                    aad: &self.aad(part),
                },
            )
            .map_err(|_| EncryptionError::OpenFailed)
    }

    fn aad(&self, part: SnapshotPart) -> Vec<u8> {
        let mut out = SEAL_DOMAIN.to_vec();
        out.push(FORMAT_V1);
        out.extend_from_slice(self.kek_id.as_bytes());
        push_field(&mut out, self.name.as_bytes());
        match part {
            SnapshotPart::Manifest => out.push(0),
            SnapshotPart::Data(n) => {
                out.push(1);
                out.extend_from_slice(&n.to_be_bytes());
            }
        }
        out
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::sync::Arc;

    use assert_matches::assert_matches;
    use proptest::prelude::*;

    use super::*;
    use crate::encryption::MemoryDekStore;
    use crate::key_vault::MockKeyVault;

    fn cipher_of(key: u8, name: &str) -> SnapshotCipher {
        let mut vault = MockKeyVault::new();
        vault
            .expect_current_key()
            .returning(move || SecretKey::from_slice(&[key; 32]));
        let envelope = Envelope::new(Arc::new(vault), Arc::new(MemoryDekStore::default()));
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(envelope.snapshot_cipher(name))
            .unwrap()
    }

    proptest! {
        /// A part opens as itself, in a process that knows only the master
        /// key and the snapshot's name, and with any byte changed not at all.
        #[test]
        fn a_part_opens_whole_or_not_at_all(
            plain in prop::collection::vec(any::<u8>(), 0..300),
            n: u32,
            at: prop::sample::Index,
            flip in 1_u8..,
        ) {
            let part = SnapshotPart::Data(n);
            let mut sealed = cipher_of(1, "s").seal(part, &plain).unwrap();
            prop_assert_eq!(sealed.len(), plain.len() + OVERHEAD);
            prop_assert_eq!(cipher_of(1, "s").open(part, &sealed).unwrap(), plain);
            let at = at.index(sealed.len());
            sealed[at] ^= flip;
            prop_assert!(cipher_of(1, "s").open(part, &sealed).is_err());
        }
    }

    /// A part put in place of another, of the manifest, or in another
    /// snapshot is refused.
    #[test]
    fn a_moved_part_does_not_open() {
        let cipher = cipher_of(1, "s");
        let sealed = cipher.seal(SnapshotPart::Data(0), b"page").unwrap();
        for part in [SnapshotPart::Data(1), SnapshotPart::Manifest] {
            assert_matches!(cipher.open(part, &sealed), Err(EncryptionError::OpenFailed));
        }
        assert_matches!(
            cipher_of(1, "t").open(SnapshotPart::Data(0), &sealed),
            Err(EncryptionError::OpenFailed)
        );
    }

    /// Another master key is named as the reason, and so is a payload that
    /// is no snapshot of ours.
    #[test]
    fn refusals_say_why() {
        let sealed = cipher_of(1, "s")
            .seal(SnapshotPart::Manifest, b"{}")
            .unwrap();
        let other = cipher_of(2, "s");
        assert_matches!(
            other.open(SnapshotPart::Manifest, &sealed),
            Err(EncryptionError::ForeignSnapshot { .. })
        );
        assert_matches!(
            other.open(SnapshotPart::Manifest, &sealed[..OVERHEAD - 1]),
            Err(EncryptionError::PayloadTooShort { .. })
        );
        let mut newer = sealed;
        newer[0] = 9;
        assert_matches!(
            other.open(SnapshotPart::Manifest, &newer),
            Err(EncryptionError::UnknownFormat(9))
        );
    }
}
