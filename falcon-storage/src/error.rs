//! Storage error types.

use std::time::Duration;

use falcon_core::ConfigError;

use crate::identity::StoreMismatch;

/// Errors returned by [`crate::Storage`] implementations.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("object not found: {key}")]
    NotFound { key: String },

    #[error("invalid storage key {key:?}: {reason}")]
    InvalidKey { key: String, reason: &'static str },

    #[error("backend {backend} failed: {source}")]
    Backend {
        backend: String,
        #[source]
        source: BackendError,
    },

    #[error("all redundant backends failed for {key}: tried {tried:?}; last error: {last}")]
    AllBackendsFailed {
        key: String,
        tried: Vec<String>,
        last: String,
    },

    #[error("budget exhausted writing {key} after {elapsed:?} (budget {budget:?})")]
    BudgetExhausted {
        key: String,
        budget: Duration,
        elapsed: Duration,
    },

    /// A ranged read asked for bytes past the end of the object: the index
    /// that named the range disagrees with the bytes stored.
    #[error("range {offset}+{len} is outside {key} ({size} bytes)")]
    RangeOutOfBounds {
        key: String,
        offset: u64,
        len: u64,
        size: u64,
    },

    /// The store is not the one the database records in (adr/0061): nothing
    /// is written to it or deleted from it.
    #[error("store {store} is refused: {cause}")]
    StoreRefused { store: String, cause: StoreMismatch },

    /// The store's identity could not be checked yet (adr/0061).
    #[error("store {store} is not verified: {detail}")]
    StoreUnverified { store: String, detail: String },

    /// The database's record of its stores failed.
    #[error("store ledger failed: {0}")]
    Ledger(String),

    /// What the replicas are owed could not be recorded (adr/0063).
    #[error("replication outbox failed: {0}")]
    Outbox(String),

    #[error("encryption error: {0}")]
    Encryption(#[from] EncryptionError),

    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),
}

/// Errors raised by encryption / decryption.
#[derive(Debug, thiserror::Error)]
pub enum EncryptionError {
    #[error("key vault failed: {0}")]
    KeyVault(String),
    #[error("master key has wrong length: expected 32 bytes, got {got}")]
    InvalidKeyLength { got: usize },
    #[error("aead seal failed")]
    SealFailed,
    #[error("aead open failed (authenticated decryption rejected the input)")]
    OpenFailed,
    #[error("sealed payload too short (got {got} bytes, need at least {need})")]
    PayloadTooShort { got: usize, need: usize },
    /// A sealed payload in a format this build does not read, such as
    /// footage or credentials sealed before envelope encryption (adr/0051).
    #[error("sealed payload has unknown format version {0}")]
    UnknownFormat(u8),
    /// A rotation from a master key to itself.
    #[error("the old and new master keys are the same key ({0})")]
    SameKek(String),
    /// The store of wrapped data keys failed.
    #[error("data key store failed: {0}")]
    KeyStore(String),
    /// A sealed payload names a data key the store does not hold.
    #[error("data key {0} is not in the database")]
    UnknownDek(String),
    /// A sealed payload whose data key belongs to another scope than the
    /// reader's: another camera's footage, or the system's objects.
    #[error("data key {dek} seals data of {sealed_for}, not of {expected}")]
    WrongScope {
        dek: String,
        sealed_for: String,
        expected: String,
    },
    /// A data key is wrapped under another master key than the configured
    /// one: the configured key was replaced without `falcon keys rotate`.
    #[error(
        "data key {dek} is wrapped under master key {wrapped_under}, but the configured master key is {configured}; run `falcon keys rotate` with the old key"
    )]
    ForeignKek {
        dek: String,
        wrapped_under: String,
        configured: String,
    },
    /// A database snapshot is sealed under another master key than the
    /// configured one, such as the one before a rotation (adr/0063).
    #[error(
        "snapshot {snapshot} is sealed under master key {sealed_under}, but the configured master key is {configured}"
    )]
    ForeignSnapshot {
        snapshot: String,
        sealed_under: String,
        configured: String,
    },
    /// Camera credentials that authenticated but do not decode: a bug, not
    /// a wrong key.
    #[error("sealed camera credentials decode to a malformed record")]
    MalformedCredentials,
}

/// Errors at the storage backend level (filesystem / S3 / opendal).
#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("opendal error: {0}")]
    OpenDal(#[from] opendal::Error),
    #[error("key vault error: {0}")]
    KeyVault(String),
}

/// A storage-medium condition worth distinguishing operationally: the disk is
/// full (ENOSPC) or the filesystem was remounted read-only (EROFS) — the two
/// degradation modes a failing/full local disk presents. Classified from the
/// error source chain by [`BackendError::media_condition`]; surfaced as the
/// `falcon_storage_media_condition_total` counter and in readiness detail
/// ([storage/interface](../../docs/storage/interface.md)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCondition {
    Full,
    ReadOnly,
}

impl MediaCondition {
    /// Stable label value for metrics and logs.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::ReadOnly => "read_only",
        }
    }
}

impl BackendError {
    /// Classify this error as a [`MediaCondition`], walking the source chain
    /// so `io::Error`s wrapped by opendal are recognized too. Matches both the
    /// typed `io::ErrorKind`s and the raw errnos (ENOSPC = 28, EROFS = 30) as
    /// a belt-and-braces fallback.
    #[must_use]
    pub fn media_condition(&self) -> Option<MediaCondition> {
        let mut current: Option<&(dyn std::error::Error + 'static)> = Some(self);
        while let Some(err) = current {
            if let Some(io) = err.downcast_ref::<std::io::Error>() {
                match io.kind() {
                    std::io::ErrorKind::StorageFull => return Some(MediaCondition::Full),
                    std::io::ErrorKind::ReadOnlyFilesystem => {
                        return Some(MediaCondition::ReadOnly);
                    }
                    _ => {}
                }
                match io.raw_os_error() {
                    Some(28) => return Some(MediaCondition::Full),
                    Some(30) => return Some(MediaCondition::ReadOnly),
                    _ => {}
                }
            }
            current = err.source();
        }
        None
    }
}

impl StorageError {
    /// Classify a backend failure as a [`MediaCondition`]; `None` for
    /// non-backend errors (not-found, key validation, encryption, …).
    #[must_use]
    pub fn media_condition(&self) -> Option<MediaCondition> {
        match self {
            Self::Backend { source, .. } => source.media_condition(),
            _ => None,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn backend_io(raw_os: i32) -> BackendError {
        BackendError::Io(std::io::Error::from_raw_os_error(raw_os))
    }

    #[test]
    fn enospc_classifies_as_full() {
        assert_eq!(backend_io(28).media_condition(), Some(MediaCondition::Full));
    }

    #[test]
    fn erofs_classifies_as_read_only() {
        assert_eq!(
            backend_io(30).media_condition(),
            Some(MediaCondition::ReadOnly)
        );
    }

    #[test]
    fn unrelated_errors_do_not_classify() {
        // EACCES: a permissions problem, not a media condition.
        assert_eq!(backend_io(13).media_condition(), None);
        assert_eq!(
            BackendError::KeyVault("nope".into()).media_condition(),
            None
        );
    }

    #[test]
    fn classification_walks_the_storage_error_wrapper() {
        let err = StorageError::Backend {
            backend: "fs".into(),
            source: backend_io(28),
        };
        assert_eq!(err.media_condition(), Some(MediaCondition::Full));
        assert_eq!(
            StorageError::NotFound { key: "k".into() }.media_condition(),
            None
        );
    }
}
