//! How an API request proves who sent it (adr/0005, adr/0103).
//!
//! Two schemes, declared once so the OpenAPI document and the check cannot
//! disagree, and every guarded operation accepts either ([`Caller`]):
//!
//! - [`BearerAuth`]: `Authorization: Bearer` with a session token or a
//!   scoped API token Falcon issued, or, when OIDC is configured, an access
//!   token from the issuer. Apps and the CLI use it.
//! - [`SessionCookie`]: the HttpOnly `falcon_session` cookie a web login
//!   sets. An unsafe request (anything but `GET`, `HEAD` and `OPTIONS`)
//!   carrying it must also send `X-Falcon-CSRF`, which a cross-site form
//!   cannot.
//!
//! Permissions are scopes: `Scoped<Caller, Operate>` demands the `operate`
//! permission and answers 403 without it. Per-camera grants are checked by
//! the handlers, which know the camera a request names.

use kynos::error::rejection::AuthRejection as Rejection;
use kynos::http::{Method, Parts};
use kynos::prelude::*;
use kynos::security::auth::Scopes;
use kynos::security::carrier::{self, BearerToken, Carries, KeyLocation};
use kynos::security::requirement::{AnyOf, Either2};
use kynos::security::{Authenticator, Authorizer, SecurityScheme};

use crate::auth::{
    AuthFailureReason, AuthRejection, AuthTransport, Authn, AuthnError, Permission, Principal,
    record_auth_failure,
};
use crate::request::RequestMeta;

/// The session cookie's name.
pub const SESSION_COOKIE: &str = "falcon_session";
/// The header an unsafe cookie-authenticated request must carry.
pub const CSRF_HEADER: &str = "x-falcon-csrf";

/// A session or API token Falcon issued, or an OIDC access token.
#[derive(Debug, SecurityScheme)]
#[security(bearer)]
#[security(
    credential = Principal,
    scope = Permission,
    unavailable,
    description = "A session token from `POST /api/auth/login`, a scoped API token, or, \
                   when OIDC is configured, an access token from `auth.issuer`"
)]
pub struct BearerAuth;

/// The web client's login session.
#[derive(Debug, SecurityScheme)]
#[security(api_key(in = "cookie", name = "falcon_session"))]
#[security(
    credential = Principal,
    scope = Permission,
    unavailable,
    carrier = manual,
    description = "The HttpOnly session cookie a sign-in sets: `POST /api/auth/login`, or \
                   `GET /api/auth/oidc/login` where OIDC is configured. Requests other \
                   than GET, HEAD and OPTIONS must also send an `X-Falcon-CSRF` header"
)]
pub struct SessionCookie;

/// A session cookie as a request presented it.
#[derive(Debug)]
pub struct PresentedCookie {
    secret: String,
    /// A safe method, or an unsafe one carrying [`CSRF_HEADER`].
    csrf_ok: bool,
}

impl Carries for SessionCookie {
    type Presented = PresentedCookie;

    fn present(parts: &Parts) -> Result<Option<PresentedCookie>, Rejection> {
        let Some(key) = carrier::api_key(parts, KeyLocation::Cookie, SESSION_COOKIE)? else {
            return Ok(None);
        };
        let safe = matches!(parts.method, Method::GET | Method::HEAD | Method::OPTIONS);
        Ok(Some(PresentedCookie {
            secret: key.into_inner(),
            csrf_ok: safe || parts.headers.contains_key(CSRF_HEADER),
        }))
    }
}

/// What every guarded operation accepts: a bearer token, or the cookie.
pub type Caller = AnyOf<(BearerAuth, SessionCookie)>;

/// The principal whichever scheme authenticated.
#[must_use]
pub(crate) fn principal(credential: Either2<Principal, Principal>) -> Principal {
    match credential {
        Either2::First(p) | Either2::Second(p) => p,
    }
}

/// The scope set of an operation any viewer may call.
#[derive(Debug)]
pub struct View;

impl Scopes for View {
    type Scope = Permission;
    const REQUIRED: &'static [Permission] = &[Permission::View];
}

/// The scope set of an operation that marks events: operators and admins.
#[derive(Debug)]
pub struct Operate;

impl Scopes for Operate {
    type Scope = Permission;
    const REQUIRED: &'static [Permission] = &[Permission::Operate];
}

/// The scope set of an administrative operation.
#[derive(Debug)]
pub struct Admin;

impl Scopes for Admin {
    type Scope = Permission;
    const REQUIRED: &'static [Permission] = &[Permission::Admin];
}

/// Log and count a rejection, then answer it: 401 for a bad credential,
/// 403 for a missing CSRF header, 503 when the store could not be read.
fn reject<S: SecurityScheme>(error: AuthnError, transport: AuthTransport) -> Rejection {
    match error {
        AuthnError::Rejected(rejection) => {
            let meta = RequestMeta::current();
            record_auth_failure(
                &rejection,
                meta.client_ip,
                transport,
                meta.path.as_deref().unwrap_or("unknown"),
            );
            if rejection.reason == AuthFailureReason::MissingCsrf {
                Rejection::forbidden()
            } else {
                Rejection::unauthenticated()
            }
        }
        AuthnError::Unavailable => Rejection::unavailable::<S>(),
    }
}

impl<C: Sync> Authenticator<BearerAuth, C> for Authn {
    async fn authenticate(
        &self,
        presented: BearerToken,
        context: &C,
    ) -> Result<Principal, Rejection> {
        let _ = context;
        self.authenticate_bearer(presented.as_str())
            .await
            .map_err(|e| reject::<BearerAuth>(e, AuthTransport::Http))
    }
}

impl<C: Sync> Authenticator<SessionCookie, C> for Authn {
    async fn authenticate(
        &self,
        presented: PresentedCookie,
        context: &C,
    ) -> Result<Principal, Rejection> {
        let _ = context;
        let result = if presented.csrf_ok {
            self.authenticate_cookie(&presented.secret).await
        } else {
            Err(AuthnError::Rejected(AuthRejection::because(
                AuthFailureReason::MissingCsrf,
            )))
        };
        result.map_err(|e| reject::<SessionCookie>(e, AuthTransport::Cookie))
    }
}

/// Every demanded permission must be one the credential carries.
fn authorize(principal: &Principal, demanded: &[Permission]) -> Result<(), Rejection> {
    if demanded.iter().all(|p| principal.has(*p)) {
        Ok(())
    } else {
        Err(Rejection::forbidden())
    }
}

impl<C: Sync> Authorizer<BearerAuth, C, Permission> for Authn {
    async fn authorize(
        &self,
        principal: &Principal,
        scopes: &[Permission],
        context: &C,
    ) -> Result<(), Rejection> {
        let _ = context;
        authorize(principal, scopes)
    }
}

impl<C: Sync> Authorizer<SessionCookie, C, Permission> for Authn {
    async fn authorize(
        &self,
        principal: &Principal,
        scopes: &[Permission],
        context: &C,
    ) -> Result<(), Rejection> {
        let _ = context;
        authorize(principal, scopes)
    }
}

#[cfg(test)]
mod tests {
    use kynos::security::Scope;

    use super::*;

    #[test]
    fn scope_names_are_the_permission_names() {
        assert_eq!(Permission::View.name(), "view");
        assert_eq!(Operate::REQUIRED, &[Permission::Operate]);
        assert_eq!(Admin::REQUIRED, &[Permission::Admin]);
        assert_eq!(View::REQUIRED, &[Permission::View]);
    }
}
