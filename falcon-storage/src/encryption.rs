//! Envelope encryption (adr/0049).
//!
//! The master key (KEK) wraps data keys (DEKs); DEKs seal data. There is
//! one DEK per [`KeyScope`] (a camera, or the system) and UTC day, made the
//! first time that scope seals something that day, wrapped under the KEK
//! and kept in a [`DekStore`] (the database's `data_keys`). The KEK is read
//! from its vault once, and unwrapped DEKs are cached, so a seal or open
//! touches neither the key file nor the database once warm. Every key held
//! in memory zeroizes on drop.
//!
//! A sealed payload names the DEK that sealed it:
//!
//! `[ 1 byte format (2) | 16-byte DEK id | 24-byte nonce | ciphertext | 16-byte tag ]`
//!
//! It is XChaCha20-Poly1305 under the DEK. The associated data binds the
//! header, the DEK's scope and day, and the caller's context (a chunk key
//! and fragment offset, an object key, a camera's credentials): a payload
//! moved to another camera, chunk, offset or object does not open.
//!
//! Rotating the KEK ([`rotate`]) re-wraps the DEKs and leaves every sealed
//! payload as it is.

mod rotate;
mod store;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use falcon_core::CameraId;
use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use tokio::sync::{Mutex, OnceCell};
use tracing::{debug, instrument};
use zeroize::Zeroizing;

pub use rotate::{Rotation, rotate};
pub use store::{DekId, DekStore, MemoryDekStore, WrappedDek};

use crate::error::EncryptionError;
use crate::key_vault::{KekId, KeyVault, SecretKey};

/// The only sealed format this build writes and reads.
const FORMAT_V2: u8 = 2;
const DEK_ID_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
/// Format byte, DEK id, nonce.
const HEADER_LEN: usize = 1 + DEK_ID_LEN + NONCE_LEN;
/// How many bytes sealing adds to a payload: its header and its tag.
pub const ENVELOPE_OVERHEAD: usize = HEADER_LEN + TAG_LEN;
const SEAL_DOMAIN: &[u8] = b"falcon-envelope-v2\0";
const WRAP_DOMAIN: &[u8] = b"falcon-dek-wrap-v1\0";
const SYSTEM_SCOPE: &str = "system";

/// Whose data a DEK seals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyScope {
    /// One camera's footage, init segments and credentials.
    Camera(CameraId),
    /// Objects no camera owns.
    System,
}

impl KeyScope {
    /// The scope as stored: the camera id, or `system`.
    #[must_use]
    pub fn as_scope_str(&self) -> String {
        match self {
            Self::Camera(camera) => camera.to_string(),
            Self::System => SYSTEM_SCOPE.to_string(),
        }
    }
}

/// The UTC day `at` falls on: the day whose DEK a seal at `at` uses.
#[must_use]
pub fn utc_day(at: Timestamp) -> Date {
    TimeZone::UTC.to_datetime(at).date()
}

/// The master key, read once.
struct Kek {
    key: SecretKey,
    id: KekId,
}

/// A DEK in the clear, with what it was made for.
struct Dek {
    key: SecretKey,
    scope: String,
    day: Date,
}

/// Seals and opens payloads under per-scope, per-day data keys wrapped by
/// the master key. Cheap to share: hold it in an [`Arc`].
pub struct Envelope {
    vault: Arc<dyn KeyVault>,
    store: Arc<dyn DekStore>,
    kek: OnceCell<Kek>,
    /// Every DEK unwrapped so far, by id. A camera makes one a day, so this
    /// grows by a few kilobytes a year and is never evicted.
    by_id: RwLock<HashMap<DekId, Arc<Dek>>>,
    /// The DEK each scope seals with on each day.
    current: RwLock<HashMap<(String, Date), DekId>>,
    /// Serializes making a DEK, so one process makes one per scope and day.
    minting: Mutex<()>,
}

impl std::fmt::Debug for Envelope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Envelope").finish_non_exhaustive()
    }
}

impl Envelope {
    /// An envelope over the master key `vault` yields and the wrapped DEKs
    /// `store` holds. Reads nothing yet: the master key is read on first use
    /// ([`Self::check_key`] reads it up front).
    #[must_use]
    pub fn new(vault: Arc<dyn KeyVault>, store: Arc<dyn DekStore>) -> Self {
        Self {
            vault,
            store,
            kek: OnceCell::new(),
            by_id: RwLock::default(),
            current: RwLock::default(),
            minting: Mutex::new(()),
        }
    }

    /// Read the master key, if not read yet, and return its id. A failed
    /// read is not cached: the next use reads again.
    ///
    /// # Errors
    ///
    /// The key vault's error.
    pub async fn check_key(&self) -> Result<KekId, EncryptionError> {
        Ok(self.kek().await?.id)
    }

    /// Check every stored DEK is wrapped under the configured master key,
    /// so a replaced key fails at boot rather than at the first old read.
    ///
    /// # Errors
    ///
    /// [`EncryptionError::ForeignKek`] for the first DEK under another
    /// master key, and the vault's or the store's error.
    pub async fn check_store(&self) -> Result<(), EncryptionError> {
        let kek = self.kek().await?;
        match self
            .store
            .list()
            .await?
            .into_iter()
            .find(|dek| dek.kek_id != kek.id)
        {
            Some(dek) => Err(foreign(&dek, kek.id)),
            None => Ok(()),
        }
    }

    /// Seal `plaintext` under today's DEK of `scope`, binding `aad`.
    ///
    /// # Errors
    ///
    /// The vault's or the store's error, or [`EncryptionError::SealFailed`].
    pub async fn seal(
        &self,
        scope: KeyScope,
        plaintext: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>, EncryptionError> {
        self.seal_on(scope, utc_day(Timestamp::now()), plaintext, aad)
            .await
    }

    /// [`Self::seal`] under the DEK of `scope` for `day`.
    ///
    /// # Errors
    ///
    /// As [`Self::seal`].
    #[instrument(skip(self, plaintext, aad), fields(len = plaintext.len()))]
    pub async fn seal_on(
        &self,
        scope: KeyScope,
        day: Date,
        plaintext: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>, EncryptionError> {
        let (id, dek) = self.sealing_dek(scope, day).await?;
        let mut nonce = [0u8; NONCE_LEN];
        rand::fill(&mut nonce);
        let mut out = Vec::with_capacity(ENVELOPE_OVERHEAD + plaintext.len());
        out.push(FORMAT_V2);
        out.extend_from_slice(id.as_bytes());
        out.extend_from_slice(&nonce);
        let bound = sealed_aad(id, &dek.scope, dek.day, aad);
        let ciphertext = cipher(&dek.key)
            .encrypt(
                <&XNonce>::from(&nonce),
                Payload {
                    msg: plaintext,
                    aad: &bound,
                },
            )
            .map_err(|_| EncryptionError::SealFailed)?;
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// Open a payload [`Self::seal`] wrote with the same `aad`.
    ///
    /// # Errors
    ///
    /// [`EncryptionError::PayloadTooShort`] or
    /// [`EncryptionError::UnknownFormat`] for bytes this build did not
    /// seal, [`EncryptionError::UnknownDek`] for a DEK the store lacks,
    /// [`EncryptionError::OpenFailed`] for a payload moved, tampered with
    /// or bound to other `aad`, and the vault's or the store's error.
    #[instrument(skip(self, sealed, aad), fields(len = sealed.len()))]
    pub async fn open(&self, sealed: &[u8], aad: &[u8]) -> Result<Vec<u8>, EncryptionError> {
        if sealed.len() < ENVELOPE_OVERHEAD {
            return Err(EncryptionError::PayloadTooShort {
                got: sealed.len(),
                need: ENVELOPE_OVERHEAD,
            });
        }
        let (&version, rest) = sealed.split_first().ok_or(EncryptionError::OpenFailed)?;
        if version != FORMAT_V2 {
            return Err(EncryptionError::UnknownFormat(version));
        }
        let (id, rest) = rest
            .split_first_chunk::<DEK_ID_LEN>()
            .ok_or(EncryptionError::OpenFailed)?;
        let (nonce, ciphertext) = rest
            .split_first_chunk::<NONCE_LEN>()
            .ok_or(EncryptionError::OpenFailed)?;
        let id = DekId::from_bytes(*id);
        let dek = self.dek_by_id(id).await?;
        let bound = sealed_aad(id, &dek.scope, dek.day, aad);
        cipher(&dek.key)
            .decrypt(
                <&XNonce>::from(nonce),
                Payload {
                    msg: ciphertext,
                    aad: &bound,
                },
            )
            .map_err(|_| EncryptionError::OpenFailed)
    }

    async fn kek(&self) -> Result<&Kek, EncryptionError> {
        self.kek
            .get_or_try_init(|| async {
                let key = self.vault.current_key().await?;
                let id = KekId::of(&key);
                debug!(kek_id = %id, "master key read");
                Ok(Kek { key, id })
            })
            .await
    }

    /// The DEK `scope` seals with on `day`: cached, else stored, else made.
    async fn sealing_dek(
        &self,
        scope: KeyScope,
        day: Date,
    ) -> Result<(DekId, Arc<Dek>), EncryptionError> {
        let slot = (scope.as_scope_str(), day);
        if let Some(found) = self.cached_current(&slot) {
            return Ok(found);
        }
        let _minting = self.minting.lock().await;
        if let Some(found) = self.cached_current(&slot) {
            return Ok(found);
        }
        let kek = self.kek().await?;
        let stored = match self.store.find(&slot.0, day).await? {
            Some(stored) => stored,
            None => {
                let fresh = SecretKey::generate();
                let id = DekId::random();
                let made = WrappedDek {
                    id,
                    scope: slot.0.clone(),
                    day,
                    kek_id: kek.id,
                    wrapped: wrap(&kek.key, kek.id, id, &slot.0, day, &fresh)?,
                };
                // Another process may have made the day's DEK meanwhile:
                // the store keeps the first, and so does everyone.
                let kept = self.store.insert_or_get(&made).await?;
                debug!(dek = %kept.id, scope = %kept.scope, %day, "data key made");
                kept
            }
        };
        let id = stored.id;
        let dek = self.unwrap_into_cache(kek, &stored)?;
        self.current
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(slot, id);
        Ok((id, dek))
    }

    fn cached_current(&self, slot: &(String, Date)) -> Option<(DekId, Arc<Dek>)> {
        let id = *self
            .current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(slot)?;
        self.cached(id).map(|dek| (id, dek))
    }

    fn cached(&self, id: DekId) -> Option<Arc<Dek>> {
        self.by_id
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    /// The DEK `id` names: cached, else unwrapped from the store.
    async fn dek_by_id(&self, id: DekId) -> Result<Arc<Dek>, EncryptionError> {
        if let Some(dek) = self.cached(id) {
            return Ok(dek);
        }
        let stored = self
            .store
            .get(id)
            .await?
            .ok_or_else(|| EncryptionError::UnknownDek(id.to_string()))?;
        let kek = self.kek().await?;
        self.unwrap_into_cache(kek, &stored)
    }

    fn unwrap_into_cache(
        &self,
        kek: &Kek,
        stored: &WrappedDek,
    ) -> Result<Arc<Dek>, EncryptionError> {
        if stored.kek_id != kek.id {
            return Err(foreign(stored, kek.id));
        }
        let dek = Arc::new(Dek {
            key: unwrap(&kek.key, stored)?,
            scope: stored.scope.clone(),
            day: stored.day,
        });
        self.by_id
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(stored.id, dek.clone());
        Ok(dek)
    }
}

fn foreign(stored: &WrappedDek, configured: KekId) -> EncryptionError {
    EncryptionError::ForeignKek {
        dek: stored.id.to_string(),
        wrapped_under: stored.kek_id.to_string(),
        configured: configured.to_string(),
    }
}

/// The cipher under `key`. Built per operation: key setup is a copy, and
/// the cipher zeroizes its copy on drop.
fn cipher(key: &SecretKey) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(<&Key>::from(key.as_bytes()))
}

/// `bytes`, prefixed with their length as a big-endian `u16`, so adjacent
/// fields of associated data cannot be shifted into one another.
fn push_field(out: &mut Vec<u8>, bytes: &[u8]) {
    let len = u16::try_from(bytes.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

/// A sealed payload's associated data: the format and DEK id of its
/// header, the DEK's scope and day, then the caller's context.
fn sealed_aad(id: DekId, scope: &str, day: Date, aad: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(SEAL_DOMAIN.len() + 1 + DEK_ID_LEN + 32 + aad.len());
    out.extend_from_slice(SEAL_DOMAIN);
    out.push(FORMAT_V2);
    out.extend_from_slice(id.as_bytes());
    push_field(&mut out, scope.as_bytes());
    push_field(&mut out, day.to_string().as_bytes());
    out.extend_from_slice(aad);
    out
}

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

/// Seal `dek` under `kek`: `[24-byte nonce | sealed key | 16-byte tag]`.
fn wrap(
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
fn unwrap(kek: &SecretKey, stored: &WrappedDek) -> Result<SecretKey, EncryptionError> {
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
