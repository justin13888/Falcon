//! The master key (KEK) for at-rest encryption, and where it is read from.
//!
//! The master key only wraps data keys (adr/0051): it never seals footage
//! or credentials itself. [`KekId`] names it without revealing it.

use std::path::PathBuf;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use falcon_core::KeyVaultConfig;
use hkdf::Hkdf;
use sha2::Sha256;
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

    /// A fresh random key, from the operating system's generator.
    #[must_use]
    pub fn generate() -> Self {
        let mut key = Box::new([0u8; 32]);
        rand::fill(key.as_mut());
        Self(key)
    }

    /// The HKDF-SHA-256 subkey of this key for purpose `info`.
    pub(crate) fn derive(&self, info: &[u8]) -> Self {
        let mut key = Box::new([0u8; 32]);
        if Hkdf::<Sha256>::new(None, self.as_bytes())
            .expand(info, key.as_mut())
            .is_err()
        {
            unreachable!("HKDF-SHA-256 expand of 32 bytes is infallible");
        }
        Self(key)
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

/// The id of a master key: the first 8 bytes of HKDF-SHA-256 over the key
/// with a fixed `info`, as 16 lowercase hex characters. A fingerprint, so
/// it needs no configuration and two different keys have different ids;
/// one-way, so it reveals nothing of the key.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct KekId([u8; 8]);

const KEK_ID_INFO: &[u8] = b"falcon-kek-id-v1";

impl KekId {
    /// The id of `kek`.
    #[must_use]
    pub fn of(kek: &SecretKey) -> Self {
        let hk = Hkdf::<Sha256>::new(None, kek.as_bytes());
        let mut id = [0u8; 8];
        if hk.expand(KEK_ID_INFO, &mut id).is_err() {
            unreachable!("HKDF-SHA-256 expand of 8 bytes is infallible");
        }
        Self(id)
    }

    /// The raw 8 bytes, as bound into a wrapped key's associated data.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 8] {
        &self.0
    }
}

impl std::fmt::Display for KekId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl std::fmt::Debug for KekId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "KekId({self})")
    }
}

impl std::str::FromStr for KekId {
    type Err = EncryptionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut id = [0u8; 8];
        hex::decode_to_slice(s, &mut id).map_err(|e| {
            EncryptionError::KeyStore(format!("malformed master key id {s:?}: {e}"))
        })?;
        Ok(Self(id))
    }
}

/// Source of the master key the envelope ([`crate::Envelope`]) wraps data
/// keys under.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait KeyVault: Send + Sync + 'static {
    /// Returns the current master key. May fetch from disk / KMS / env on
    /// each call; [`crate::Envelope`] reads it once and caches it.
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

    #[test]
    fn a_kek_id_is_stable_distinct_and_round_trips_as_hex() {
        let a = SecretKey::from_slice(&[1u8; 32]).unwrap();
        let b = SecretKey::from_slice(&[2u8; 32]).unwrap();
        assert_eq!(KekId::of(&a), KekId::of(&a));
        assert_ne!(KekId::of(&a), KekId::of(&b));
        let text = KekId::of(&a).to_string();
        assert_eq!(text.len(), 16);
        assert_eq!(text.parse::<KekId>().unwrap(), KekId::of(&a));
        assert!("not-hex".parse::<KekId>().is_err());
    }

    #[test]
    fn generated_keys_differ() {
        assert_ne!(
            SecretKey::generate().as_bytes(),
            SecretKey::generate().as_bytes()
        );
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
