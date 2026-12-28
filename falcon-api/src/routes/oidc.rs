//! `/api/auth/oidc`: signing in at the OIDC issuer (adr/0103).
//!
//! The browser is sent to the issuer and comes back with a code, which the
//! server trades for who signed in; the answer is the same session cookie a
//! password gets. Both operations are pages of a browser's journey, so they
//! answer with redirects, and a sign-in that fails ends in the web app with
//! `sign_in_error` saying why.

use std::sync::Arc;
use std::time::Instant;

use falcon_db::{OidcLogin, SessionTransport, User};
use jiff::Timestamp;
use kynos::middleware::cookies::SetCookieHeaders;
use kynos::prelude::*;
use kynos::response::cookie::{Cookie, SameSite};
use kynos::response::headers::WithHeaders;
use tracing::warn;
use url::Url;

use super::auth::session_cookie;
use super::write_audit;
use crate::auth::{
    AuthFailureReason, AuthTransport, Authn, AuthnError, LimitKey, OidcSignIn, SIGN_IN_TTL,
    SignInFailure, record_auth_failure, secret_digest,
};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::request::RequestMeta;

/// Holds the `state` of the sign-in this browser began, so nobody can end
/// one in it that they began in theirs. `SameSite=Lax`: it has to come
/// along when the issuer sends the browser back.
const STATE_COOKIE: &str = "falcon_oidc_state";
/// What the state cookie is sent to.
const STATE_PATH: &str = "/api/auth/oidc";
/// Where the web app is.
const APP: &str = "/ui";

type Page = WithHeaders<Redirect<303>, SetCookieHeaders>;

#[derive(Debug, Default, Schema, QueryParams)]
pub(crate) struct Begin {
    /// The page of the web app to end at, a path under `/ui`.
    pub return_to: Option<String>,
}

/// What the issuer sends the browser back with (RFC 6749, 4.1.2; RFC 9207).
#[derive(Default, Schema, QueryParams)]
pub(crate) struct Callback {
    pub code: Option<String>,
    pub state: Option<String>,
    pub iss: Option<String>,
    pub error: Option<String>,
}

#[derive(CookieParams)]
pub(crate) struct Browser {
    #[cookie(rename = "falcon_oidc_state")]
    state: Option<String>,
}

/// Why a sign-in ended without a session, as `sign_in_error` tells the web
/// app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    /// The issuer does not answer.
    IssuerUnavailable,
    /// Falcon cannot reach its own accounts.
    Unavailable,
    /// This browser began no such sign-in, or too long ago.
    Expired,
    /// The person, or the issuer for them, said no.
    Denied,
    /// The account is disabled here.
    Disabled,
    Throttled,
    Failed,
}

impl Ended {
    fn code(self) -> &'static str {
        match self {
            Self::IssuerUnavailable => "issuer_unavailable",
            Self::Unavailable => "unavailable",
            Self::Expired => "expired",
            Self::Denied => "denied",
            Self::Disabled => "disabled",
            Self::Throttled => "throttled",
            Self::Failed => "failed",
        }
    }
}

impl From<SignInFailure> for Ended {
    fn from(failure: SignInFailure) -> Self {
        warn!(error = %failure, "a sign-in at the OIDC issuer failed");
        match failure {
            SignInFailure::Unavailable(_) => Self::IssuerUnavailable,
            SignInFailure::Refused(_) => Self::Failed,
            SignInFailure::IdToken(rejection) => {
                let meta = RequestMeta::current();
                record_auth_failure(
                    &rejection,
                    meta.client_ip,
                    AuthTransport::IdToken,
                    meta.path.as_deref().unwrap_or("unknown"),
                );
                if rejection.reason == AuthFailureReason::JwksUnavailable {
                    Self::IssuerUnavailable
                } else {
                    Self::Failed
                }
            }
        }
    }
}

impl From<falcon_db::DbError> for Ended {
    fn from(error: falcon_db::DbError) -> Self {
        warn!(%error, "account store unavailable while signing in");
        Self::Unavailable
    }
}

impl From<AuthnError> for Ended {
    fn from(error: AuthnError) -> Self {
        match error {
            AuthnError::Rejected(_) => Self::Disabled,
            AuthnError::Unavailable => Self::Unavailable,
        }
    }
}

/// The page `raw` names, if it is one of the web app's. Anything else could
/// send whoever follows a link to somebody else's site once they signed in.
fn app_page(raw: Option<&str>) -> &str {
    let under = |path: &str| {
        path.strip_prefix(APP)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']))
    };
    let ours = |path: &&str| {
        under(path)
            && path.len() <= 1024
            && path.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
            // Where a browser ends once it has resolved `..` and `%2e%2e`.
            && Url::parse(&format!("http://falcon{path}")).is_ok_and(|url| under(url.path()))
    };
    raw.filter(ours).unwrap_or(APP)
}

fn redirect(to: &str, cookies: Vec<Cookie>) -> Result<Page, ApiError> {
    let to = Location::try_from(to).map_err(|e| ApiError::internal("a redirect", &e))?;
    Ok(WithHeaders::new(
        Redirect::to(to),
        SetCookieHeaders { cookies },
    ))
}

fn state_cookie(authn: &Authn, state: Option<&str>) -> Cookie {
    let cookie = match state {
        Some(state) => Cookie::new(STATE_COOKIE, state.to_owned()).max_age(SIGN_IN_TTL),
        None => Cookie::removal(STATE_COOKIE),
    }
    .path(STATE_PATH)
    .http_only()
    .same_site(SameSite::Lax);
    if authn.settings().cookie_secure {
        cookie.secure()
    } else {
        cookie
    }
}

fn ended(why: Ended, cookies: Vec<Cookie>) -> Result<Page, ApiError> {
    redirect(&format!("{APP}?sign_in_error={}", why.code()), cookies)
}

fn client(api: &ApiContext) -> Result<&OidcSignIn, ApiError> {
    api.auth
        .sign_in()
        .ok_or_else(|| ApiError::NotFound("no identity provider is configured".into()))
}

/// Sends the browser to the identity provider to sign in. It comes back to
/// `GET /api/auth/oidc/callback`.
///
/// Whatever fails, the browser ends in the web app, whose address then
/// holds `sign_in_error`.
#[kynos::get("/auth/oidc/login")]
pub(crate) async fn begin(
    Inject(api): Inject<Arc<ApiContext>>,
    Query(query): Query<Begin>,
) -> Result<Page, ApiError> {
    let client = client(&api)?;
    match start(&api, client, app_page(query.return_to.as_deref())).await {
        Ok((url, state)) => redirect(&url, vec![state_cookie(&api.auth, Some(&state))]),
        Err(why) => ended(why, Vec::new()),
    }
}

/// The issuer's page to go to, and the `state` for the browser to keep.
async fn start(
    api: &ApiContext,
    client: &OidcSignIn,
    return_to: &str,
) -> Result<(String, String), Ended> {
    // Never refunded: it counts beginnings, not failures.
    let from = RequestMeta::current()
        .client_ip
        .map_or(LimitKey::Unknown, LimitKey::Client);
    let _begun = api
        .auth
        .begun()
        .begin(&[from], Instant::now())
        .map_err(|_| Ended::Throttled)?;
    let started = client.begin().await?;
    let now = Timestamp::now();
    let login = OidcLogin {
        state_hash: secret_digest(&started.state),
        nonce: started.nonce,
        code_verifier: started.code_verifier,
        return_to: return_to.to_owned(),
        expires_at: now.checked_add(SIGN_IN_TTL).unwrap_or(Timestamp::MAX),
    };
    api.repositories.oidc_logins.begin(&login, now).await?;
    Ok((started.url, started.state))
}

/// Where the identity provider sends the browser back to: ends the sign-in
/// and opens a session, whose cookie it sets as `POST /api/auth/login` does.
///
/// Whatever fails, the browser ends in the web app, whose address then
/// holds `sign_in_error`.
#[kynos::get("/auth/oidc/callback")]
pub(crate) async fn callback(
    Inject(api): Inject<Arc<ApiContext>>,
    Query(query): Query<Callback>,
    Cookies(browser): Cookies<Browser>,
) -> Result<Page, ApiError> {
    let client = client(&api)?;
    let forget = state_cookie(&api.auth, None);
    // Checked before anything is used up, so a stranger's link ends nothing.
    let state = match (query.state.as_deref(), browser.state.as_deref()) {
        (Some(sent), Some(kept)) if secret_digest(sent) == secret_digest(kept) => sent,
        _ => return ended(Ended::Expired, Vec::new()),
    };
    match finish(&api, client, state, &query).await {
        Ok((secret, return_to)) => {
            let ttl = api.auth.settings().oidc_session_ttl;
            let session = session_cookie(&api.auth, Some((&secret, ttl)));
            redirect(&return_to, vec![session, forget])
        }
        Err(why) => {
            if why != Ended::Expired {
                audit(&api, "anonymous".to_owned(), None, Some(why)).await;
            }
            ended(why, vec![forget])
        }
    }
}

/// The new session's secret, and the page to end at.
async fn finish(
    api: &ApiContext,
    client: &OidcSignIn,
    state: &str,
    query: &Callback,
) -> Result<(String, String), Ended> {
    let login = api
        .repositories
        .oidc_logins
        .take(&secret_digest(state), Timestamp::now())
        .await?
        .ok_or(Ended::Expired)?;
    client.check_issuer(query.iss.as_deref()).await?;
    let code = match (&query.error, &query.code) {
        (Some(error), _) if error == "access_denied" => return Err(Ended::Denied),
        (None, Some(code)) => code,
        (error, _) => {
            let error: Option<String> = error.as_ref().map(|e| e.chars().take(200).collect());
            warn!(
                ?error,
                "the OIDC issuer sent the browser back without a code"
            );
            return Err(Ended::Failed);
        }
    };
    let claims = client
        .finish(code, &login.code_verifier, &login.nonce)
        .await?;
    let user: User = api.auth.oidc_user(&claims).await?;
    let ttl = api.auth.settings().oidc_session_ttl;
    let (secret, session) = api
        .auth
        .open_session(&user, SessionTransport::Cookie, ttl)
        .await?;
    let actor = format!("user:{}", user.id);
    audit(api, actor, Some(session.id.to_string()), None).await;
    Ok((secret, login.return_to))
}

async fn audit(api: &ApiContext, actor: String, session: Option<String>, why: Option<Ended>) {
    let mut details = serde_json::Map::new();
    details.insert("via".into(), "oidc".into());
    let action = match why {
        Some(why) => {
            details.insert("reason".into(), why.code().into());
            "auth.login_failed"
        }
        None => "auth.login",
    };
    write_audit(api, actor, action, "session", session, Some(details)).await;
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn only_pages_of_the_app_are_returned_to() {
        for page in [
            "/ui",
            "/ui/",
            "/ui/cameras/1?at=2",
            "/ui?x=1",
            "/ui/cameras?from=/../..",
            "/ui/cameras/../exports",
        ] {
            assert_eq!(app_page(Some(page)), page);
        }
        for other in [
            "",
            "/",
            "/uix",
            "/api/me",
            "//evil.example",
            "/ui\\..",
            "https://evil.example/ui",
            "/ui/a b",
            "/ui/../api/me",
            "/ui/%2e%2e/api/me",
            "/ui/.%2E/api/me?x=1",
            "/ui/cameras/../../api/me",
            "/ui/..",
            "/ui/..//evil.example",
            "/ui/\r\nSet-Cookie: a=b",
        ] {
            assert_eq!(app_page(Some(other)), APP, "{other:?}");
        }
        assert_eq!(app_page(Some(&format!("/ui/{}", "a".repeat(1024)))), APP);
        assert_eq!(app_page(None), APP);
    }

    proptest! {
        /// Whatever is asked for, the browser stays in the web app.
        #[test]
        fn a_return_never_leaves_the_app(
            raw in r"(/|/\.\.|/\.%2[eE]|\\|\?|#|\.|[a-z]|.){0,8}",
            under in any::<bool>(),
        ) {
            let raw = if under { format!("/ui{raw}") } else { raw };
            let base = url::Url::parse("https://nvr.example/api/auth/oidc/callback").unwrap();
            let to = base.join(app_page(Some(&raw))).unwrap();
            prop_assert_eq!(to.origin(), base.origin());
            prop_assert!(to.path() == APP || to.path().starts_with("/ui/"), "{}", to);
        }
    }
}
