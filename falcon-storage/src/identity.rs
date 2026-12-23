//! Store identity (adr/0060): proof that a storage backend is the one this
//! database records in, before anything is written to it or deleted from it.
//!
//! Each persistent backend (a filesystem root, an S3 bucket and prefix)
//! holds a small **marker** object naming the store, the database it belongs
//! to and its last completed **open**. The database records the same through
//! a [`StoreLedger`]. A [`StoreIdentity`] compares the two: a swapped,
//! unmounted or wiped store, another installation's store, and a store or a
//! database restored from an older backup all disagree, and
//! [`GuardedStorage`] then refuses every write and delete.
//!
//! An open advances both sides in three steps, each safe to stop after: the
//! marker names the open as pending, the database records it as complete,
//! the marker records it as complete. A claim in the ledger lets one process
//! do so at a time. So the database's last open is always the marker's last
//! or pending one, unless one of the two went back in time.

mod guard;
mod ledger;
mod marker;
mod store;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use falcon_core::StorageBackendConfig;
use futures::future::join_all;
use uuid::Uuid;

pub use guard::GuardedStorage;
pub use ledger::{CLAIM_LEASE, MemoryStoreLedger, StoreLedger, StoreOpen, StoreRecord};
pub use store::{StoreFinding, StoreIdentity, StoreStatus};

use crate::error::StorageError;

/// The prefix footage lives under in every store.
const FOOTAGE_PREFIX: &str = "cameras/";

/// Why a store is not the one the database records in.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreMismatch {
    #[error("its marker is missing: the store is unmounted, wiped or replaced")]
    Missing,
    #[error("its marker cannot be read: {0}")]
    Unreadable(String),
    #[error("it belongs to another database ({0})")]
    ForeignDatabase(Uuid),
    #[error("this database has no record of store {0}: the database was restored from a backup")]
    UnknownStore(Uuid),
    #[error("it is store {found}, but store {expected} is recorded here: stores were swapped")]
    Swapped { expected: Uuid, found: Uuid },
    #[error("it is a copy of the store at {0}, which is still configured")]
    Copied(String),
    #[error(
        "the database is older than the store (open {database} against {store}): \
         the database was restored from a backup"
    )]
    DatabaseOlder { database: u64, store: u64 },
    #[error(
        "the store is older than the database (open {store} against {database}): \
         the store was restored from a backup"
    )]
    StoreOlder { database: u64, store: u64 },
    #[error("another copy of this database also opened it (open {0})")]
    Diverged(u64),
    #[error("it has no marker and holds footage this database does not know")]
    UnknownFootage,
    #[error("it holds footage; `falcon store adopt` keeps a store's footage")]
    HoldsFootage,
}

/// What a backend is used for, which decides which operations depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreRole {
    Primary,
    Fallback,
    Replica,
}

/// Every persistent store of one process. Empty by default, which verifies
/// trivially: memory backends have no identity to lose.
#[derive(Debug, Clone, Default)]
pub struct StoreIdentities(Arc<[Arc<StoreIdentity>]>);

impl StoreIdentities {
    #[must_use]
    pub fn new(stores: Vec<Arc<StoreIdentity>>) -> Self {
        Self(stores.into())
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<StoreIdentity>> {
        self.0.iter()
    }

    /// Check every store. Outcomes are read back with
    /// [`StoreIdentity::status`]. The primary goes first: when it and a
    /// replica are both copies of a store at neither's location, the first
    /// one checked is followed and the other refused.
    pub async fn check_all(&self) {
        let (primary, others): (Vec<_>, Vec<_>) = self
            .0
            .iter()
            .partition(|store| store.role() == StoreRole::Primary);
        for stores in [primary, others] {
            join_all(stores.into_iter().map(|store| store.check())).await;
        }
    }

    /// Check the primary store before deleting footage by what the database
    /// says. A fallback or replica that disagrees refuses its own deletes
    /// and does not stop the primary from freeing space.
    ///
    /// # Errors
    ///
    /// When the primary store is refused or cannot be checked.
    pub async fn verify_for_deletes(&self) -> Result<(), StorageError> {
        self.verify(|role| role == StoreRole::Primary).await
    }

    /// Check every store footage is read from, before concluding from an
    /// absent object that footage is lost.
    ///
    /// # Errors
    ///
    /// When the primary or a fallback is refused or cannot be checked.
    pub async fn verify_for_recovery(&self) -> Result<(), StorageError> {
        self.verify(|role| role != StoreRole::Replica).await
    }

    async fn verify(&self, wanted: impl Fn(StoreRole) -> bool) -> Result<(), StorageError> {
        let checks = self
            .0
            .iter()
            .filter(|store| wanted(store.role()))
            .map(|store| store.check());
        join_all(checks).await.into_iter().collect()
    }
}

/// The name a store is recorded under: where its configuration points.
/// `None` for a memory backend, which has no identity.
///
/// # Errors
///
/// When a relative filesystem root cannot be made absolute.
pub fn store_location(config: &StorageBackendConfig) -> Result<Option<String>, StorageError> {
    Ok(match config {
        StorageBackendConfig::Memory => None,
        StorageBackendConfig::Filesystem { root } => {
            let root = std::path::absolute(root).map_err(|e| StorageError::Backend {
                backend: "fs".into(),
                source: e.into(),
            })?;
            // Components drop a trailing slash, so `/a` and `/a/` agree.
            let root: std::path::PathBuf = root.components().collect();
            Some(format!("fs:{}", root.display()))
        }
        StorageBackendConfig::S3 {
            bucket,
            region,
            prefix,
            endpoint,
            ..
        } => {
            // The host alone: an endpoint URL may carry credentials.
            let host = match endpoint {
                Some(url) => match (url.host_str().unwrap_or_default(), url.port()) {
                    (host, Some(port)) => format!("{host}:{port}"),
                    (host, None) => host.to_string(),
                },
                None => region.clone(),
            };
            let location = format!("s3:{host}/{bucket}/{}", prefix.trim_matches('/'));
            Some(location.trim_end_matches('/').to_string())
        }
    })
}
