//! The public origin, authentication and first-run setup.

use std::sync::Arc;

use falcon_api::{AuthSettings, Authn, OidcVerifier, StreamKey, TokenVerifier};
use falcon_core::{AuthConfig, ServerConfig};
use falcon_db::Repositories;
use falcon_storage::CredentialSealer;
use tracing::{info, warn};
use url::Url;

use crate::wiring::WiringError;

/// Resolve the externally reachable origin used to materialize absolute URLs
/// (HLS playlist `liveStream` query, share links).
///
/// An explicit `server.public_origin` always wins. Otherwise we fall back to
/// `http://{server.bind}` — but only for concrete loopback/routable binds. A
/// wildcard bind (`0.0.0.0` / `[::]`) has no client-usable host, so rather than
/// silently emitting `http://0.0.0.0:3000/…` URLs that no client can reach, we
/// fail startup with an actionable error naming `server.public_origin`
/// ([server/wiring](../../docs/server/wiring.md) Design).
pub(in crate::wiring) fn resolve_public_origin(server: &ServerConfig) -> Result<Url, WiringError> {
    if let Some(origin) = &server.public_origin {
        return Ok(origin.clone());
    }
    if let Ok(addr) = server.bind.parse::<std::net::SocketAddr>()
        && addr.ip().is_unspecified()
    {
        return Err(WiringError::PublicOrigin(format!(
            "server.public_origin is unset and server.bind = `{}` is a wildcard address \
             (0.0.0.0 / [::]); the http://{{bind}} fallback would be unusable by clients. \
             Set server.public_origin to the externally reachable origin.",
            server.bind
        )));
    }
    Url::parse(&format!("http://{}", server.bind)).map_err(|e| {
        WiringError::PublicOrigin(format!(
            "server.public_origin is unset and the fallback `http://{}` is not a valid URL: {e}. \
             Set server.public_origin explicitly.",
            server.bind
        ))
    })
}

/// The credential resolver over the account store (adr/0039): OIDC only
/// when `auth.issuer` and `auth.audience` are set, local accounts always.
pub(in crate::wiring) async fn authenticator(
    auth: &AuthConfig,
    server: &ServerConfig,
    keys: &CredentialSealer,
    repos: Repositories,
) -> eyre::Result<Authn> {
    let oidc: Option<Arc<dyn TokenVerifier>> = if auth.enabled && auth.oidc_enabled() {
        Some(Arc::new(
            OidcVerifier::from_config(auth)
                .await
                .map_err(|e| eyre::eyre!("oidc verifier init: {e}"))?,
        ))
    } else {
        None
    };
    // The cookie is `Secure` unless the configured origin is plain HTTP, so
    // a loopback development setup can still sign in.
    let cookie_secure = server
        .public_origin
        .as_ref()
        .is_none_or(|origin| origin.scheme() == "https");
    let settings = AuthSettings {
        enforced: auth.enabled,
        session_ttl: auth.session_ttl,
        cookie_secure,
        login_max_failures: auth.login_max_failures,
        login_window: auth.login_window,
        stream_key: stream_key(keys).await,
    };
    Ok(Authn::new(repos, settings, oidc))
}

/// What stream tokens are signed with (adr/0068): derived from the master
/// key, so every replica takes the others' tokens and a restart keeps the
/// ones a player holds.
pub(super) async fn stream_key(keys: &CredentialSealer) -> StreamKey {
    match keys.derive_key(b"falcon-stream-token-key-v1").await {
        Ok(key) => StreamKey::new(key.as_bytes()),
        Err(e) => {
            info!(reason = %e, "no master key: stream tokens last until this process restarts, \
                and other replicas refuse them");
            StreamKey::random()
        }
    }
}

/// With no account yet, log the one-time setup token once, loudly: it is
/// the only way to create the first admin besides `falcon admin create`.
pub(in crate::wiring) async fn announce_setup(authn: &Authn) {
    match authn.issue_setup_token().await {
        Ok(Some(token)) => warn!(
            setup_token = %token,
            "no account exists: create the first admin with POST /api/setup and this \
             one-time token, or run `falcon admin create`"
        ),
        Ok(None) => {}
        Err(e) => warn!(error = %e, "could not count accounts; first-run setup is closed"),
    }
}
