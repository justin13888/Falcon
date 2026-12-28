//! Who an OIDC login is here, provisioned at the first one.

use falcon_core::UserId;
use falcon_db::{DbError, OidcLink, Role, User, UserChanges};
use jiff::Timestamp;

use super::failure::AuthFailureReason;
use super::oidc::OidcClaims;
use super::principal::{CredentialKind, Permission, Principal};
use super::{Authn, AuthnError, MAX_USERNAME_LEN, rejected, role_from_claims, secret};

impl Authn {
    /// The principal of a bearer token of the issuer's.
    pub(super) async fn oidc_principal(
        &self,
        claims: &OidcClaims,
    ) -> Result<Principal, AuthnError> {
        let user = self.oidc_user(claims).await?;
        let permissions = Permission::of_role(user.role);
        self.principal(&user, permissions, CredentialKind::Oidc)
            .await
    }

    /// Link a verified OIDC subject to its account, creating one on first
    /// sign-in, and keep its role in step with the roles claim.
    ///
    /// The claim wins over the last-active-admin rule (adr/0039): the
    /// issuer decides an OIDC account's role, so a demotion it claims is
    /// followed even when it leaves no active admin.
    pub(crate) async fn oidc_user(&self, claims: &OidcClaims) -> Result<User, AuthnError> {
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
        Ok(user)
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
}

/// The username a first OIDC sign-in asks for: `preferred_username`, else
/// `email`, else `sub`, made valid by dropping what the rule refuses.
pub(super) fn oidc_username(claims: &OidcClaims) -> String {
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
