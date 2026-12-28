//! This installation's Web Push key (adr/0094): made the first time it is
//! needed, sealed under the master key's data keys and kept in the
//! database, whether or not footage is encrypted.

use std::sync::Arc;

use async_trait::async_trait;
use falcon_alerts::{ServerKey, ServerKeySource, Subscription};
use falcon_core::{PortError, PushKeys, PushServer};
use falcon_db::IdentityRepo;
use falcon_storage::{Envelope, KeyScope};
use tokio::sync::OnceCell;
use zeroize::Zeroizing;

/// What the sealed key is bound to, so no other sealed blob passes for it.
const BINDING: &[u8] = b"push-identity\0";

/// The key, read or made once.
pub(crate) struct PushIdentity {
    rows: Arc<dyn IdentityRepo>,
    envelope: Arc<Envelope>,
    key: OnceCell<Arc<ServerKey>>,
}

impl std::fmt::Debug for PushIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushIdentity").finish_non_exhaustive()
    }
}

impl PushIdentity {
    pub(crate) fn new(rows: Arc<dyn IdentityRepo>, envelope: Arc<Envelope>) -> Self {
        Self {
            rows,
            envelope,
            key: OnceCell::new(),
        }
    }

    async fn load(&self) -> Result<Arc<ServerKey>, PortError> {
        let make = || ServerKey::generate().map_err(PortError::new);
        let key = sealed_key(&*self.rows, &self.envelope, BINDING, make).await?;
        ServerKey::from_pkcs8(&key)
            .map(Arc::new)
            .map_err(PortError::new)
    }
}

/// The key in `rows`, opened: one that `make` makes when there is none yet.
pub(crate) async fn sealed_key(
    rows: &dyn IdentityRepo,
    envelope: &Envelope,
    binding: &[u8],
    make: impl FnOnce() -> Result<Vec<u8>, PortError>,
) -> Result<Zeroizing<Vec<u8>>, PortError> {
    let stored = match rows.get().await.map_err(PortError::new)? {
        Some(stored) => stored,
        None => {
            let made = Zeroizing::new(make()?);
            let sealed = envelope
                .seal(KeyScope::System, &made, binding)
                .await
                .map_err(PortError::new)?;
            // Another server may have made one meanwhile: what the database
            // holds is the key.
            rows.put_if_absent(&sealed).await.map_err(PortError::new)?;
            let stored = rows.get().await.map_err(PortError::new)?;
            stored.unwrap_or(sealed)
        }
    };
    envelope
        .open(KeyScope::System, &stored, binding)
        .await
        .map(Zeroizing::new)
        .map_err(PortError::new)
}

#[async_trait]
impl ServerKeySource for PushIdentity {
    async fn server_key(&self) -> Result<Arc<ServerKey>, PortError> {
        self.key.get_or_try_init(|| self.load()).await.cloned()
    }
}

#[async_trait]
impl PushServer for PushIdentity {
    async fn public_key(&self) -> Result<String, PortError> {
        Ok(self.server_key().await?.public())
    }

    fn refusal(&self, endpoint: &str, keys: &PushKeys) -> Option<String> {
        let subscription = Subscription {
            endpoint: endpoint.to_owned(),
            p256dh: keys.p256dh.clone(),
            auth: keys.auth.clone(),
        };
        subscription.check().err().map(|e| e.to_string())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_db::{Pool, Repositories};
    use falcon_storage::MemoryDekStore;

    use super::*;

    #[tokio::test]
    async fn every_server_and_every_restart_has_the_same_key() {
        let repos = Repositories::from_pool(Pool::connect_in_memory_for_tests().await.unwrap());
        let deks = Arc::new(MemoryDekStore::default());
        let server = || {
            PushIdentity::new(
                repos.push_identity.clone(),
                testkit::envelope_over(Some([7; 32]), deks.clone()),
            )
        };
        let (a, b) = (server(), server());
        let (first, second) = tokio::join!(a.public_key(), b.public_key());
        let first = first.unwrap();
        assert_eq!(first, second.unwrap());
        assert_eq!(first, server().public_key().await.unwrap());

        // The database alone does not give it away.
        let sealed = repos.push_identity.get().await.unwrap().unwrap();
        assert!(ServerKey::from_pkcs8(&sealed).is_err());
        let thief = PushIdentity::new(
            repos.push_identity.clone(),
            testkit::envelope_over(Some([8; 32]), Arc::new(MemoryDekStore::default())),
        );
        assert!(thief.public_key().await.is_err());
    }
}
