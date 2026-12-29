//! `[auth]`: sessions, tokens and the OIDC provider.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;
use validator::Validate;

use super::humantime_serde_compat;

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct AuthConfig {
    /// Master switch. When `false` (and `dev-noauth` feature is compiled in),
    /// every presented credential is the synthetic admin. A build without
    /// the feature refuses to start.
    pub enabled: bool,
    /// How long a login session lives from sign-in; it is not extended by
    /// use (adr/0103). Default 30 days.
    #[serde(with = "humantime_serde_compat")]
    pub session_ttl: Duration,
    /// Failed sign-ins within `login_window` that lock a username or a
    /// client address out until the window passes. Default 5.
    #[validate(range(min = 1))]
    pub login_max_failures: u32,
    /// The window failed sign-ins are counted over. Default 15 minutes.
    #[serde(with = "humantime_serde_compat")]
    pub login_window: Duration,
    /// Whether accounts with a password may sign in, and first-run setup is
    /// open. `false` leaves the issuer as the only way in: the sessions and
    /// API tokens of accounts that did not come from it stop working too.
    /// Default `true`.
    pub local_accounts: bool,
    /// OIDC issuer URL (the one used in the `iss` claim and for discovery).
    /// OIDC is optional: unset, only local accounts sign in.
    pub issuer: Option<Url>,
    /// The client Falcon signs in as at `issuer`, with `client_key` or
    /// `client_secret`. Unset, nobody signs in through the issuer, and its
    /// tokens for `audience` are still accepted.
    pub client_id: Option<String>,
    /// The client's Ed25519 private key, PKCS#8 as PEM or as the base64 a
    /// PEM holds. With it Falcon signs in as FAPI 2.0 asks.
    pub client_key: Option<SecretSource>,
    /// The client's secret, for an issuer that takes no key.
    pub client_secret: Option<SecretSource>,
    /// How long a session lives that was signed in through the issuer. The
    /// role is read at sign-in, so this bounds how long somebody removed at
    /// the issuer keeps access. Default 24 hours.
    #[serde(with = "humantime_serde_compat")]
    pub oidc_session_ttl: Duration,
    /// The `aud` claim of the issuer's tokens that the API accepts as
    /// bearer tokens. Default: `client_id`.
    pub audience: Option<String>,
    /// The token claim whose values name the Falcon role an OIDC account
    /// holds (`viewer`, `operator` or `admin`; the highest wins). When the
    /// claim names none, the account keeps the role it has. Default
    /// `"roles"`.
    pub roles_claim: String,
    /// How long to cache the JWKS document before refetching.
    #[serde(with = "humantime_serde_compat")]
    pub jwks_cache_ttl: Duration,
    /// Maximum allowed clock skew when validating `iat`/`exp` claims.
    #[serde(with = "humantime_serde_compat")]
    pub clock_skew: Duration,
    /// No longer used, since the server signs in and not the browser
    /// (adr/0103). Accepted with a warning, and to be removed.
    #[serde(skip_serializing)]
    pub browser_client_id: Option<String>,
}

/// Where a client credential is read from, once, at startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum SecretSource {
    /// This environment variable. Its name must not start with `FALCON_`,
    /// which is for config keys.
    Env { var: String },
    /// This file.
    File { path: PathBuf },
}

impl SecretSource {
    /// Read the secret, without the whitespace around it.
    ///
    /// # Errors
    ///
    /// A sentence naming the source, when it is missing or empty.
    pub fn read(&self) -> Result<String, String> {
        let (found, name) = match self {
            Self::Env { var } => (
                std::env::var(var).map_err(|e| e.to_string()),
                format!("the environment variable {var}"),
            ),
            Self::File { path } => (
                std::fs::read_to_string(path).map_err(|e| e.to_string()),
                format!("the file {}", path.display()),
            ),
        };
        match found.map(|secret| secret.trim().to_owned()) {
            Ok(secret) if secret.is_empty() => Err(format!("{name} is empty")),
            Ok(secret) => Ok(secret),
            Err(e) => Err(format!("{name}: {e}")),
        }
    }
}

impl AuthConfig {
    /// Whether an OIDC issuer is configured.
    #[must_use]
    pub fn oidc_enabled(&self) -> bool {
        self.issuer.is_some()
    }

    /// Whether people can sign in through the issuer.
    #[must_use]
    pub fn oidc_sign_in(&self) -> bool {
        self.enabled && self.issuer.is_some() && self.client_id.is_some()
    }

    /// The `aud` of the issuer's bearer tokens.
    #[must_use]
    pub fn token_audience(&self) -> Option<&str> {
        self.audience.as_deref().or(self.client_id.as_deref())
    }

    /// The load-time auth rules; `Some(message)` names the first broken one.
    /// Half an OIDC configuration is a typo rather than a choice.
    #[must_use]
    pub fn load_time_violation(&self) -> Option<&'static str> {
        let credentials =
            usize::from(self.client_key.is_some()) + usize::from(self.client_secret.is_some());
        if self.issuer.is_none()
            && (self.audience.is_some() || self.client_id.is_some() || credentials > 0)
        {
            return Some(
                "auth.audience, auth.client_id, auth.client_key and auth.client_secret are for \
                 OIDC: set auth.issuer too, or none of them for local accounts only",
            );
        }
        if self.issuer.is_some() && self.token_audience().is_none() {
            return Some(
                "auth.issuer needs auth.client_id, to sign people in there, or auth.audience, to \
                 accept its tokens only",
            );
        }
        if credentials != usize::from(self.client_id.is_some()) {
            return Some(
                "auth.client_id needs a credential: set auth.client_key or auth.client_secret, \
                 one of them, and neither without auth.client_id",
            );
        }
        if !self.local_accounts && self.client_id.is_none() {
            return Some(
                "auth.local_accounts = false leaves the issuer as the only way in: set \
                 auth.issuer and auth.client_id",
            );
        }
        if self.session_ttl.is_zero()
            || self.oidc_session_ttl.is_zero()
            || self.login_window.is_zero()
        {
            return Some(
                "auth.session_ttl, auth.oidc_session_ttl and auth.login_window must be non-zero \
                 durations",
            );
        }
        None
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            session_ttl: Duration::from_secs(30 * 24 * 60 * 60),
            login_max_failures: 5,
            login_window: Duration::from_secs(15 * 60),
            local_accounts: true,
            issuer: None,
            client_id: None,
            client_key: None,
            client_secret: None,
            oidc_session_ttl: Duration::from_secs(24 * 60 * 60),
            audience: None,
            roles_claim: "roles".to_string(),
            jwks_cache_ttl: Duration::from_secs(600),
            clock_skew: Duration::from_secs(30),
            browser_client_id: None,
        }
    }
}
