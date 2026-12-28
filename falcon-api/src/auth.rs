//! Identity (adr/0005, adr/0039): local accounts with argon2id passwords,
//! server-side sessions, scoped API tokens, optional OIDC (adr/0103), and
//! the viewer/operator/admin roles with per-camera grants.
//!
//! [`Authn`] turns a presented credential into a [`Principal`]. The schemes
//! that carry credentials live in [`crate::security`]; the operations that
//! issue and revoke them in `routes::auth` and `routes::users`.

mod credentials;
mod failure;
mod limiter;
mod oidc;
mod oidc_users;
mod password;
mod principal;
mod secret;
mod stream_token;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use falcon_db::{DbError, Repositories, Role, User};
use jiff::Timestamp;
use tracing::warn;

pub use failure::{AuthFailureReason, AuthRejection, AuthTransport, record_auth_failure};
pub use limiter::{Attempt, LimitKey, LoginLimiter};
pub use oidc::{OidcClaims, OidcInitError, OidcSignIn, OidcVerifier, SignInFailure, TokenVerifier};
pub(crate) use password::verify_password;
pub use password::{
    MAX_PASSWORD_BYTES, MIN_PASSWORD_CHARS, PasswordError, hash_password, hash_password_blocking,
    validate_password,
};
pub use principal::{CameraAccess, CredentialKind, Permission, Principal};
pub use secret::{SecretKind, digest as secret_digest, generate as generate_secret};
pub use stream_token::{STREAM_TOKEN_TTL, StreamKey};

/// The longest username, in bytes.
pub(crate) const MAX_USERNAME_LEN: usize = 64;

/// How long somebody has to sign in at the OIDC issuer.
pub(crate) const SIGN_IN_TTL: Duration = Duration::from_secs(10 * 60);

/// The most sign-ins one client address begins at the issuer in that time.
/// Many people may share an address; each one costs a row and a request.
const MAX_BEGUN: u32 = 100;

/// Why a credential did not authenticate.
#[derive(Debug)]
pub enum AuthnError {
    /// The credential is wrong; the reason feeds telemetry only.
    Rejected(AuthRejection),
    /// The account store could not be read.
    Unavailable,
}

impl From<AuthRejection> for AuthnError {
    fn from(r: AuthRejection) -> Self {
        Self::Rejected(r)
    }
}

impl From<DbError> for AuthnError {
    fn from(e: DbError) -> Self {
        warn!(error = %e, "account store unavailable while authenticating");
        Self::Unavailable
    }
}

fn rejected(reason: AuthFailureReason) -> AuthnError {
    AuthnError::Rejected(AuthRejection::because(reason))
}

/// How the composition root configured authentication.
#[derive(Debug, Clone)]
pub struct AuthSettings {
    /// `false` only under `auth.enabled = false` with `dev-noauth`: every
    /// presented credential is [`Principal::development`].
    pub enforced: bool,
    /// How long a login session lives (`auth.session_ttl`).
    pub session_ttl: Duration,
    /// How long one lives that was signed in at the OIDC issuer
    /// (`auth.oidc_session_ttl`).
    pub oidc_session_ttl: Duration,
    /// Whether accounts that did not come from the issuer count, and
    /// first-run setup is open (`auth.local_accounts`).
    pub local_accounts: bool,
    /// Mark the session cookie `Secure`: the public origin is HTTPS.
    pub cookie_secure: bool,
    /// `auth.login_max_failures`.
    pub login_max_failures: u32,
    /// `auth.login_window`.
    pub login_window: Duration,
    /// What stream tokens are signed with (adr/0068).
    pub stream_key: StreamKey,
}

impl Default for AuthSettings {
    fn default() -> Self {
        Self {
            enforced: true,
            session_ttl: Duration::from_secs(30 * 24 * 60 * 60),
            oidc_session_ttl: Duration::from_secs(24 * 60 * 60),
            local_accounts: true,
            cookie_secure: true,
            login_max_failures: 5,
            login_window: Duration::from_secs(15 * 60),
            stream_key: StreamKey::random(),
        }
    }
}

/// Resolves credentials to principals, issues the first-run setup token, and
/// owns the login limiter.
#[derive(Clone)]
pub struct Authn(Arc<Inner>);

struct Inner {
    repos: Repositories,
    settings: AuthSettings,
    oidc: Option<Arc<dyn TokenVerifier>>,
    sign_in: Option<OidcSignIn>,
    limiter: LoginLimiter,
    /// Sign-ins begun at the issuer, which anybody may do.
    begun: LoginLimiter,
}

impl std::fmt::Debug for Authn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Authn")
            .field("settings", &self.0.settings)
            .field("oidc", &self.0.oidc.as_ref().map(|v| v.name()))
            .finish_non_exhaustive()
    }
}

impl Authn {
    #[must_use]
    pub fn new(
        repos: Repositories,
        settings: AuthSettings,
        oidc: Option<Arc<dyn TokenVerifier>>,
        sign_in: Option<OidcSignIn>,
    ) -> Self {
        let limiter = LoginLimiter::new(settings.login_max_failures, settings.login_window);
        Self(Arc::new(Inner {
            repos,
            settings,
            oidc,
            sign_in,
            limiter,
            begun: LoginLimiter::new(MAX_BEGUN, SIGN_IN_TTL),
        }))
    }

    #[must_use]
    pub fn settings(&self) -> &AuthSettings {
        &self.0.settings
    }

    #[must_use]
    pub fn limiter(&self) -> &LoginLimiter {
        &self.0.limiter
    }

    /// The client people sign in through at the OIDC issuer, if any.
    #[must_use]
    pub fn sign_in(&self) -> Option<&OidcSignIn> {
        self.0.sign_in.as_ref()
    }

    /// Counts the sign-ins each client begins at the issuer.
    pub(crate) fn begun(&self) -> &LoginLimiter {
        &self.0.begun
    }

    /// Whether first-run setup may create the first admin.
    #[must_use]
    pub fn setup_allowed(&self) -> bool {
        self.0.settings.enforced && self.0.settings.local_accounts
    }

    /// When no account exists yet, issue a one-time setup token and return
    /// it for the operator to read; otherwise `None`. Only its digest is
    /// stored, and every server on the database takes it (adr/0088).
    ///
    /// # Errors
    ///
    /// When the account store cannot be read or written.
    pub async fn issue_setup_token(&self) -> Result<Option<String>, DbError> {
        let repos = &self.0.repos;
        if !self.0.settings.enforced {
            return Ok(None);
        }
        if !self.setup_allowed() || repos.users.count().await? > 0 {
            repos.setup_tokens.clear().await?;
            return Ok(None);
        }
        let token = secret::generate_setup_token();
        repos.setup_tokens.issue(&secret::digest(&token)).await?;
        Ok(Some(token))
    }

    /// Resolve an `Authorization: Bearer` credential.
    ///
    /// # Errors
    ///
    /// [`AuthnError::Rejected`] for a credential that is unknown, expired,
    /// revoked or whose account is disabled; [`AuthnError::Unavailable`]
    /// when the store cannot be read.
    pub async fn authenticate_bearer(&self, token: &str) -> Result<Principal, AuthnError> {
        if !self.0.settings.enforced {
            return Ok(Principal::development());
        }
        match SecretKind::of(token) {
            Some(SecretKind::Session) => self.session(token, Timestamp::now()).await,
            Some(SecretKind::ApiToken) => self.api_token(token, Timestamp::now()).await,
            None => match &self.0.oidc {
                Some(verifier) => {
                    let claims = verifier.verify(token).await?;
                    self.oidc_principal(&claims).await
                }
                None => Err(rejected(AuthFailureReason::UnknownToken)),
            },
        }
    }

    /// Resolve the session cookie's secret.
    ///
    /// # Errors
    ///
    /// As [`Self::authenticate_bearer`]; anything but a session secret is
    /// rejected.
    pub async fn authenticate_cookie(&self, secret: &str) -> Result<Principal, AuthnError> {
        if !self.0.settings.enforced {
            return Ok(Principal::development());
        }
        if SecretKind::of(secret) != Some(SecretKind::Session) {
            return Err(rejected(AuthFailureReason::Malformed));
        }
        self.session(secret, Timestamp::now()).await
    }

    /// The principal for `user`, with its camera access read now.
    pub(crate) async fn principal(
        &self,
        user: &User,
        permissions: BTreeSet<Permission>,
        credential: CredentialKind,
    ) -> Result<Principal, AuthnError> {
        let cameras = camera_access(&self.0.repos, user).await?;
        Ok(Principal {
            user_id: Some(user.id),
            username: user.username.clone(),
            role: user.role,
            permissions,
            cameras,
            credential,
        })
    }
}

/// The cameras `user` may see: every one for an admin or an account with
/// `all_cameras`, else its camera grants and the members its granted groups
/// hold now (adr/0049).
pub(crate) async fn camera_access(
    repos: &Repositories,
    user: &User,
) -> Result<CameraAccess, DbError> {
    if user.role == Role::Admin || user.all_cameras {
        return Ok(CameraAccess::All);
    }
    let grants = repos.grants.cameras_for_user(user.id).await?;
    Ok(CameraAccess::Only(grants.into_iter().collect()))
}

/// The highest Falcon role the roles claim names, if any.
#[must_use]
pub fn role_from_claims(roles: &[String]) -> Option<Role> {
    roles.iter().filter_map(|r| Role::parse(r)).max()
}

/// Lowercase and check a username: 1 to 64 bytes of `a-z`, `0-9`, `.`,
/// `_`, `-` and `@`, starting with a letter or digit.
///
/// # Errors
///
/// The rule the name breaks, as a sentence.
pub fn normalize_username(raw: &str) -> Result<String, &'static str> {
    let name = raw.trim().to_lowercase();
    if name.is_empty() || name.len() > MAX_USERNAME_LEN {
        return Err("username must be 1 to 64 characters");
    }
    if !name.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return Err("username must start with a letter or digit");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
    {
        return Err("username may hold only letters, digits, '.', '_', '-' and '@'");
    }
    Ok(name)
}

#[cfg(test)]
mod tests;
