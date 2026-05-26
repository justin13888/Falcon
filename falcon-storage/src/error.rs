//! Storage error types.

use std::time::Duration;

use falcon_core::ConfigError;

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
