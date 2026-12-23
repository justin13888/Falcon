//! Identity (adr/0005, adr/0039): local accounts with argon2id passwords,
//! server-side sessions, scoped API tokens, optional OIDC, and the
//! viewer/operator/admin roles with per-camera grants.
//!
//! [`Authn`] turns a presented credential into a [`Principal`]. The schemes
//! that carry credentials live in [`crate::security`]; the operations that
//! issue and revoke them in `routes::auth` and `routes::users`.

mod failure;
mod limiter;
mod oidc;
mod password;
mod principal;
mod secret;
mod stream_token;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use falcon_core::UserId;
use falcon_db::{
    DbError, OidcLink, Repositories, Role, Session, SessionTransport, User, UserChanges,
};
use jiff::{SignedDuration, Timestamp};
use tracing::warn;

pub use failure::{AuthFailureReason, AuthRejection, AuthTransport, record_auth_failure};
pub use limiter::{Attempt, LimitKey, LoginLimiter};
pub use oidc::{OidcClaims, OidcInitError, OidcVerifier, TokenVerifier};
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
    /// Mark the session cookie `Secure`: the public origin is HTTPS.
    pub cookie_secure: bool,
    /// `auth.login_max_failures`.
    pub login_max_failures: u32,
    /// `auth.login_window`.
    pub login_window: Duration,
    /// What stream tokens are signed with (adr/0066).
    pub stream_key: StreamKey,
}

impl Default for AuthSettings {
    fn default() -> Self {
        Self {
            enforced: true,
            session_ttl: Duration::from_secs(30 * 24 * 60 * 60),
            cookie_secure: true,
            login_max_failures: 5,
            login_window: Duration::from_secs(15 * 60),
            stream_key: StreamKey::random(),
        }
    }
}

/// Resolves credentials to principals, and owns the state sign-in needs:
/// the login limiter and the first-run setup token.
#[derive(Clone)]
pub struct Authn(Arc<Inner>);

struct Inner {
    repos: Repositories,
    settings: AuthSettings,
    oidc: Option<Arc<dyn TokenVerifier>>,
    limiter: LoginLimiter,
    /// The one-time setup token, while no account exists.
    setup_token: tokio::sync::Mutex<Option<String>>,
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
    ) -> Self {
        let limiter = LoginLimiter::new(settings.login_max_failures, settings.login_window);
        Self(Arc::new(Inner {
            repos,
            settings,
            oidc,
            limiter,
            setup_token: tokio::sync::Mutex::new(None),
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

    /// When no account exists yet, mint and hold the one-time setup token
    /// and return it for the operator to read; otherwise `None`.
    ///
    /// # Errors
    ///
    /// When the account store cannot be read.
    pub async fn issue_setup_token(&self) -> Result<Option<String>, DbError> {
        if !self.0.settings.enforced || self.0.repos.users.count().await? > 0 {
            return Ok(None);
        }
        let token = secret::generate_setup_token();
        *self.0.setup_token.lock().await = Some(token.clone());
        Ok(Some(token))
    }

    /// The setup token slot; holding the guard serialises first-run setup.
    pub(crate) async fn setup_slot(&self) -> tokio::sync::MutexGuard<'_, Option<String>> {
        self.0.setup_token.lock().await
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

    async fn session(&self, secret: &str, now: Timestamp) -> Result<Principal, AuthnError> {
        let session = self
            .0
            .repos
            .sessions
            .get_by_token_hash(&secret::digest(secret))
            .await?
            .ok_or_else(|| rejected(AuthFailureReason::UnknownToken))?;
        if session.expires_at <= now {
            return Err(rejected(AuthFailureReason::Expired));
        }
        let user = self.active_user(session.user_id).await?;
        let permissions = Permission::of_role(user.role);
        self.principal(&user, permissions, CredentialKind::Session(session.id))
            .await
    }

    async fn api_token(&self, secret: &str, now: Timestamp) -> Result<Principal, AuthnError> {
        let token = self
            .0
            .repos
            .api_tokens
            .get_by_token_hash(&secret::digest(secret))
            .await?
            .ok_or_else(|| rejected(AuthFailureReason::UnknownToken))?;
        if token.expires_at.is_some_and(|at| at <= now) {
            return Err(rejected(AuthFailureReason::Expired));
        }
        let user = self.active_user(token.user_id).await?;
        // A token never carries more than its owner's role holds now, so
        // demoting the owner narrows every token they minted.
        let scoped: BTreeSet<Permission> = token
            .scopes
            .iter()
            .filter_map(|s| Permission::parse(s))
            .collect();
        let permissions = Permission::of_role(user.role)
            .intersection(&scoped)
            .copied()
            .collect();
        self.principal(&user, permissions, CredentialKind::ApiToken(token.id))
            .await
    }

    async fn active_user(&self, id: UserId) -> Result<User, AuthnError> {
        let user = self
            .0
            .repos
            .users
            .get(id)
            .await?
            .ok_or_else(|| rejected(AuthFailureReason::UnknownToken))?;
        if user.disabled {
            return Err(rejected(AuthFailureReason::DisabledAccount));
        }
        Ok(user)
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

    /// Link a verified OIDC subject to its account, creating one on first
    /// sign-in, and keep its role in step with the roles claim.
    ///
    /// The claim wins over the last-active-admin rule (adr/0039): the
    /// issuer decides an OIDC account's role, so a demotion it claims is
    /// followed even when it leaves no active admin.
    async fn oidc_principal(&self, claims: &OidcClaims) -> Result<Principal, AuthnError> {
        let users = &self.0.repos.users;
        let claimed = role_from_claims(&claims.roles);
        let user = match users.get_by_oidc(&claims.issuer, &claims.sub).await? {
            Some(user) => match claimed {
                // Only the role: an admin's disable made since the read
                // above must survive, and is then seen below.
                Some(role) if role != user.role => {
                    let changes = UserChanges {
                        role: Some(role),
                        ..UserChanges::default()
                    };
                    users.update(user.id, &changes, Timestamp::now()).await?
                }
                _ => user,
            },
            None => self.provision_oidc(claims, claimed).await?,
        };
        if user.disabled {
            return Err(rejected(AuthFailureReason::DisabledAccount));
        }
        let permissions = Permission::of_role(user.role);
        self.principal(&user, permissions, CredentialKind::Oidc)
            .await
    }

    async fn provision_oidc(
        &self,
        claims: &OidcClaims,
        role: Option<Role>,
    ) -> Result<User, AuthnError> {
        let users = &self.0.repos.users;
        let base = oidc_username(claims);
        let now = Timestamp::now();
        let mut user = User {
            id: UserId::new(),
            username: base.clone(),
            display_name: claims.name.clone(),
            password_hash: None,
            role: role.unwrap_or(Role::Viewer),
            all_cameras: false,
            disabled: false,
            oidc: Some(OidcLink {
                issuer: claims.issuer.clone(),
                subject: claims.sub.clone(),
            }),
            created_at: now,
            updated_at: now,
        };
        // The name a local account already holds is never taken over: the
        // OIDC account gets a suffix derived from its subject instead.
        let suffixed = format!(
            "{}-{}",
            truncate(&base, MAX_USERNAME_LEN - 9),
            secret::digest(&format!("{}\n{}", claims.issuer, claims.sub))
                .get(..8)
                .unwrap_or("0")
        );
        for candidate in [base, suffixed] {
            user.username = candidate;
            match users.create(&user).await {
                Ok(()) => return Ok(user),
                Err(DbError::Conflict { .. }) => {
                    // A concurrent first sign-in of the same subject won.
                    if let Some(existing) = users.get_by_oidc(&claims.issuer, &claims.sub).await? {
                        return Ok(existing);
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(AuthnError::Unavailable)
    }

    /// Create a login session for `user` and return its secret with the
    /// stored row. Expired sessions are pruned on the way.
    ///
    /// # Errors
    ///
    /// When the session cannot be stored.
    pub async fn open_session(
        &self,
        user: &User,
        transport: SessionTransport,
    ) -> Result<(String, Session), DbError> {
        let now = Timestamp::now();
        let ttl = SignedDuration::try_from(self.0.settings.session_ttl)
            .unwrap_or(SignedDuration::from_hours(24 * 30));
        let secret = secret::generate(SecretKind::Session);
        let session = Session {
            id: falcon_core::SessionId::new(),
            token_hash: secret::digest(&secret),
            user_id: user.id,
            transport,
            created_at: now,
            expires_at: now.checked_add(ttl).unwrap_or(Timestamp::MAX),
        };
        self.0.repos.sessions.create(&session).await?;
        if let Err(e) = self.0.repos.sessions.delete_expired(now).await {
            warn!(error = %e, "pruning expired sessions failed");
        }
        Ok((secret, session))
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

/// The username a first OIDC sign-in asks for: `preferred_username`, else
/// `email`, else `sub`, made valid by dropping what the rule refuses.
fn oidc_username(claims: &OidcClaims) -> String {
    let raw = claims
        .preferred_username
        .as_deref()
        .or(claims.email.as_deref())
        .unwrap_or(&claims.sub)
        .to_lowercase();
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
        .skip_while(|c| !c.is_ascii_alphanumeric())
        .collect();
    let cleaned = truncate(&cleaned, MAX_USERNAME_LEN).to_owned();
    if cleaned.is_empty() {
        format!(
            "oidc-{}",
            secret::digest(&claims.sub).get(..12).unwrap_or("0")
        )
    } else {
        cleaned
    }
}

/// `s` cut to at most `max` bytes, on an ASCII boundary (usernames are
/// ASCII by the time this runs).
fn truncate(s: &str, max: usize) -> &str {
    s.get(..max.min(s.len())).unwrap_or(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usernames_are_lowercased_and_checked() {
        assert_eq!(
            normalize_username("  Alice.B@Home "),
            Ok("alice.b@home".into())
        );
        assert!(normalize_username("").is_err());
        assert!(normalize_username("-lead").is_err());
        assert!(normalize_username("has space").is_err());
        assert!(normalize_username(&"a".repeat(65)).is_err());
        assert!(normalize_username(&"a".repeat(64)).is_ok());
    }

    #[test]
    fn the_highest_claimed_role_wins_and_unknown_names_are_ignored() {
        let roles = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            role_from_claims(&roles(&["viewer", "admin"])),
            Some(Role::Admin)
        );
        assert_eq!(
            role_from_claims(&roles(&["operator", "x"])),
            Some(Role::Operator)
        );
        assert_eq!(role_from_claims(&roles(&["staff"])), None);
    }

    #[test]
    fn oidc_usernames_fall_back_and_stay_valid() {
        let claims = |pref: Option<&str>, email: Option<&str>, sub: &str| OidcClaims {
            issuer: "https://idp".into(),
            sub: sub.into(),
            email: email.map(Into::into),
            name: None,
            preferred_username: pref.map(Into::into),
            roles: vec![],
        };
        assert_eq!(
            oidc_username(&claims(Some("Bob Smith"), None, "1")),
            "bobsmith"
        );
        assert_eq!(oidc_username(&claims(None, Some("A@x.io"), "1")), "a@x.io");
        assert_eq!(oidc_username(&claims(None, None, "Sub|42")), "sub42");
        let odd = oidc_username(&claims(Some("___"), None, "s"));
        assert!(odd.starts_with("oidc-"), "{odd}");
        for name in [
            odd,
            oidc_username(&claims(Some(&"x".repeat(99)), None, "1")),
        ] {
            assert!(normalize_username(&name).is_ok(), "{name}");
        }
    }
}
