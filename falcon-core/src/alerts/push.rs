//! What the API needs of Web Push (adr/0094).

use crate::PortError;
use async_trait::async_trait;

/// The keys a browser reads its messages with, as its subscription gives
/// them, both base64url.
#[derive(Clone, PartialEq, Eq)]
pub struct PushKeys {
    /// The browser's public key.
    pub p256dh: String,
    /// The secret it shares with this server.
    pub auth: String,
}

impl std::fmt::Debug for PushKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushKeys").finish_non_exhaustive()
    }
}

impl PushKeys {
    /// The keys as a channel's `secret` holds them: joined by a full stop,
    /// which base64url has none of.
    #[must_use]
    pub fn to_secret(&self) -> String {
        format!("{}.{}", self.p256dh, self.auth)
    }

    /// The inverse of [`Self::to_secret`].
    #[must_use]
    pub fn from_secret(secret: &str) -> Option<Self> {
        let (p256dh, auth) = secret.split_once('.')?;
        Some(Self {
            p256dh: p256dh.to_owned(),
            auth: auth.to_owned(),
        })
    }
}

/// This installation's side of Web Push.
#[async_trait]
pub trait PushServer: Send + Sync + 'static {
    /// The public key a browser subscribes with, base64url. The same for as
    /// long as the installation lives.
    async fn public_key(&self) -> Result<String, PortError>;
    /// Why a subscription cannot be sent to, in words for the caller, if it
    /// cannot.
    fn refusal(&self, endpoint: &str, keys: &PushKeys) -> Option<String>;
}
