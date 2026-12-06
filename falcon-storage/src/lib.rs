//! Falcon storage: a backend-agnostic [`Storage`] trait, filesystem and S3
//! (via `opendal`) implementations, redundant fan-out with synchronous
//! fallbacks plus best-effort async replicas, AEAD segment encryption, and
//! the [`ChunkStore`] that records footage as minute-long chunks of
//! fragments (adr/0008).

mod backend;
mod chunk;
mod credentials;
mod disk;
mod encrypted;
mod encryption;
mod error;
mod key_vault;
mod redundant;
mod storage;

pub use backend::OpendalStorage;
pub use chunk::{
    ChunkClaim, ChunkStore, FragmentRange, Recovered, RecoverySource, SPOOL_SUBDIR, Spool,
    surviving_prefix,
};
pub use credentials::{CameraCredentials, CredentialSealer};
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
