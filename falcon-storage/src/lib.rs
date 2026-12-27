//! Falcon storage: a backend-agnostic [`Storage`] trait, filesystem and S3
//! (via `opendal`) implementations, redundant writes with synchronous
//! fallbacks and an outbox for off-site replicas, envelope encryption under
//! per-camera, per-day data keys (adr/0052), and
//! the [`ChunkStore`] that records footage as minute-long chunks of
//! fragments (adr/0036). A [`StoreIdentity`] proves each persistent backend
//! is the database's own before it is written to (adr/0061).

/// Where database snapshots live in a store (adr/0063), beside the footage
/// under `cameras/`.
pub const SNAPSHOT_PREFIX: &str = "database/";

mod backend;
mod chunk;
mod credentials;
mod disk;
mod encrypted;
mod encryption;
mod error;
mod identity;
mod key_vault;
mod redundant;
mod storage;

pub use backend::OpendalStorage;
pub use chunk::{
    ChunkClaim, ChunkStore, FragmentRange, RecordingClaim, Recovered, RecoverySource, SPOOL_SUBDIR,
    Spool, surviving_prefix,
};
pub use credentials::{CameraCredentials, CredentialSealer};
pub use disk::{DiskMonitor, DiskPressure, DiskSpace, DiskUsage};
pub use encrypted::EncryptedStorage;
pub use encryption::{
    DekId, DekStore, ENVELOPE_OVERHEAD, Envelope, KeyScope, MemoryDekStore, Rotation,
    SnapshotCipher, SnapshotPart, WrappedDek, rotate, utc_day,
};
pub use error::{BackendError, EncryptionError, MediaCondition, StorageError};
pub use identity::{
    CLAIM_LEASE, GuardedStorage, MemoryStoreLedger, StoreFinding, StoreIdentities, StoreIdentity,
    StoreLedger, StoreMismatch, StoreOpen, StoreRecord, StoreRole, StoreStatus, store_location,
};
pub use key_vault::{
    EnvKeyVault, FileKeyVault, KekId, KeyVault, SecretKey, build as build_key_vault,
};
pub use redundant::{RedundantStorage, ReplicaOutbox};
pub use storage::{ContentType, ObjectMetadata, Storage, StorageKey};

#[cfg(any(test, feature = "mocks"))]
pub use key_vault::MockKeyVault;
#[cfg(any(test, feature = "mocks"))]
pub use storage::MockStorage;
