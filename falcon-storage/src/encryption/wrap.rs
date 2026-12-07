//! Wrapping a data key under the master key, and unwrapping it.
//!
//! `[ 24-byte nonce | sealed key | 16-byte tag ]`, XChaCha20-Poly1305 under
//! the master key, with the master key's id and the DEK's id, scope and day
//! as associated data.

use chacha20poly1305::XNonce;
use chacha20poly1305::aead::{Aead, Payload};
use jiff::civil::Date;
use zeroize::Zeroizing;

use super::{DEK_ID_LEN, DekId, NONCE_LEN, TAG_LEN, WrappedDek, cipher, push_field};
use crate::error::EncryptionError;
use crate::key_vault::{KekId, SecretKey};

const WRAP_DOMAIN: &[u8] = b"falcon-dek-wrap-v1\0";

/// A wrapped DEK's associated data: the master key it is under and the
/// DEK's id, scope and day, so a row edited onto another scope or day, or
/// relabelled with another master key, does not unwrap.
fn wrap_aad(kek_id: KekId, id: DekId, scope: &str, day: Date) -> Vec<u8> {
    let mut out = Vec::with_capacity(WRAP_DOMAIN.len() + 8 + DEK_ID_LEN + 32);
    out.extend_from_slice(WRAP_DOMAIN);
    out.extend_from_slice(kek_id.as_bytes());
    out.extend_from_slice(id.as_bytes());
    push_field(&mut out, scope.as_bytes());
    push_field(&mut out, day.to_string().as_bytes());
    out
}

/// Seal `dek` under `kek`.
pub(super) fn wrap(
    kek: &SecretKey,
    kek_id: KekId,
    id: DekId,
    scope: &str,
    day: Date,
    dek: &SecretKey,
) -> Result<Vec<u8>, EncryptionError> {
    let mut nonce = [0u8; NONCE_LEN];
    rand::fill(&mut nonce);
    let aad = wrap_aad(kek_id, id, scope, day);
    let sealed = cipher(kek)
        .encrypt(
            <&XNonce>::from(&nonce),
            Payload {
                msg: dek.as_bytes(),
                aad: &aad,
            },
        )
        .map_err(|_| EncryptionError::SealFailed)?;
    let mut out = Vec::with_capacity(NONCE_LEN + sealed.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Reverse [`wrap`] for `stored`, under `kek`.
pub(super) fn unwrap(kek: &SecretKey, stored: &WrappedDek) -> Result<SecretKey, EncryptionError> {
    let (nonce, sealed) = stored.wrapped.split_first_chunk::<NONCE_LEN>().ok_or(
        EncryptionError::PayloadTooShort {
            got: stored.wrapped.len(),
            need: NONCE_LEN + 32 + TAG_LEN,
        },
    )?;
    let aad = wrap_aad(stored.kek_id, stored.id, &stored.scope, stored.day);
    let plain = Zeroizing::new(
        cipher(kek)
            .decrypt(
                <&XNonce>::from(nonce),
                Payload {
                    msg: sealed,
                    aad: &aad,
                },
            )
            .map_err(|_| EncryptionError::OpenFailed)?,
    );
    SecretKey::from_slice(&plain)
}
