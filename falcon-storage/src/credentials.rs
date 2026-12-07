//! Camera credentials sealed at rest (adr/0046).
//!
//! A camera's username and password are sealed together into one opaque
//! blob the database stores in `cameras.credentials_sealed`:
//!
//! `[ 1 byte format version | 24 bytes nonce | ciphertext + 16-byte tag ]`
//!
//! The key is HKDF-SHA-256 over the master key, salted with the nonce and
//! bound to the camera by `info`; the camera id is also the AEAD's
//! associated data, so a blob copied onto another camera's row fails to
//! open. The version byte lets a later key-ID'd envelope re-wrap these.

use std::sync::Arc;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use falcon_core::{CameraId, CameraPassword};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::{Zeroize, Zeroizing};

use crate::error::EncryptionError;
use crate::key_vault::KeyVault;

/// The only format this build writes and reads.
const FORMAT_V1: u8 = 1;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const HKDF_INFO_V1: &[u8] = b"falcon-camera-credentials-v1";

/// A camera's username and password, as the API takes them and the ingest
/// uses them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraCredentials {
    pub username: String,
    pub password: CameraPassword,
}

/// Seals and opens [`CameraCredentials`] under the master key.
#[derive(Clone)]
pub struct CredentialSealer {
    vault: Arc<dyn KeyVault>,
}

impl std::fmt::Debug for CredentialSealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialSealer").finish_non_exhaustive()
    }
}

impl CredentialSealer {
    #[must_use]
    pub fn new(vault: Arc<dyn KeyVault>) -> Self {
        Self { vault }
    }

    /// Whether the master key can be read now: a write carrying
    /// credentials is refused up front when it cannot.
    ///
    /// # Errors
    ///
    /// The key vault's error.
    pub async fn check_key(&self) -> Result<(), EncryptionError> {
        self.vault.current_key().await.map(drop)
    }

    /// Seal `credentials` for `camera`.
    ///
    /// # Errors
    ///
    /// The key vault's error, or [`EncryptionError::SealFailed`].
    pub async fn seal(
        &self,
        camera: CameraId,
        credentials: &CameraCredentials,
    ) -> Result<Vec<u8>, EncryptionError> {
        let master = self.vault.current_key().await?;
        let mut nonce = [0u8; NONCE_LEN];
        rand::fill(&mut nonce);
        let key = derive_key(master.as_bytes(), &nonce, camera);
        let cipher = XChaCha20Poly1305::new(<&Key>::from(&*key));
        let plaintext = encode(credentials);
        let aad = camera.as_uuid().into_bytes();
        let ciphertext = cipher
            .encrypt(
                <&XNonce>::from(&nonce),
                Payload {
                    msg: &plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| EncryptionError::SealFailed)?;
        let mut out = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
        out.push(FORMAT_V1);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// Open a blob [`Self::seal`] wrote for `camera`.
    ///
    /// # Errors
    ///
    /// [`EncryptionError::PayloadTooShort`] or
    /// [`EncryptionError::UnknownCredentialFormat`] for a blob this build
    /// did not write, [`EncryptionError::OpenFailed`] for a wrong key, a
    /// wrong camera or a tampered blob, and the key vault's error.
    pub async fn open(
        &self,
        camera: CameraId,
        sealed: &[u8],
    ) -> Result<CameraCredentials, EncryptionError> {
        let need = 1 + NONCE_LEN + TAG_LEN;
        if sealed.len() < need {
            return Err(EncryptionError::PayloadTooShort {
                got: sealed.len(),
                need,
            });
        }
        let (version, rest) = sealed.split_at(1);
        if version != [FORMAT_V1] {
            return Err(EncryptionError::UnknownCredentialFormat(
                version.first().copied().unwrap_or_default(),
            ));
        }
        let (nonce, ciphertext) = rest.split_at(NONCE_LEN);
        let nonce: [u8; NONCE_LEN] = nonce.try_into().map_err(|_| EncryptionError::OpenFailed)?;
        let master = self.vault.current_key().await?;
        let key = derive_key(master.as_bytes(), &nonce, camera);
        let cipher = XChaCha20Poly1305::new(<&Key>::from(&*key));
        let aad = camera.as_uuid().into_bytes();
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(
                    <&XNonce>::from(&nonce),
                    Payload {
                        msg: ciphertext,
                        aad: &aad,
                    },
                )
                .map_err(|_| EncryptionError::OpenFailed)?,
        );
        decode(&plaintext)
    }
}

/// The per-blob key: HKDF-SHA-256 over the master key, salted with the
/// blob's nonce, with the camera id in `info`.
fn derive_key(master: &[u8; 32], nonce: &[u8; NONCE_LEN], camera: CameraId) -> Zeroizing<[u8; 32]> {
    let hk = Hkdf::<Sha256>::new(Some(nonce), master);
    let mut info = Vec::with_capacity(HKDF_INFO_V1.len() + 16);
    info.extend_from_slice(HKDF_INFO_V1);
    info.extend_from_slice(camera.as_uuid().as_bytes());
    let mut key = Zeroizing::new([0u8; 32]);
    if hk.expand(&info, key.as_mut()).is_err() {
        unreachable!("HKDF-SHA-256 expand of 32 bytes is infallible");
    }
    key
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
    use crate::key_vault::SecretKey;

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

    fn sealer(key: u8) -> CredentialSealer {
        CredentialSealer::new(Arc::new(FixedVault([key; 32])))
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
            prop_assert_eq!(sealed[0], FORMAT_V1);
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
            Err(EncryptionError::OpenFailed)
        );
    }

    #[tokio::test]
    async fn another_master_key_or_a_flipped_bit_fails_to_open() {
        let camera = CameraId::new();
        let sealed = sealer(3)
            .seal(camera, &creds("admin", "pw-123456"))
            .await
            .unwrap();
        assert_matches!(
            sealer(4).open(camera, &sealed).await,
            Err(EncryptionError::OpenFailed)
        );
        let mut tampered = sealed.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert_matches!(
            sealer(3).open(camera, &tampered).await,
            Err(EncryptionError::OpenFailed)
        );
    }

    #[tokio::test]
    async fn an_unknown_version_or_a_short_blob_is_refused() {
        let s = sealer(5);
        let camera = CameraId::new();
        let mut sealed = s.seal(camera, &creds("u", "pw-123456")).await.unwrap();
        sealed[0] = 2;
        assert_matches!(
            s.open(camera, &sealed).await,
            Err(EncryptionError::UnknownCredentialFormat(2))
        );
        assert_matches!(
            s.open(camera, &[FORMAT_V1; 10]).await,
            Err(EncryptionError::PayloadTooShort { .. })
        );
    }

    #[tokio::test]
    async fn without_a_master_key_nothing_is_sealed() {
        let s = CredentialSealer::new(Arc::new(NoVault));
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
