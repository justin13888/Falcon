//! Master-key storage for at-rest encryption.

use std::path::PathBuf;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use falcon_core::KeyVaultConfig;
use zeroize::Zeroize;

use crate::error::EncryptionError;

/// Exactly 32 bytes. Zeroized on drop so a panic / leak won't reveal the key.
#[derive(Clone)]
pub struct SecretKey(pub Box<[u8; 32]>);

impl SecretKey {
    /// Construct from raw bytes; rejects anything other than 32 bytes.
    /// The caller keeps ownership of `bytes` and is responsible for zeroizing
    /// its copy; the intermediate stack buffer used here is zeroized before
    /// returning (docs/storage/encryption.md D6).
    pub fn from_slice(bytes: &[u8]) -> Result<Self, EncryptionError> {
        if bytes.len() != 32 {
            return Err(EncryptionError::InvalidKeyLength { got: bytes.len() });
        }
        let mut buf = [0u8; 32];
        buf.copy_from_slice(bytes);
        let key = Self(Box::new(buf));
        buf.zeroize();
        Ok(key)
    }

    /// Useful inside `seal` / `open` where we need a `&[u8; 32]`.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretKey")
            .field("len", &self.0.len())
            .finish_non_exhaustive()
    }
}

/// Source of the master key used by [`crate::ChaCha20Encryption`].
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait KeyVault: Send + Sync + 'static {
    /// Returns the current master key. May fetch from disk / KMS / env on
    /// each call; callers cache as needed.
    async fn current_key(&self) -> Result<SecretKey, EncryptionError>;
}

/// Read the key (base64) from a process-level environment variable.
#[derive(Debug, Clone)]
pub struct EnvKeyVault {
    var: String,
}

impl EnvKeyVault {
    pub fn new(var: impl Into<String>) -> Self {
        Self { var: var.into() }
    }
}

#[async_trait]
impl KeyVault for EnvKeyVault {
    async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
        let mut raw = std::env::var(&self.var)
            .map_err(|e| EncryptionError::KeyVault(format!("env var {}: {e}", self.var)))?;
        let decoded = B64
            .decode(raw.trim())
            .map_err(|e| EncryptionError::KeyVault(format!("base64 decode: {e}")));
        // Both intermediate copies of the key material — the base64 text and
        // the decoded bytes — are zeroized whether or not construction
        // succeeds (docs/storage/encryption.md D6).
        raw.zeroize();
        let mut bytes = decoded?;
        let key = SecretKey::from_slice(&bytes);
        bytes.zeroize();
        key
    }
}

/// Read the raw key bytes from a file on disk. The file must be exactly
/// 32 bytes; we don't try to base64-decode for files because they're more
/// likely created by `dd if=/dev/urandom bs=32 count=1 of=...`.
#[derive(Debug, Clone)]
pub struct FileKeyVault {
    path: PathBuf,
}

impl FileKeyVault {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

#[async_trait]
impl KeyVault for FileKeyVault {
    async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
        let mut bytes = tokio::fs::read(&self.path)
            .await
            .map_err(|e| EncryptionError::KeyVault(format!("read {}: {e}", self.path.display())))?;
        let key = SecretKey::from_slice(&bytes);
        // Zeroize the file-content copy whether or not it was a valid key
        // (docs/storage/encryption.md D6).
        bytes.zeroize();
        key
    }
}

/// Build a [`KeyVault`] from configuration.
pub fn build(config: &KeyVaultConfig) -> std::sync::Arc<dyn KeyVault> {
    match config {
        KeyVaultConfig::Env { var } => std::sync::Arc::new(EnvKeyVault::new(var.clone())),
        KeyVaultConfig::File { path } => std::sync::Arc::new(FileKeyVault::new(path.clone())),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use figment::Jail;

    use super::*;

    #[test]
    fn rejects_wrong_length_key() {
        assert!(matches!(
            SecretKey::from_slice(&[0u8; 16]).unwrap_err(),
            EncryptionError::InvalidKeyLength { got: 16 }
        ));
    }

    #[test]
    fn env_vault_round_trip() {
        Jail::expect_with(|jail| {
            let key = [42u8; 32];
            let encoded = B64.encode(key);
            jail.set_env("FALCON_TEST_KEY", &encoded);
            // Build a single-threaded runtime inside Jail; reading an env var
            // is synchronous so we can use a current-thread executor.
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let vault = EnvKeyVault::new("FALCON_TEST_KEY");
            let secret = rt.block_on(vault.current_key()).unwrap();
            assert_eq!(secret.as_bytes(), &key);
            Ok(())
        });
    }

    #[tokio::test]
    async fn file_vault_round_trip() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let key = [7u8; 32];
        tokio::fs::write(tmp.path(), key).await.unwrap();
        let vault = FileKeyVault::new(tmp.path());
        assert_eq!(vault.current_key().await.unwrap().as_bytes(), &key);
    }
}
