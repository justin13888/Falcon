//! The envelope's byte layout and the data its seal authenticates.

use chacha20poly1305::aead::KeyInit;
use chacha20poly1305::{Key, XChaCha20Poly1305};
use jiff::civil::Date;

use super::store::{DekId, WrappedDek};
use crate::error::EncryptionError;
use crate::key_vault::{KekId, SecretKey};

/// The only sealed format this build writes and reads.
pub(super) const FORMAT_V2: u8 = 2;

pub(super) const DEK_ID_LEN: usize = 16;

pub(super) const NONCE_LEN: usize = 24;

pub(super) const TAG_LEN: usize = 16;

/// Format byte, DEK id, nonce.
const HEADER_LEN: usize = 1 + DEK_ID_LEN + NONCE_LEN;

/// How many bytes sealing adds to a payload: its header and its tag.
pub const ENVELOPE_OVERHEAD: usize = HEADER_LEN + TAG_LEN;

pub(super) const SEAL_DOMAIN: &[u8] = b"falcon-envelope-v2\0";

pub(super) fn foreign(stored: &WrappedDek, configured: KekId) -> EncryptionError {
    EncryptionError::ForeignKek {
        dek: stored.id.to_string(),
        wrapped_under: stored.kek_id.to_string(),
        configured: configured.to_string(),
    }
}

/// The cipher under `key`. Built per operation: key setup is a copy, and
/// the cipher zeroizes its copy on drop.
pub(super) fn cipher(key: &SecretKey) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(<&Key>::from(key.as_bytes()))
}

/// `bytes`, prefixed with their length as a big-endian `u16`, so adjacent
/// fields of associated data cannot be shifted into one another.
pub(super) fn push_field(out: &mut Vec<u8>, bytes: &[u8]) {
    let len = u16::try_from(bytes.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

/// A sealed payload's associated data: the format and DEK id of its
/// header, the DEK's scope and day, then the caller's context.
pub(super) fn sealed_aad(id: DekId, scope: &str, day: Date, aad: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(SEAL_DOMAIN.len() + 1 + DEK_ID_LEN + 32 + aad.len());
    out.extend_from_slice(SEAL_DOMAIN);
    out.push(FORMAT_V2);
    out.extend_from_slice(id.as_bytes());
    push_field(&mut out, scope.as_bytes());
    push_field(&mut out, day.to_string().as_bytes());
    out.extend_from_slice(aad);
    out
}
