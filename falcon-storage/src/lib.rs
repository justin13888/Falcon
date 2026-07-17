//! Falcon storage: a backend-agnostic [`Storage`] trait, filesystem and S3
//! (via `opendal`) implementations, redundant fan-out with synchronous
//! fallbacks plus best-effort async replicas, and AEAD segment encryption.

pub mod backend;
pub mod disk;
pub mod encrypted;
pub mod encryption;
pub mod error;
pub mod key_vault;
pub mod redundant;
pub mod storage;

pub use backend::OpendalStorage;
pub use disk::{DiskMonitor, DiskPressure};
pub use encrypted::EncryptedStorage;
pub use encryption::{ChaCha20Encryption, SegmentEncryption};
pub use error::{BackendError, EncryptionError, MediaCondition, StorageError};
pub use key_vault::{EnvKeyVault, FileKeyVault, KeyVault, SecretKey, build as build_key_vault};
pub use redundant::RedundantStorage;
pub use storage::{ContentType, ObjectMetadata, Storage, StorageKey};

#[cfg(any(test, feature = "mocks"))]
pub use encryption::MockSegmentEncryption;
#[cfg(any(test, feature = "mocks"))]
pub use key_vault::MockKeyVault;
#[cfg(any(test, feature = "mocks"))]
pub use storage::MockStorage;
