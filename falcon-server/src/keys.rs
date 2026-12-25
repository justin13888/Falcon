//! Envelope keys (adr/0052): the database as the store of wrapped data
//! keys, the envelope every sealer of one process shares, the task that
//! makes each day's keys a day ahead, and `falcon keys rotate`.

mod provision;
mod rotate;

use std::sync::Arc;

use async_trait::async_trait;
use falcon_core::FalconConfig;
use falcon_db::{DataKey, DataKeyRepo, DbError, Repositories};
use falcon_storage::{
    DekId, DekStore, EncryptionError, Envelope, KekId, WrappedDek, build_key_vault,
};
use jiff::Timestamp;
use jiff::civil::Date;
pub(crate) use provision::spawn_provisioner;
pub(crate) use rotate::{KeysCommand, run};

/// The envelope over the configured master key and the database's data
/// keys. Reads no key until first used.
pub(crate) fn envelope(config: &FalconConfig, repos: &Repositories) -> Arc<Envelope> {
    Arc::new(Envelope::new(
        build_key_vault(&config.storage.encryption.key_vault),
        Arc::new(DbDekStore(repos.data_keys.clone())),
    ))
}

/// The `data_keys` table as the envelope's [`DekStore`].
#[derive(Clone)]
pub(crate) struct DbDekStore(pub(crate) Arc<dyn DataKeyRepo>);

impl std::fmt::Debug for DbDekStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbDekStore").finish_non_exhaustive()
    }
}

fn store_error(e: DbError) -> EncryptionError {
    EncryptionError::KeyStore(e.to_string())
}

fn to_row(dek: &WrappedDek) -> DataKey {
    DataKey {
        id: dek.id.to_string(),
        scope: dek.scope.clone(),
        day: dek.day.to_string(),
        kek_id: dek.kek_id.to_string(),
        wrapped: dek.wrapped.clone(),
        created_at: Timestamp::now(),
    }
}

fn from_row(row: DataKey) -> Result<WrappedDek, EncryptionError> {
    Ok(WrappedDek {
        id: row.id.parse()?,
        day: row.day.parse::<Date>().map_err(|e| {
            EncryptionError::KeyStore(format!("data key {} has day {:?}: {e}", row.id, row.day))
        })?,
        kek_id: row.kek_id.parse()?,
        scope: row.scope,
        wrapped: row.wrapped,
    })
}

#[async_trait]
impl DekStore for DbDekStore {
    async fn get(&self, id: DekId) -> Result<Option<WrappedDek>, EncryptionError> {
        self.0
            .get(&id.to_string())
            .await
            .map_err(store_error)?
            .map(from_row)
            .transpose()
    }

    async fn find(&self, scope: &str, day: Date) -> Result<Option<WrappedDek>, EncryptionError> {
        self.0
            .find(scope, &day.to_string())
            .await
            .map_err(store_error)?
            .map(from_row)
            .transpose()
    }

    async fn insert_or_get(&self, dek: &WrappedDek) -> Result<WrappedDek, EncryptionError> {
        from_row(
            self.0
                .insert_or_get(&to_row(dek))
                .await
                .map_err(store_error)?,
        )
    }

    async fn list(&self) -> Result<Vec<WrappedDek>, EncryptionError> {
        self.0
            .list()
            .await
            .map_err(store_error)?
            .into_iter()
            .map(from_row)
            .collect()
    }

    async fn rewrap(
        &self,
        id: DekId,
        from: KekId,
        to: KekId,
        wrapped: &[u8],
    ) -> Result<bool, EncryptionError> {
        self.0
            .rewrap(&id.to_string(), &from.to_string(), &to.to_string(), wrapped)
            .await
            .map_err(store_error)
    }
}

#[cfg(test)]
mod tests;
