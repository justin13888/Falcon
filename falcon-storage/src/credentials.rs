//! Camera credentials sealed at rest (adr/0046, adr/0052).
//!
//! A camera's username and password are sealed together into one opaque
//! blob the database stores in `cameras.credentials_sealed`: an envelope
//! payload ([`crate::Envelope`]) under the camera's data key of the day it
//! was written, with the camera id as associated data, so a blob copied onto
//! another camera's row fails to open. Rotating the master key re-wraps the
//! data key and leaves the blob as it is.

use std::sync::Arc;

use falcon_core::{CameraId, CameraPassword};
use zeroize::{Zeroize, Zeroizing};

use crate::encryption::{Envelope, KeyScope};
use crate::error::EncryptionError;
use crate::key_vault::SecretKey;

/// A camera's username and password, as the API takes them and the ingest
/// uses them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraCredentials {
    pub username: String,
    pub password: CameraPassword,
}

/// Seals and opens [`CameraCredentials`] through the envelope.
#[derive(Clone)]
pub struct CredentialSealer {
    envelope: Arc<Envelope>,
}

impl std::fmt::Debug for CredentialSealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialSealer").finish_non_exhaustive()
    }
}

/// The associated data binding a blob to its camera.
fn credentials_aad(camera: CameraId) -> Vec<u8> {
    let mut aad = b"credentials\0".to_vec();
    aad.extend_from_slice(camera.as_uuid().as_bytes());
    aad
}

impl CredentialSealer {
    #[must_use]
    pub fn new(envelope: Arc<Envelope>) -> Self {
        Self { envelope }
    }

    /// Whether the master key can be read now: a write carrying
    /// credentials is refused up front when it cannot.
    ///
    /// # Errors
    ///
    /// The key vault's error.
    pub async fn check_key(&self) -> Result<(), EncryptionError> {
        self.envelope.check_key().await.map(drop)
    }

    /// The master key's subkey for purpose `info`
    /// ([`Envelope::derive_key`]).
    ///
    /// # Errors
    ///
    /// The key vault's error.
    pub async fn derive_key(&self, info: &[u8]) -> Result<SecretKey, EncryptionError> {
        self.envelope.derive_key(info).await
    }

    /// Seal `credentials` for `camera`.
    ///
    /// # Errors
    ///
    /// The key vault's or the data key store's error, or
    /// [`EncryptionError::SealFailed`].
    pub async fn seal(
        &self,
        camera: CameraId,
        credentials: &CameraCredentials,
    ) -> Result<Vec<u8>, EncryptionError> {
        let plaintext = encode(credentials);
        self.envelope
            .seal(
                KeyScope::Camera(camera),
                &plaintext,
                &credentials_aad(camera),
            )
            .await
    }

    /// Open a blob [`Self::seal`] wrote for `camera`.
    ///
    /// # Errors
    ///
    /// [`EncryptionError::PayloadTooShort`] or
    /// [`EncryptionError::UnknownFormat`] for a blob this build did not
    /// write, [`EncryptionError::WrongScope`] for another camera's blob,
    /// [`EncryptionError::OpenFailed`] for a tampered one, and the
    /// envelope's key errors.
    pub async fn open(
        &self,
        camera: CameraId,
        sealed: &[u8],
    ) -> Result<CameraCredentials, EncryptionError> {
        let plaintext = Zeroizing::new(
            self.envelope
                .open(KeyScope::Camera(camera), sealed, &credentials_aad(camera))
                .await?,
        );
        decode(&plaintext)
    }
}

/// `[u32 BE username length | username | password]`, wiped on drop.
fn encode(credentials: &CameraCredentials) -> Zeroizing<Vec<u8>> {
    let user = credentials.username.as_bytes();
    let pass = credentials.password.expose().as_bytes();
    let mut out = Zeroizing::new(Vec::with_capacity(4 + user.len() + pass.len()));
    let len = u32::try_from(user.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(user);
    out.extend_from_slice(pass);
    out
}

fn decode(plaintext: &[u8]) -> Result<CameraCredentials, EncryptionError> {
    let (len, rest) = plaintext
        .split_first_chunk::<4>()
        .ok_or(EncryptionError::MalformedCredentials)?;
    let len = usize::try_from(u32::from_be_bytes(*len))
        .map_err(|_| EncryptionError::MalformedCredentials)?;
    if len > rest.len() {
        return Err(EncryptionError::MalformedCredentials);
    }
    let (user, pass) = rest.split_at(len);
    let username =
        String::from_utf8(user.to_vec()).map_err(|_| EncryptionError::MalformedCredentials)?;
    let mut password =
        String::from_utf8(pass.to_vec()).map_err(|_| EncryptionError::MalformedCredentials)?;
    let credentials = CameraCredentials {
        username,
        password: CameraPassword::new(password.as_str()),
    };
    password.zeroize();
    Ok(credentials)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use assert_matches::assert_matches;
    use async_trait::async_trait;
    use proptest::prelude::*;

    use super::*;
    use crate::encryption::{MemoryDekStore, rotate};
    use crate::key_vault::{KeyVault, SecretKey};

    struct FixedVault([u8; 32]);

    #[async_trait]
    impl KeyVault for FixedVault {
        async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
            SecretKey::from_slice(&self.0)
        }
    }

    struct NoVault;

    #[async_trait]
    impl KeyVault for NoVault {
        async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
            Err(EncryptionError::KeyVault(
                "env var FALCON_MASTER_KEY: unset".into(),
            ))
        }
    }

    fn sealer_over(key: u8, store: &Arc<MemoryDekStore>) -> CredentialSealer {
        CredentialSealer::new(Arc::new(Envelope::new(
            Arc::new(FixedVault([key; 32])),
            store.clone(),
        )))
    }

    fn sealer(key: u8) -> CredentialSealer {
        sealer_over(key, &Arc::new(MemoryDekStore::default()))
    }

    fn creds(username: &str, password: &str) -> CameraCredentials {
        CameraCredentials {
            username: username.into(),
            password: CameraPassword::new(password),
        }
    }

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    proptest! {
        /// Whatever a camera's credentials are, they open back exactly,
        /// and neither half appears in the stored bytes.
        #[test]
        fn sealed_credentials_open_back_and_hide_their_plaintext(
            username in "[a-zA-Z0-9_.@-]{1,24}",
            password in "[ -~]{6,40}",
        ) {
            let s = sealer(7);
            let camera = CameraId::new();
            let c = creds(&username, &password);
            let sealed = block_on(s.seal(camera, &c)).unwrap();
            prop_assert_eq!(sealed[0], 2, "the envelope format");
            let hay = sealed.windows(password.len()).any(|w| w == password.as_bytes());
            prop_assert!(!hay, "the password is visible in the sealed blob");
            prop_assert_eq!(block_on(s.open(camera, &sealed)).unwrap(), c);
        }
    }

    #[tokio::test]
    async fn two_seals_of_the_same_credentials_differ() {
        let s = sealer(1);
        let camera = CameraId::new();
        let a = s.seal(camera, &creds("admin", "pw-123456")).await.unwrap();
        let b = s.seal(camera, &creds("admin", "pw-123456")).await.unwrap();
        assert_ne!(a, b, "a fresh nonce per seal");
    }

    /// A blob copied onto another camera's row must not open there.
    #[tokio::test]
    async fn a_blob_is_bound_to_its_camera() {
        let s = sealer(2);
        let sealed = s
            .seal(CameraId::new(), &creds("admin", "pw-123456"))
            .await
            .unwrap();
        assert_matches!(
            s.open(CameraId::new(), &sealed).await,
            Err(EncryptionError::WrongScope { .. })
        );
    }

    #[tokio::test]
    async fn another_master_key_or_a_flipped_bit_fails_to_open() {
        let store = Arc::new(MemoryDekStore::default());
        let camera = CameraId::new();
        let sealed = sealer_over(3, &store)
            .seal(camera, &creds("admin", "pw-123456"))
            .await
            .unwrap();
        assert_matches!(
            sealer_over(4, &store).open(camera, &sealed).await,
            Err(EncryptionError::ForeignKek { .. })
        );
        let mut tampered = sealed.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert_matches!(
            sealer_over(3, &store).open(camera, &tampered).await,
            Err(EncryptionError::OpenFailed)
        );
    }

    /// Rotating the master key leaves sealed credentials as they are, and
    /// they open under the new key.
    #[tokio::test]
    async fn credentials_survive_a_master_key_rotation() {
        let store = Arc::new(MemoryDekStore::default());
        let camera = CameraId::new();
        let c = creds("admin", "pw-123456");
        let sealed = sealer_over(5, &store).seal(camera, &c).await.unwrap();
        let old = SecretKey::from_slice(&[5; 32]).unwrap();
        let new = SecretKey::from_slice(&[6; 32]).unwrap();
        rotate(store.as_ref(), &old, &new).await.unwrap();
        assert_eq!(
            sealer_over(6, &store).open(camera, &sealed).await.unwrap(),
            c
        );
    }

    #[tokio::test]
    async fn a_pre_envelope_or_a_short_blob_is_refused() {
        let s = sealer(5);
        let camera = CameraId::new();
        let mut sealed = s.seal(camera, &creds("u", "pw-123456")).await.unwrap();
        // The format adr/0046 wrote.
        sealed[0] = 1;
        assert_matches!(
            s.open(camera, &sealed).await,
            Err(EncryptionError::UnknownFormat(1))
        );
        assert_matches!(
            s.open(camera, &[2; 10]).await,
            Err(EncryptionError::PayloadTooShort { .. })
        );
    }

    #[tokio::test]
    async fn without_a_master_key_nothing_is_sealed() {
        let s = CredentialSealer::new(Arc::new(Envelope::new(
            Arc::new(NoVault),
            Arc::new(MemoryDekStore::default()),
        )));
        assert_matches!(s.check_key().await, Err(EncryptionError::KeyVault(_)));
        assert_matches!(
            s.seal(CameraId::new(), &creds("u", "p")).await,
            Err(EncryptionError::KeyVault(_))
        );
        sealer(6).check_key().await.unwrap();
    }

    #[test]
    fn a_malformed_plaintext_is_refused() {
        assert_matches!(decode(&[0, 0]), Err(EncryptionError::MalformedCredentials));
        assert_matches!(
            decode(&[0, 0, 0, 9, b'a']),
            Err(EncryptionError::MalformedCredentials)
        );
        let empty_password = decode(&[0, 0, 0, 1, b'a']).unwrap();
        assert_eq!(empty_password.username, "a");
        assert_eq!(empty_password.password.expose(), "");
    }
}
