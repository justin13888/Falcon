//! Data keys: made, stored wrapped, unwrapped and cached.

use std::sync::{Arc, PoisonError};

use jiff::civil::Date;
use tracing::debug;

use super::format::foreign;
use super::store::{DekId, WrappedDek};
use super::wrap::{unwrap, wrap};
use super::{Dek, Envelope, Kek, KeyScope};
use crate::error::EncryptionError;
use crate::key_vault::SecretKey;

impl Envelope {
    /// Make sure the DEKs `scope` seals with on `day` and on the day after
    /// exist, making whichever does not; returns `day`'s. A database
    /// backup taken after this holds the key for everything `scope` seals
    /// through the end of the next day, so restoring it opens that
    /// footage. The server runs this for every camera ahead of time;
    /// every seal does it too.
    ///
    /// # Errors
    ///
    /// The vault's or the store's error.
    pub async fn provision(&self, scope: KeyScope, day: Date) -> Result<DekId, EncryptionError> {
        Ok(self.sealing_dek(scope, day).await?.0)
    }

    /// The DEK `scope` seals with on `day`: cached, else stored, else made.
    /// The first time this process looks it up, the next day's DEK is
    /// looked up, or made, too.
    pub(super) async fn sealing_dek(
        &self,
        scope: KeyScope,
        day: Date,
    ) -> Result<(DekId, Arc<Dek>), EncryptionError> {
        let slot = (scope.as_scope_str(), day);
        if let Some(found) = self.cached_current(&slot) {
            return Ok(found);
        }
        let _minting = self.minting.lock().await;
        if let Some(found) = self.cached_current(&slot) {
            return Ok(found);
        }
        let kek = self.kek().await?;
        let stored = self.stored_or_made(kek, &slot.0, day).await?;
        // Made ahead, so a backup taken from now on holds the key the next
        // day's footage seals under. It is stored, not remembered as
        // current: that day's first seal comes through here again and
        // makes the day after. The last representable day has none.
        if let Ok(next) = day.tomorrow() {
            self.stored_or_made(kek, &slot.0, next).await?;
        }
        let id = stored.id;
        let dek = self.unwrap_into_cache(kek, &stored)?;
        self.current
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(slot, id);
        Ok((id, dek))
    }

    /// The stored DEK of `scope` for `day`, made and stored when there is
    /// none. The caller holds `minting`.
    async fn stored_or_made(
        &self,
        kek: &Kek,
        scope: &str,
        day: Date,
    ) -> Result<WrappedDek, EncryptionError> {
        if let Some(stored) = self.store.find(scope, day).await? {
            return Ok(stored);
        }
        let fresh = SecretKey::generate();
        let id = DekId::random();
        let made = WrappedDek {
            id,
            scope: scope.to_string(),
            day,
            kek_id: kek.id,
            wrapped: wrap(&kek.key, kek.id, id, scope, day, &fresh)?,
        };
        // Another process may have made the day's DEK meanwhile: the store
        // keeps the first, and so does everyone.
        let kept = self.store.insert_or_get(&made).await?;
        debug!(dek = %kept.id, scope = %kept.scope, %day, "data key made");
        Ok(kept)
    }

    fn cached_current(&self, slot: &(String, Date)) -> Option<(DekId, Arc<Dek>)> {
        let id = *self
            .current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(slot)?;
        self.cached(id).map(|dek| (id, dek))
    }

    fn cached(&self, id: DekId) -> Option<Arc<Dek>> {
        self.by_id
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    /// The DEK `id` names: cached, else unwrapped from the store.
    pub(super) async fn dek_by_id(&self, id: DekId) -> Result<Arc<Dek>, EncryptionError> {
        if let Some(dek) = self.cached(id) {
            return Ok(dek);
        }
        let stored = self
            .store
            .get(id)
            .await?
            .ok_or_else(|| EncryptionError::UnknownDek(id.to_string()))?;
        let kek = self.kek().await?;
        self.unwrap_into_cache(kek, &stored)
    }

    fn unwrap_into_cache(
        &self,
        kek: &Kek,
        stored: &WrappedDek,
    ) -> Result<Arc<Dek>, EncryptionError> {
        if stored.kek_id != kek.id {
            return Err(foreign(stored, kek.id));
        }
        let dek = Arc::new(Dek {
            key: unwrap(&kek.key, stored)?,
            scope: stored.scope.clone(),
            day: stored.day,
        });
        self.by_id
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(stored.id, dek.clone());
        Ok(dek)
    }
}
