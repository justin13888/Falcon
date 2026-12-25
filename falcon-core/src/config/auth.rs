//! `[auth]`: sessions, tokens and the OIDC provider.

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
    /// use (adr/0039). Default 30 days.
    #[serde(with = "humantime_serde_compat")]
    pub session_ttl: Duration,
    /// Failed sign-ins within `login_window` that lock a username or a
    /// client address out until the window passes. Default 5.
    #[validate(range(min = 1))]
    pub login_max_failures: u32,
    /// The window failed sign-ins are counted over. Default 15 minutes.
    #[serde(with = "humantime_serde_compat")]
    pub login_window: Duration,
    /// OIDC issuer URL (the one used in the `iss` claim and for discovery).
    /// OIDC is optional: unset, only local accounts sign in. Set together
    /// with `audience`.
    pub issuer: Option<Url>,
    /// Expected `aud` claim. Set together with `issuer`.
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
    /// The public OIDC client id the first-party web frontend uses for its
    /// browser Authorization Code + PKCE login
    /// ([api/auth](../../docs/api/auth.md), [server/ops-ui](../../docs/server/ops-ui.md)).
    /// Served to the browser as static configuration in the app shell — a
    /// client identifier, never a secret (public clients have none; PKCE
    /// replaces it). Default `"falcon-web"`, matching the dev-stack dex
    /// client (`deploy/dev/dex.yaml`).
    pub browser_client_id: Option<String>,
}

impl AuthConfig {
    /// Whether OIDC sign-in is configured.
    #[must_use]
    pub fn oidc_enabled(&self) -> bool {
        self.issuer.is_some()
    }

    /// The load-time auth rules; `Some(message)` names the first broken one.
    /// `issuer` and `audience` are set together, and the session and login
    /// windows are non-zero.
    #[must_use]
    pub fn load_time_violation(&self) -> Option<&'static str> {
        if self.issuer.is_some() != self.audience.is_some() {
            return Some(
                "auth.issuer and auth.audience enable OIDC together: set both, or neither \
                 for local accounts only",
            );
        }
        if self.session_ttl.is_zero() || self.login_window.is_zero() {
            return Some("auth.session_ttl and auth.login_window must be non-zero durations");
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
            issuer: None,
            audience: None,
            roles_claim: "roles".to_string(),
            jwks_cache_ttl: Duration::from_secs(600),
            clock_skew: Duration::from_secs(30),
            browser_client_id: Some("falcon-web".to_string()),
        }
    }
}
