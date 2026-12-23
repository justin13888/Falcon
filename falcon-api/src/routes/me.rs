//! `/api/me`: the caller, its password, its sessions and its API tokens.
//!
//! Every operation here acts on the caller's own account, whatever its
//! role. Minting a token and changing the password need a sign-in session:
//! an API token cannot mint another or take over its owner's password.

use std::collections::BTreeSet;
use std::sync::Arc;

use falcon_core::{ApiTokenId, SessionId, UserId};
use falcon_db::{ApiToken, SessionTransport, UserChanges};
use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use super::auth::{SignInError, guarded};
use super::record_audit;
use super::users::new_password_hash;
use crate::auth::{
    CredentialKind, LimitKey, Permission, Principal, SecretKind, generate_secret, secret_digest,
    verify_password,
};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Caller, principal};
use crate::types::{
    ApiTokenInfo, ChangePassword, CreateApiToken, CreatedApiToken, LoginTransport, Me, SessionInfo,
};

/// The longest API token name, in characters.
const MAX_TOKEN_NAME: usize = 64;

/// What `/me/sessions/{session_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct SessionPath {
    pub session_id: Uuid,
}

/// What `/me/tokens/{token_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct TokenPath {
    pub token_id: Uuid,
}

/// The caller's account id; the development principal has none.
pub(crate) fn account(caller: &Principal) -> Result<UserId, ApiError> {
    caller
        .user_id
        .ok_or_else(|| ApiError::Forbidden("the development principal has no account".into()))
}

/// Refuse anything but a sign-in session.
fn require_session(caller: &Principal, what: &str) -> Result<(), ApiError> {
    match caller.credential {
        CredentialKind::Session(_) => Ok(()),
        _ => Err(ApiError::Forbidden(format!(
            "{what} needs a sign-in session, not an API or OIDC token"
        ))),
    }
}

/// The authenticated caller: its account, what its credential may do, and
/// the cameras it may see.
#[kynos::get("/me")]
pub(crate) async fn me(Auth(caller): Auth<Caller>) -> Json<Me> {
    Json(Me::from(principal(caller)))
}

/// Changes the caller's password and signs it out everywhere, this
/// session included.
#[kynos::put("/me/password")]
pub(crate) async fn change_password(
    Auth(caller): Auth<Caller>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(body): Json<ChangePassword>,
) -> Result<NoContent, SignInError> {
    let caller = principal(caller);
    require_session(&caller, "changing the password")?;
    let id = account(&caller)?;
    let keys = [LimitKey::User(caller.username.clone())];
    let current = body.current_password;
    guarded(&api.auth, &keys, async {
        let user = api
            .repositories
            .users
            .get(id)
            .await?
            .ok_or_else(|| ApiError::NotFound("user not found".into()))?;
        if user.password_hash.is_none() {
            return Err(ApiError::BadRequest("this account signs in through OIDC".into()).into());
        }
        if !verify_password(current, user.password_hash.clone()).await {
            return Err(SignInError::InvalidCredentials("current password is wrong"));
        }
        Ok(())
    })
    .await?;
    // Only the hash: an admin's disable or role change made since the read
    // above must survive this write.
    let changes = UserChanges {
        password_hash: Some(new_password_hash(body.new_password).await?),
        ..UserChanges::default()
    };
    api.repositories
        .users
        .update(id, &changes, Timestamp::now())
        .await?;
    api.repositories.sessions.delete_for_user(id).await?;
    record_audit(
        &api,
        &caller,
        "password.change",
        "user",
        Some(id.to_string()),
    )
    .await;
    Ok(NoContent)
}

/// Lists the caller's sign-in sessions, newest first.
#[kynos::get("/me/sessions")]
pub(crate) async fn list_my_sessions(
    Auth(caller): Auth<Caller>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<Vec<SessionInfo>>, ApiError> {
    let caller = principal(caller);
    let id = account(&caller)?;
    let current = match caller.credential {
        CredentialKind::Session(s) => Some(s),
        _ => None,
    };
    let now = Timestamp::now();
    let rows = api.repositories.sessions.list_for_user(id).await?;
    Ok(Json(
        rows.into_iter()
            .filter(|s| s.expires_at > now)
            .map(|s| SessionInfo {
                id: s.id.as_uuid(),
                transport: match s.transport {
                    SessionTransport::Cookie => LoginTransport::Cookie,
                    SessionTransport::Bearer => LoginTransport::Bearer,
                },
                created_at: s.created_at,
                expires_at: s.expires_at,
                current: current == Some(s.id),
            })
            .collect(),
    ))
}

/// Ends one of the caller's sessions.
#[kynos::delete("/me/sessions/{session_id}")]
pub(crate) async fn revoke_my_session(
    Auth(caller): Auth<Caller>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<SessionPath>,
) -> Result<NoContent, ApiError> {
    let caller = principal(caller);
    let id = account(&caller)?;
    let session = SessionId::from(path.session_id);
    let owned = api
        .repositories
        .sessions
        .list_for_user(id)
        .await?
        .iter()
        .any(|s| s.id == session);
    if !owned {
        return Err(ApiError::NotFound("session not found".into()));
    }
    api.repositories.sessions.delete(session).await?;
    record_audit(
        &api,
        &caller,
        "session.delete",
        "session",
        Some(session.to_string()),
    )
    .await;
    Ok(NoContent)
}

/// Lists the caller's API tokens, newest first. Their secrets are never
/// shown again.
#[kynos::get("/me/tokens")]
pub(crate) async fn list_my_tokens(
    Auth(caller): Auth<Caller>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<Vec<ApiTokenInfo>>, ApiError> {
    let id = account(&principal(caller))?;
    let rows = api.repositories.api_tokens.list_for_user(id).await?;
    Ok(Json(rows.into_iter().map(ApiTokenInfo::from).collect()))
}

/// Mints an API token for the caller. Its scopes must be permissions the
/// caller's role holds, and stay capped by the role if it later shrinks.
/// The response shows the secret once.
#[kynos::post("/me/tokens")]
pub(crate) async fn create_my_token(
    Auth(caller): Auth<Caller>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(body): Json<CreateApiToken>,
) -> Result<Created<Json<CreatedApiToken>>, ApiError> {
    let caller = principal(caller);
    require_session(&caller, "minting an API token")?;
    let id = account(&caller)?;
    let name = body.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > MAX_TOKEN_NAME {
        return Err(ApiError::BadRequest(
            "token name must be 1 to 64 characters".into(),
        ));
    }
    let scopes: BTreeSet<Permission> = body.scopes.into_iter().map(Permission::from).collect();
    if scopes.is_empty() {
        return Err(ApiError::BadRequest(
            "a token needs at least one scope".into(),
        ));
    }
    if let Some(extra) = scopes.iter().find(|p| !caller.has(**p)) {
        return Err(ApiError::Forbidden(format!(
            "scope '{}' exceeds the caller's role",
            extra.as_str()
        )));
    }
    let now = Timestamp::now();
    if body.expires_at.is_some_and(|at| at <= now) {
        return Err(ApiError::BadRequest(
            "expires_at must be in the future".into(),
        ));
    }
    let secret = generate_secret(SecretKind::ApiToken);
    let token = ApiToken {
        id: ApiTokenId::new(),
        token_hash: secret_digest(&secret),
        user_id: id,
        name,
        scopes: scopes.iter().map(|p| p.as_str().to_owned()).collect(),
        created_at: now,
        expires_at: body.expires_at,
    };
    api.repositories.api_tokens.create(&token).await?;
    record_audit(
        &api,
        &caller,
        "token.create",
        "api_token",
        Some(token.id.to_string()),
    )
    .await;
    let location = format!(
        "{}{}",
        super::PREFIX,
        revoke_my_token::relative_uri(TokenPath {
            token_id: token.id.as_uuid(),
        })
    )
    .parse::<http::Uri>()
    .map_err(|e| ApiError::internal("token location", &e))?;
    Ok(Created::at(
        location,
        Json(CreatedApiToken {
            token: secret,
            api_token: ApiTokenInfo::from(token),
        }),
    ))
}

/// Revokes one of the caller's API tokens.
#[kynos::delete("/me/tokens/{token_id}")]
pub(crate) async fn revoke_my_token(
    Auth(caller): Auth<Caller>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<TokenPath>,
) -> Result<NoContent, ApiError> {
    let caller = principal(caller);
    let id = account(&caller)?;
    let token = ApiTokenId::from(path.token_id);
    match api.repositories.api_tokens.get(token).await? {
        Some(t) if t.user_id == id => {}
        _ => return Err(ApiError::NotFound("api token not found".into())),
    }
    api.repositories.api_tokens.delete(token).await?;
    record_audit(
        &api,
        &caller,
        "token.delete",
        "api_token",
        Some(token.to_string()),
    )
    .await;
    Ok(NoContent)
}
