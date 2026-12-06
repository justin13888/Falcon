//! HTTP wiring: the REST API, HLS and UI on one router with its middleware,
//! the event journal the API's stream replays from, the split ops listener,
//! and the main listener.

use std::sync::Arc;

use axum::Router;
use eyre::Context as _;
use falcon_api::{
    Api, ApiContext, AuthSettings, Authn, JournalFeed, OidcVerifier, OpsState, ReadinessProbe,
    TokenVerifier, cors_layer, ops_router, readiness_probe, require_stream_access,
    resolve_client_ip, run_journal_writer, track_http_metrics, with_api,
};
use falcon_core::{
    AuthConfig, EventBus, FalconConfig, GracefulShutdown, MetricsHandle, ObservabilityGuard,
    ServerConfig, spawn_supervised_unit,
};
use falcon_db::Repositories;
use falcon_live::HlsRegistry;
use falcon_storage::{DiskMonitor, Storage};
use falcon_vision::FaceMatcher;
use tokio::task::JoinHandle;
use tower_http::trace::TraceLayer;
use tracing::{info, warn};
use url::Url;

use super::WiringError;
use crate::camera_registry::CameraRegistry;

/// Resolve the externally reachable origin used to materialize absolute URLs
/// (HLS playlist `liveStream` query, share links).
///
/// An explicit `server.public_origin` always wins. Otherwise we fall back to
/// `http://{server.bind}` — but only for concrete loopback/routable binds. A
/// wildcard bind (`0.0.0.0` / `[::]`) has no client-usable host, so rather than
/// silently emitting `http://0.0.0.0:3000/…` URLs that no client can reach, we
/// fail startup with an actionable error naming `server.public_origin`
/// ([server/wiring](../../docs/server/wiring.md) Design).
pub(super) fn resolve_public_origin(server: &ServerConfig) -> Result<Url, WiringError> {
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
pub(super) async fn authenticator(
    auth: &AuthConfig,
    server: &ServerConfig,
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
    };
    Ok(Authn::new(repos, settings, oidc))
}

/// With no account yet, log the one-time setup token once, loudly: it is
/// the only way to create the first admin besides `falcon admin create`.
pub(super) async fn announce_setup(authn: &Authn) {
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

/// Journal every bus event, supervised, and return the feed the event
/// stream tails (adr/0033). The writer stops when shutdown begins.
pub(super) fn spawn_event_journal(
    event_bus: &Arc<dyn EventBus>,
    repos: &Repositories,
    shutdown: &GracefulShutdown,
) -> (JournalFeed, JoinHandle<()>) {
    let feed = JournalFeed::default();
    let handle = spawn_supervised_unit(
        "event-journal",
        shutdown.clone(),
        run_journal_writer(
            event_bus.subscribe(),
            repos.journal.clone(),
            feed.clone(),
            shutdown.child_token(),
        ),
    );
    (feed, handle)
}

/// What the router is built over; consumed, because the API context takes
/// ownership of the repositories and the face matcher.
pub(super) struct RouterParts<'a> {
    pub(super) config: &'a FalconConfig,
    pub(super) guard: &'a ObservabilityGuard,
    pub(super) repos: Repositories,
    pub(super) storage: &'a Arc<dyn Storage>,
    pub(super) disk_monitor: Option<Arc<DiskMonitor>>,
    pub(super) hls_registry: &'a HlsRegistry,
    pub(super) face_matcher: Arc<dyn FaceMatcher>,
    pub(super) camera_registry: &'a Arc<CameraRegistry>,
    pub(super) journal_feed: JournalFeed,
    pub(super) shutdown: &'a GracefulShutdown,
}

/// Build the main router, returning it with the metrics handle and the
/// readiness probe the ops listener reuses.
pub(super) async fn build_router(
    parts: RouterParts<'_>,
) -> eyre::Result<(Router, MetricsHandle, ReadinessProbe)> {
    let RouterParts {
        config,
        guard,
        repos,
        storage,
        disk_monitor,
        hls_registry,
        face_matcher,
        camera_registry,
        journal_feed,
        shutdown,
    } = parts;
    let public_origin = resolve_public_origin(&config.server)?;
    // Readiness probe over the live dependency handles (pool via the
    // repositories, object storage, disk watermark). Built before `repos` is
    // moved into the API context ([api/http] readiness Design).
    let readiness = readiness_probe(repos.clone(), storage.clone(), disk_monitor);
    #[cfg(not(feature = "dev-noauth"))]
    if !config.auth.enabled {
        eyre::bail!(
            "auth.enabled = false but the `dev-noauth` feature is not compiled in. \
             Refusing to start without auth."
        );
    }
    let authn = authenticator(&config.auth, &config.server, repos.clone()).await?;
    announce_setup(&authn).await;
    let context = ApiContext {
        auth: authn.clone(),
        repositories: repos,
        public_origin,
        matcher: face_matcher,
        // Camera writes drive the runtime registry after they commit
        // ([server/wiring] runtime lifecycle).
        camera_lifecycle: Arc::new(crate::camera_registry::RegistryCameraLifecycle::new(
            camera_registry.clone(),
        )),
        // WS-Discovery behind the admin-gated `POST /api/discovery`
        // (stream/onvif.md).
        discovery: Arc::new(crate::discovery_backend::OnvifDiscoveryBackend),
        // The config file's zone lists, snapshotted as a camera's zones when
        // no override is set (config is immutable per process,
        // configuration.md A1).
        config_zones: Arc::new(
            config
                .cameras
                .values()
                .map(|c| (c.id, c.zones.clone()))
                .collect(),
        ),
        // The config file's analysis masks, the same way (adr/0038).
        config_masks: Arc::new(
            config
                .cameras
                .values()
                .map(|c| (c.id, c.masks.clone()))
                .collect(),
        ),
        feed: journal_feed,
        // Ends open event streams when shutdown begins, so the listener's
        // graceful drain is not held by a connection that never finishes.
        shutdown: shutdown.child_token(),
    };
    let service =
        falcon_api::service(Api::new(context)).map_err(|e| eyre::eyre!("api router: {e}"))?;
    // With a split ops bind (`observability.metrics_bind`), `/metrics` exists
    // only on the ops listener, so the main listener's health routes are
    // built without a metrics handle ([api/http] route table).
    let metrics = MetricsHandle::new(guard.metrics_handle());
    let split_ops = config.observability.metrics_bind.is_some();
    let health = ops_router(OpsState {
        metrics: if split_ops {
            None
        } else {
            Some(metrics.clone())
        },
        readiness: Some(readiness.clone()),
    });
    // Middleware: an exact-origin CORS allowlist from `server.cors_allow_origins`
    // (empty ⇒ no CORS headers) and request tracing on every route
    // ([server/wiring] HTTP-middleware row, [api/http] CORS policy).
    // HLS takes the API's credentials and camera grants (adr/0039).
    let hls = hls_registry
        .clone()
        .router()
        .layer(axum::middleware::from_fn_with_state(
            authn,
            require_stream_access,
        ));
    let mut router: Router = health.merge(hls);
    // Ops UI mounted only when enabled — absent routes 404 (api/http.md D3).
    // The auth section feeds the shell's static PKCE configuration and the
    // issuer entries of the UI's Content-Security-Policy ([server/ops-ui]).
    if config.server.enable_ui {
        router = router.merge(crate::ui::ui_router(&config.auth));
    }
    // The REST API answers every request no route above matched, unknown
    // paths included (adr/0033).
    let router = with_api(router, service);
    // Client-IP resolution through the trusted-proxy allowlist
    // (`server.trusted_proxies`, [api/http]): every main-bind request gets a
    // `ClientIp` extension resolved from the connection's peer address and —
    // only for allowlisted peers — `X-Forwarded-For`. Load-time validation
    // already proved the entries parse, so a failure here is a bug.
    let trusted_proxies = Arc::new(
        config
            .server
            .trusted_proxy_networks()
            .map_err(|e| eyre::eyre!("server.trusted_proxies: {e}"))?,
    );
    let router = router
        .layer(axum::middleware::from_fn(track_http_metrics))
        .layer(cors_layer(&config.server.cors_allow_origins))
        .layer(axum::middleware::from_fn_with_state(
            trusted_proxies,
            resolve_client_ip,
        ))
        .layer(TraceLayer::new_for_http());
    Ok((router, metrics, readiness))
}

/// Start the `ops-http` listener when `observability.metrics_bind` splits
/// `/metrics` and `/health/*` onto their own bind.
pub(super) async fn spawn_ops_listener(
    config: &FalconConfig,
    metrics: MetricsHandle,
    readiness: ReadinessProbe,
    shutdown: &GracefulShutdown,
) -> eyre::Result<Option<JoinHandle<()>>> {
    // Ops listener: `/metrics` + `/health/*` on their own bind, supervised like
    // every other long-running task so its death trips process-wide shutdown.
    Ok(
        if let Some(ops_bind) = config.observability.metrics_bind.clone() {
            let ops_router = ops_router(OpsState {
                metrics: Some(metrics),
                readiness: Some(readiness),
            })
            .layer(TraceLayer::new_for_http());
            let ops_listener = tokio::net::TcpListener::bind(&ops_bind)
                .await
                .with_context(|| format!("bind {ops_bind} (observability.metrics_bind)"))?;
            info!(bind = %ops_bind, "starting ops server (/metrics, /health)");
            let ops_shutdown = shutdown.clone();
            Some(spawn_supervised_unit(
                "ops-http",
                shutdown.clone(),
                async move {
                    if let Err(e) = axum::serve(ops_listener, ops_router)
                        .with_graceful_shutdown(async move { ops_shutdown.wait().await })
                        .await
                    {
                        warn!(error = %e, "ops server exited with error");
                    }
                },
            ))
        } else {
            None
        },
    )
}

/// Serve `router` on `server.bind` until the shutdown root fires.
pub(super) async fn serve(
    config: &FalconConfig,
    router: Router,
    shutdown: &GracefulShutdown,
) -> eyre::Result<()> {
    info!(bind = %config.server.bind, "starting axum server");
    let listener = tokio::net::TcpListener::bind(&config.server.bind)
        .await
        .with_context(|| format!("bind {}", config.server.bind))?;
    // `ConnectInfo<SocketAddr>` feeds the client-IP resolution above; without
    // it no `ClientIp` extension is inserted and every downstream consumer
    // (auth-failure log, audit entries) omits the field.
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown({
        let shutdown = shutdown.clone();
        async move {
            shutdown.wait().await;
        }
    })
    .await?;
    Ok(())
}
