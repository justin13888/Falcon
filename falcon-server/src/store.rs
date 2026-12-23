//! Store identity (adr/0060) over this process's database: the configured
//! backends, the ledger their markers are checked against, and
//! `falcon store`.

mod command;
mod ledger;
#[cfg(test)]
mod tests;

use std::sync::Arc;

pub(crate) use command::{StoreCommand, run};
use falcon_core::{FalconConfig, StorageBackendConfig};
use falcon_db::Repositories;
use falcon_storage::{
    OpendalStorage, Storage, StorageError, StoreIdentity, StoreRole, store_location,
};
use ledger::DbStoreLedger;

/// The backend `backend` configures, unguarded.
pub(crate) fn backend(
    config: &FalconConfig,
    backend: &StorageBackendConfig,
) -> Result<Arc<dyn Storage>, StorageError> {
    let secrets = |name: &str| std::env::var(name).ok();
    let storage = OpendalStorage::from_config(backend, &secrets, config.storage.fsync_on_write)?;
    Ok(Arc::new(storage))
}

/// The identity of the store `backend` configures, reached through
/// `storage`. `None` for a memory backend.
pub(crate) fn identity(
    backend: &StorageBackendConfig,
    role: StoreRole,
    storage: &Arc<dyn Storage>,
    repos: &Repositories,
) -> Result<Option<Arc<StoreIdentity>>, StorageError> {
    Ok(store_location(backend)?.map(|location| {
        Arc::new(StoreIdentity::new(
            location,
            role,
            storage.clone(),
            Arc::new(DbStoreLedger::new(repos)),
        ))
    }))
}
