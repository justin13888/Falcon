//! The public origin, authentication and first-run setup.

use std::sync::Arc;

use falcon_api::{AuthSettings, Authn, OidcSignIn, OidcVerifier, StreamKey, TokenVerifier};
use falcon_core::{FalconConfig, GracefulShutdown, ServerConfig, spawn_supervised};
use falcon_db::Repositories;
use falcon_storage::CredentialSealer;
use tokio::task::JoinHandle;
use tracing::{info, warn};
use url::Url;

use crate::wiring::WiringError;

/// Resolve the externally reachable origin used to materialize absolute URLs
/// (HLS playlists, share links).
///
/// An explicit `server.public_origin` always wins. Otherwise we fall back to
/// `http://{server.bind}` — but only for concrete loopback/routable binds. A
/// wildcard bind (`0.0.0.0` / `[::]`) has no client-usable host, so rather
/// than silently emitting `http://0.0.0.0:3000/…` URLs that no client can
/// reach, we fail startup with an actionable error naming
/// `server.public_origin`.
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

/// The credential resolver over the account store (adr/0103), and the task
/// that asks the OIDC issuer, where one is set, until it answers. An issuer
/// that is down holds up neither: only signing in there waits for it.
pub(in crate::wiring) async fn authenticator(
    config: &FalconConfig,
    keys: &CredentialSealer,
    repos: Repositories,
    shutdown: &GracefulShutdown,
) -> eyre::Result<(Authn, Option<JoinHandle<()>>)> {
    let (auth, server) = (&config.auth, &config.server);
    if auth.browser_client_id.is_some() {
        warn!(
            "auth.browser_client_id is no longer used and will be removed: the server signs in \
             now, as auth.client_id with auth.client_key or auth.client_secret"
        );
    }
    let mut oidc: Option<Arc<dyn TokenVerifier>> = None;
    let mut sign_in = None;
    let mut discovery = None;
    if auth.enabled && auth.oidc_enabled() {
        let verifier = OidcVerifier::from_config(auth).map_err(|e| eyre::eyre!("OIDC: {e}"))?;
        sign_in = OidcSignIn::from_config(auth, &verifier, &resolve_public_origin(server)?)
            .map_err(|e| eyre::eyre!("OIDC: {e}"))?;
        announce_client(sign_in.as_ref());
        discovery = Some(spawn_discovery(verifier.clone(), shutdown));
        oidc = Some(Arc::new(verifier));
    }
    // The cookie is `Secure` unless the configured origin is plain HTTP, so
    // a loopback development setup can still sign in.
    let cookie_secure = server
        .public_origin
        .as_ref()
        .is_none_or(|origin| origin.scheme() == "https");
    let settings = AuthSettings {
        enforced: auth.enabled,
        session_ttl: auth.session_ttl,
        oidc_session_ttl: auth.oidc_session_ttl,
        local_accounts: auth.local_accounts,
        cookie_secure,
        login_max_failures: auth.login_max_failures,
        login_window: auth.login_window,
        stream_key: stream_key(keys).await,
    };
    Ok((Authn::new(repos, settings, oidc, sign_in), discovery))
}

/// Say what to register at the issuer, which is where it is needed.
fn announce_client(sign_in: Option<&OidcSignIn>) {
    match sign_in {
        Some(client) => info!(
            redirect_uri = client.redirect_uri(),
            public_key = client.public_key(),
            "people sign in at the OIDC issuer; it needs to know this client"
        ),
        None => warn!(
            "auth.issuer is set without auth.client_id: its bearer tokens are accepted, but \
             nobody can sign in to the web app through it"
        ),
    }
}

fn spawn_discovery(verifier: OidcVerifier, shutdown: &GracefulShutdown) -> JoinHandle<()> {
    let stop = shutdown.child_token();
    spawn_supervised("oidc_discovery", shutdown.clone(), move || {
        let (verifier, stop) = (verifier.clone(), stop.clone());
        async move {
            tokio::select! {
                () = stop.cancelled() => return,
                () = verifier.discover() => {}
            }
            // Done; returning any earlier would have it started again.
            stop.cancelled().await;
        }
    })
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
        Err(e) => {
            warn!(error = %e, "could not issue a setup token; create the first admin with `falcon admin create`")
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use falcon_core::{AuthConfig, SecretSource};
    use testkit::{ConfigBuilder, TestInfra};

    use super::*;

    /// An issuer nobody answers for does not hold up startup, and a stop
    /// ends the asking. A credential that is missing here does hold it up.
    #[tokio::test]
    async fn an_issuer_that_is_down_does_not_stop_startup() {
        let infra = TestInfra::new().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        let mut config = ConfigBuilder::in_memory().build();
        config.auth = AuthConfig {
            issuer: Some(Url::parse("http://127.0.0.1:9").unwrap()),
            client_id: Some("falcon".to_owned()),
            client_key: Some(SecretSource::File { path: path.clone() }),
            ..AuthConfig::default()
        };
        let sealer = testkit::credential_sealer(None);
        let shutdown = GracefulShutdown::new();
        let start = || authenticator(&config, &sealer, infra.repos.clone(), &shutdown);

        assert!(start().await.is_err());
        std::fs::write(&path, testkit::ED_PRIVATE_KEY_PEM).unwrap();
        let (authn, discovery) = start().await.unwrap();
        assert!(authn.sign_in().is_some());
        shutdown.trigger();
        tokio::time::timeout(Duration::from_secs(5), discovery.unwrap())
            .await
            .unwrap()
            .unwrap();
    }
}
