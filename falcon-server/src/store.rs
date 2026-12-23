//! Store identity (adr/0061) over this process's database: the configured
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
/// `storage`. `None` for a memory backend. It knows every location `config`
/// names, so a copy is not taken for a store that moved.
pub(crate) fn identity(
    config: &FalconConfig,
    backend: &StorageBackendConfig,
    role: StoreRole,
    storage: &Arc<dyn Storage>,
    repos: &Repositories,
) -> Result<Option<Arc<StoreIdentity>>, StorageError> {
    let Some(location) = store_location(backend)? else {
        return Ok(None);
    };
    let stores = &config.storage;
    let mut configured = Vec::new();
    for other in std::iter::once(&stores.primary)
        .chain(&stores.fallbacks)
        .chain(&stores.replicas)
    {
        configured.extend(store_location(other)?);
    }
    let ledger = Arc::new(DbStoreLedger::new(repos));
    let identity = StoreIdentity::new(location, role, storage.clone(), ledger);
    Ok(Some(Arc::new(identity.with_configured(configured))))
}
