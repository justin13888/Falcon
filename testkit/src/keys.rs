//! Master-key fixtures: a vault that always answers one key, and one that
//! never answers, for tests of what is sealed through the envelope.

use std::sync::Arc;

use async_trait::async_trait;
use falcon_storage::{
    CredentialSealer, DekStore, EncryptionError, Envelope, KeyVault, MemoryDekStore, SecretKey,
};

/// A key vault holding one fixed key.
#[derive(Debug, Clone, Copy)]
pub struct FixedKeyVault(pub [u8; 32]);

#[async_trait]
impl KeyVault for FixedKeyVault {
    async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
        SecretKey::from_slice(&self.0)
    }
}

/// A key vault whose key cannot be read, as when its variable is unset.
#[derive(Debug, Clone, Copy)]
pub struct MissingKeyVault;

#[async_trait]
impl KeyVault for MissingKeyVault {
    async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
        Err(EncryptionError::KeyVault("no master key configured".into()))
    }
}

/// An envelope under `key`, or with no readable key at all, keeping its
/// data keys in `store`.
#[must_use]
pub fn envelope_over(key: Option<[u8; 32]>, store: Arc<dyn DekStore>) -> Arc<Envelope> {
    let vault: Arc<dyn KeyVault> = match key {
        Some(key) => Arc::new(FixedKeyVault(key)),
        None => Arc::new(MissingKeyVault),
    };
    Arc::new(Envelope::new(vault, store))
}

/// A credential sealer under `key`, or with no readable key at all, with
/// data keys of its own in memory.
#[must_use]
pub fn credential_sealer(key: Option<[u8; 32]>) -> CredentialSealer {
    CredentialSealer::new(envelope_over(key, Arc::new(MemoryDekStore::default())))
}
