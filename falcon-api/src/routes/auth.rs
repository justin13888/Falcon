//! `/api/auth` and `/api/setup`: password sign-in, sign-out, and creating
//! the first admin (adr/0005, adr/0103).
//!
//! A sign-in that fails answers one uniform 401 whatever was wrong, after
//! the same argon2id work, so it reveals neither whether the account
//! exists nor whether it is disabled. Failures count against the account
//! name and the client address; past `auth.login_max_failures` inside
//! `auth.login_window` either key answers 429 with `Retry-After`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use falcon_core::UserId;
use falcon_db::{Role, SessionTransport, Setup as Redeemed, User};
use jiff::Timestamp;
use kynos::middleware::cookies::SetCookieHeaders;
use kynos::prelude::*;
use kynos::response::cookie::{Cookie, SameSite};
use kynos::response::headers::WithHeaders;

use super::write_audit;
use crate::auth::{
    Authn, CameraAccess, CredentialKind, LimitKey, Permission, Principal, hash_password,
    normalize_username, secret_digest, validate_password, verify_password,
};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::request::RequestMeta;
use crate::security::{Caller, SESSION_COOKIE, principal};
use crate::types::{Account, Login, LoginSession, LoginTransport, Setup, SetupStatus};

/// The `Retry-After` a throttled sign-in sends.
#[derive(Debug, HeaderParams)]
pub(crate) struct RetryAfter {
    /// Whole seconds until a sign-in is counted again.
    #[header(rename = "Retry-After")]
    pub retry_after: u64,
}

/// What sign-in and setup can fail with.
#[derive(Debug, thiserror::Error, ApiError)]
#[problem(base = "https://falcon.justinchung.net/problems/")]
pub(crate) enum SignInError {
    /// The credentials are wrong. Deliberately uniform: it does not say
    /// which part, nor whether the account exists.
    #[error("{0}")]
    #[problem(status = 401, title = "Invalid credentials")]
    InvalidCredentials(&'static str),

    /// The server takes no passwords: `auth.local_accounts` is off.
    #[error("local accounts are off on this server; sign in through its identity provider")]
    #[problem(status = 403, title = "Local accounts are off")]
    LocalAccountsOff,

    /// Too many failures from this account name or client address.
    #[error("too many failed attempts; retry later")]
    #[problem(status = 429, title = "Too many attempts")]
    Throttled {
        #[problem(headers)]
        headers: RetryAfter,
    },

    #[error(transparent)]
    #[problem(transparent)]
    Api(#[from] ApiError),
}

impl From<falcon_db::DbError> for SignInError {
    fn from(e: falcon_db::DbError) -> Self {
        Self::Api(e.into())
    }
}

const BAD_LOGIN: &str = "invalid username or password";

/// The keys a sign-in attempt counts against.
fn limit_keys(first: LimitKey) -> Vec<LimitKey> {
    let mut keys = vec![first];
    if let Some(ip) = RequestMeta::current().client_ip {
        keys.push(LimitKey::Client(ip));
    }
    keys
}

/// Admit `guess` against `keys`, or answer 429 when any is locked out.
///
/// The guess is counted as a failure when it is admitted, before its
/// secret is checked, so guesses in flight together never outnumber the
/// limit. It stays counted when it fails with wrong credentials (or is
/// cancelled), and is refunded on any other outcome.
pub(super) async fn guarded<T>(
    authn: &Authn,
    keys: &[LimitKey],
    guess: impl Future<Output = Result<T, SignInError>>,
) -> Result<T, SignInError> {
    let attempt = authn
        .limiter()
        .begin(keys, Instant::now())
        .map_err(|wait| SignInError::Throttled {
            headers: RetryAfter {
                retry_after: retry_seconds(wait),
            },
        })?;
    let outcome = guess.await;
    if !matches!(outcome, Err(SignInError::InvalidCredentials(_))) {
        authn.limiter().refund(attempt);
    }
    outcome
}

/// Whole seconds, rounded up and at least one.
fn retry_seconds(wait: Duration) -> u64 {
    wait.as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() > 0))
        .max(1)
}

/// The session cookie a sign-in sets, or the removal a sign-out sends.
pub(super) fn session_cookie(authn: &Authn, value: Option<(&str, Duration)>) -> Cookie {
    let mut cookie = match value {
        Some((v, ttl)) => Cookie::new(SESSION_COOKIE, v.to_owned()).max_age(ttl),
        None => Cookie::removal(SESSION_COOKIE),
    }
    .path("/")
    .http_only()
    .same_site(SameSite::Strict);
    if authn.settings().cookie_secure {
        cookie = cookie.secure();
    }
    cookie
}

/// Signs in with a local account's password and opens a session.
///
/// `transport = cookie` (the default) sets the HttpOnly `falcon_session`
/// cookie; `bearer` returns the session token in the body instead.
#[kynos::post("/auth/login")]
pub(crate) async fn login(
    Inject(api): Inject<Arc<ApiContext>>,
    Json(body): Json<Login>,
) -> Result<WithHeaders<Json<LoginSession>, SetCookieHeaders>, SignInError> {
    let authn = &api.auth;
    let settings = authn.settings();
    if settings.enforced && !settings.local_accounts {
        return Err(SignInError::LocalAccountsOff);
    }
    let name = body.username.trim().to_lowercase();
    let keys = limit_keys(LimitKey::User(name.clone()));
    let user = guarded(authn, &keys, check_login(&api, &name, body.password)).await?;
    authn.limiter().clear(&LimitKey::User(name));

    let transport = body.transport.unwrap_or_default();
    let (secret, session) = authn
        .open_session(
            &user,
            match transport {
                LoginTransport::Cookie => SessionTransport::Cookie,
                LoginTransport::Bearer => SessionTransport::Bearer,
            },
            settings.session_ttl,
        )
        .await?;
    write_audit(
        &api,
        format!("user:{}", user.id),
        "auth.login",
        "session",
        Some(session.id.to_string()),
        None,
    )
    .await;
    let mut cookies = SetCookieHeaders::default();
    let token = match transport {
        LoginTransport::Cookie => {
            cookies
                .cookies
                .push(session_cookie(authn, Some((&secret, settings.session_ttl))));
            None
        }
        LoginTransport::Bearer => Some(secret),
    };
    Ok(WithHeaders::new(
        Json(LoginSession {
            session_id: session.id.as_uuid(),
            expires_at: session.expires_at,
            token,
            user: Account::from(user),
        }),
        cookies,
    ))
}

/// The enabled account `name` and `password` identify. Every failure is
/// the same `InvalidCredentials`, after the same argon2id work, and is
/// audited.
async fn check_login(api: &ApiContext, name: &str, password: String) -> Result<User, SignInError> {
    let user = match normalize_username(name) {
        Ok(name) => api.repositories.users.get_by_username(&name).await?,
        Err(_) => None,
    };
    let hash = user.as_ref().and_then(|u| u.password_hash.clone());
    let verified = verify_password(password, hash).await;
    match user {
        Some(user) if verified && !user.disabled => Ok(user),
        other => {
            let mut details = serde_json::Map::new();
            details.insert(
                "username".into(),
                name.chars().take(64).collect::<String>().into(),
            );
            let actor = other.map_or_else(|| "anonymous".to_owned(), |u| format!("user:{}", u.id));
            write_audit(
                api,
                actor,
                "auth.login_failed",
                "session",
                None,
                Some(details),
            )
            .await;
            Err(SignInError::InvalidCredentials(BAD_LOGIN))
        }
    }
}

/// Ends the session this request was made with, and clears the cookie.
/// Any other credential is left as it is.
#[kynos::post("/auth/logout")]
pub(crate) async fn logout(
    Auth(caller): Auth<Caller>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<WithHeaders<NoContent, SetCookieHeaders>, ApiError> {
    let caller = principal(caller);
    if let CredentialKind::Session(id) = caller.credential {
        api.repositories.sessions.delete(id).await?;
        super::record_audit(
            &api,
            &caller,
            "auth.logout",
            "session",
            Some(id.to_string()),
        )
        .await;
    }
    Ok(WithHeaders::new(
        NoContent,
        SetCookieHeaders {
            cookies: vec![session_cookie(&api.auth, None)],
        },
    ))
}

/// Whether first-run setup is still open: no account exists yet.
#[kynos::get("/setup")]
pub(crate) async fn setup_status(
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<SetupStatus>, ApiError> {
    let required = api.auth.setup_allowed() && api.repositories.users.count().await? == 0;
    Ok(Json(SetupStatus { required }))
}

/// Creates the first admin with the one-time token the server logged at
/// startup; where several share a database, any of theirs. Closed (409) once
/// any account exists, including one `falcon admin create` made.
#[kynos::post("/setup")]
pub(crate) async fn setup(
    Inject(api): Inject<Arc<ApiContext>>,
    Json(body): Json<Setup>,
) -> Result<Created<Json<Account>>, SignInError> {
    // Per client only: a shared key would let any client lock setup for
    // everyone, and a 256-bit token needs no global bound. The shared key
    // stands in only where no client address is known.
    let keys = match RequestMeta::current().client_ip {
        Some(ip) => vec![LimitKey::Client(ip)],
        None => vec![LimitKey::Unknown],
    };
    guarded(&api.auth, &keys, create_first_admin(&api, body)).await
}

const BAD_SETUP_TOKEN: &str = "invalid setup token";

fn setup_complete() -> SignInError {
    ApiError::Conflict("setup is complete: an account exists".into()).into()
}

async fn create_first_admin(
    api: &ApiContext,
    body: Setup,
) -> Result<Created<Json<Account>>, SignInError> {
    if api.repositories.users.count().await? > 0 {
        return Err(setup_complete());
    }
    if !api.auth.setup_allowed() {
        return Err(ApiError::Conflict("setup is not open on this server".into()).into());
    }
    // Known by its digest alone, so timing reveals nothing about a token.
    let token = secret_digest(body.setup_token.trim());
    if !api.repositories.setup_tokens.is_issued(&token).await? {
        write_audit(api, "anonymous".into(), "setup.failed", "user", None, None).await;
        return Err(SignInError::InvalidCredentials(BAD_SETUP_TOKEN));
    }
    let username =
        normalize_username(&body.username).map_err(|m| ApiError::BadRequest(m.into()))?;
    validate_password(&body.password).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let hash = hash_password(body.password)
        .await
        .map_err(|e| ApiError::internal("hashing a password", &e))?;
    let now = Timestamp::now();
    let user = User {
        id: UserId::new(),
        username,
        display_name: None,
        password_hash: Some(hash),
        role: Role::Admin,
        all_cameras: true,
        disabled: false,
        oidc: None,
        created_at: now,
        updated_at: now,
    };
    // Judged again as the account is created: another setup, on this server
    // or another, may have come first.
    match api.repositories.setup_tokens.redeem(&token, &user).await? {
        Redeemed::Done => {}
        Redeemed::AccountExists => return Err(setup_complete()),
        Redeemed::UnknownToken => {
            return Err(SignInError::InvalidCredentials(BAD_SETUP_TOKEN));
        }
    }
    let actor = Principal {
        user_id: Some(user.id),
        username: user.username.clone(),
        role: Role::Admin,
        permissions: Permission::of_role(Role::Admin),
        cameras: CameraAccess::All,
        credential: CredentialKind::Development,
    };
    super::record_audit(
        api,
        &actor,
        "setup.complete",
        "user",
        Some(user.id.to_string()),
    )
    .await;
    let location = super::users::location(user.id)?;
    Ok(Created::at(location, Json(Account::from(user))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_rounds_up_to_whole_seconds() {
        assert_eq!(retry_seconds(Duration::from_millis(1)), 1);
        assert_eq!(retry_seconds(Duration::from_secs(0)), 1);
        assert_eq!(retry_seconds(Duration::from_millis(2_001)), 3);
        assert_eq!(retry_seconds(Duration::from_secs(60)), 60);
    }
}
