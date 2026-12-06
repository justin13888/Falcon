//! How an API request proves who sent it.
//!
//! One scheme, a bearer token, declared once so the OpenAPI document and the
//! check cannot disagree. The token's verification is the [`TokenVerifier`]
//! the composition root chose: OIDC JWT validation, or the `dev-noauth`
//! verifier that accepts any token as the synthetic admin. A token must be
//! present either way, so the document's security requirement holds for
//! every build.
//!
//! Roles are scopes: an operation guarded by `Scoped<FalconToken, Admin>`
//! names `admin` in its security requirement and is answered with a 403 when
//! the verified user lacks the role.

use std::sync::Arc;

use kynos::error::rejection::AuthRejection as Rejection;
use kynos::prelude::*;
use kynos::security::auth::Scopes;
use kynos::security::carrier::BearerToken;
use kynos::security::{Authenticator, Authorizer, Scope};

use crate::auth::{AuthTransport, TokenVerifier, User, record_auth_failure};
use crate::request::RequestMeta;

/// An access token from the configured OIDC issuer.
#[derive(Debug, SecurityScheme)]
#[security(bearer(format = "JWT"))]
#[security(
    credential = User,
    scope = Role,
    description = "An access token (JWT) from the OIDC issuer named by `auth.issuer`"
)]
pub struct FalconToken;

/// A role a verified user can hold, used as the token's scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Configures cameras, faces and discovery, and reads the audit log.
    Admin,
}

impl Scope for Role {
    fn name(&self) -> &'static str {
        match self {
            Self::Admin => "admin",
        }
    }
}

/// The scope set of an admin-only operation.
#[derive(Debug)]
pub struct Admin;

impl Scopes for Admin {
    type Scope = Role;
    const REQUIRED: &'static [Role] = &[Role::Admin];
}

/// The [`TokenVerifier`] the API context authenticates with.
#[derive(Clone)]
pub struct Verifier(pub Arc<dyn TokenVerifier>);

impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Verifier").field(&self.0.name()).finish()
    }
}

impl<C: Sync> Authenticator<FalconToken, C> for Verifier {
    async fn authenticate(&self, presented: BearerToken, context: &C) -> Result<User, Rejection> {
        let _ = context;
        self.0
            .verify(presented.as_str())
            .await
            .map_err(|rejection| {
                // One WARN and one counter increment per rejected token, with no
                // token material; the client gets the opaque 401 (api/auth.md D7).
                let meta = RequestMeta::current();
                record_auth_failure(
                    &rejection,
                    meta.client_ip,
                    AuthTransport::Http,
                    meta.path.as_deref().unwrap_or("unknown"),
                );
                Rejection::unauthenticated()
            })
    }
}

impl<C: Sync> Authorizer<FalconToken, C, Role> for Verifier {
    async fn authorize(&self, user: &User, roles: &[Role], context: &C) -> Result<(), Rejection> {
        let _ = context;
        if roles.iter().all(|role| user.has_role(role.name())) {
            Ok(())
        } else {
            Err(Rejection::forbidden())
        }
    }
}
