//! Resolving a presented session or API token to its user, and opening
//! sessions.

use std::collections::BTreeSet;
use std::time::Duration;

use falcon_core::UserId;
use falcon_db::{DbError, Session, SessionTransport, User};
use jiff::{SignedDuration, Timestamp};
use tracing::warn;

use super::failure::AuthFailureReason;
use super::principal::{CredentialKind, Permission, Principal};
use super::secret::SecretKind;
use super::{Authn, AuthnError, rejected, secret};

impl Authn {
    pub(super) async fn session(
        &self,
        secret: &str,
        now: Timestamp,
    ) -> Result<Principal, AuthnError> {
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

    pub(super) async fn api_token(
        &self,
        secret: &str,
        now: Timestamp,
    ) -> Result<Principal, AuthnError> {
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
        // Off, local accounts are no way in by any credential (adr/0103).
        if user.disabled || (user.oidc.is_none() && !self.0.settings.local_accounts) {
            return Err(rejected(AuthFailureReason::DisabledAccount));
        }
        Ok(user)
    }

    /// Create a login session for `user`, `ttl` long, and return its secret
    /// with the stored row. Expired sessions are pruned on the way.
    ///
    /// # Errors
    ///
    /// When the session cannot be stored.
    pub async fn open_session(
        &self,
        user: &User,
        transport: SessionTransport,
        ttl: Duration,
    ) -> Result<(String, Session), DbError> {
        let now = Timestamp::now();
        let ttl = SignedDuration::try_from(ttl).unwrap_or(SignedDuration::MAX);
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
