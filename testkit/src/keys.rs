//! Master-key fixtures: a vault that always answers one key, and one that
//! never answers, for tests of what is sealed under the master key.

use std::sync::Arc;

use async_trait::async_trait;
use falcon_storage::{CredentialSealer, EncryptionError, KeyVault, SecretKey};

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

/// A credential sealer under `key`, or with no readable key at all.
#[must_use]
pub fn credential_sealer(key: Option<[u8; 32]>) -> CredentialSealer {
    match key {
        Some(key) => CredentialSealer::new(Arc::new(FixedKeyVault(key))),
        None => CredentialSealer::new(Arc::new(MissingKeyVault)),
    }
}
