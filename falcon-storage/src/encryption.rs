//! Envelope encryption (adr/0052).
//!
//! The master key (KEK) wraps data keys (DEKs); DEKs seal data. There is
//! one DEK per [`KeyScope`] (a camera, or the system) and UTC day, made a
//! day ahead ([`Envelope::provision`], and by the scope's first seal of the
//! day before) so a database backup already holds the next day's keys,
//! wrapped under the KEK and kept in a [`DekStore`] (the database's
//! `data_keys`). The KEK is read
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
//! moved to another chunk, offset or object does not open. A reader names
//! the scope it expects, and a payload whose DEK belongs to another camera
//! is refused on that alone.
//!
//! Rotating the KEK ([`rotate`]) re-wraps the DEKs and leaves every sealed
//! payload as it is.

mod backup;
mod deks;
mod format;
mod rotate;
mod store;
#[cfg(test)]
mod tests;
mod wrap;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use chacha20poly1305::XNonce;
use chacha20poly1305::aead::{Aead, Payload};
use falcon_core::CameraId;
use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use tokio::sync::{Mutex, OnceCell};
use tracing::{debug, instrument};

pub use backup::{SnapshotCipher, SnapshotPart};
pub use rotate::{Rotation, rotate};
pub use store::{DekId, DekStore, MemoryDekStore, WrappedDek};
use wrap::{unwrap, wrap};

use crate::error::EncryptionError;
use crate::key_vault::{KekId, KeyVault, SecretKey};

pub use format::ENVELOPE_OVERHEAD;
use format::{DEK_ID_LEN, FORMAT_V2, NONCE_LEN, TAG_LEN, cipher, foreign, push_field, sealed_aad};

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

    /// A key for purpose `info`, derived from the master key: the same for
    /// every process that reads the same master key, and one-way, so it
    /// reveals nothing of it.
    ///
    /// # Errors
    ///
    /// The key vault's error.
    pub async fn derive_key(&self, info: &[u8]) -> Result<SecretKey, EncryptionError> {
        Ok(self.kek().await?.key.derive(info))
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

    /// Open a payload [`Self::seal`] wrote for `scope` with the same `aad`.
    ///
    /// The payload's DEK must belong to `scope`: a payload of another
    /// camera, or of the system, is refused before any decryption, whatever
    /// `aad` the caller binds.
    ///
    /// # Errors
    ///
    /// [`EncryptionError::PayloadTooShort`] or
    /// [`EncryptionError::UnknownFormat`] for bytes this build did not
    /// seal, [`EncryptionError::UnknownDek`] for a DEK the store lacks,
    /// [`EncryptionError::WrongScope`] for a DEK of another scope,
    /// [`EncryptionError::OpenFailed`] for a payload moved, tampered with
    /// or bound to other `aad`, and the vault's or the store's error.
    #[instrument(skip(self, sealed, aad), fields(len = sealed.len()))]
    pub async fn open(
        &self,
        scope: KeyScope,
        sealed: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>, EncryptionError> {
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
        let expected = scope.as_scope_str();
        if dek.scope != expected {
            return Err(EncryptionError::WrongScope {
                dek: id.to_string(),
                sealed_for: dek.scope.clone(),
                expected,
            });
        }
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

    /// Whether `stored` has the form of a sealed payload. A reader without
    /// encryption tells by it an object sealed while there was some. It
    /// authenticates nothing: only [`Self::open`] does.
    #[must_use]
    pub fn is_sealed(stored: &[u8]) -> bool {
        stored.len() >= ENVELOPE_OVERHEAD && stored.first() == Some(&FORMAT_V2)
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
}
