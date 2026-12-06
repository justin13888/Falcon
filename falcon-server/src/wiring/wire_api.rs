//! HTTP wiring: the REST API, HLS and UI on one router with its middleware,
//! the event journal the API's stream replays from, the ops listener with
//! the probes, and the main listener.

use std::sync::Arc;

use axum::Router;
use eyre::Context as _;
use falcon_api::{
    Api, ApiContext, AuthSettings, Authn, CameraOwnership, JournalFeed, OidcVerifier, OpsState,
    OwnershipProbe, Probes, TokenVerifier, cors_layer, ops_router, readiness_probe,
    require_stream_access, resolve_client_ip, run_journal_writer, track_http_metrics, with_api,
};
use falcon_core::{
    AlertNotifier, AuthConfig, ClipExporter, EventBus, FalconConfig, GracefulShutdown,
    MetricsHandle, ServerConfig, spawn_supervised_unit,
};
use falcon_db::Repositories;
use falcon_live::{ExportQueue, Exporter, HlsRegistry, QueueLimits};
use falcon_storage::{ChunkStore, Storage};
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

/// The clip exporter, with its job worker supervised (adr/0042). The worker
/// stops when shutdown begins, abandoning a job in progress.
pub(super) fn spawn_export_queue(
    media: &Arc<ChunkStore>,
    repos: &Repositories,
    shutdown: &GracefulShutdown,
) -> (Arc<ExportQueue>, JoinHandle<()>) {
    let exporter = Exporter::new(
        media.clone(),
        repos.segments.clone(),
        repos.recordings.clone(),
    );
    let queue = ExportQueue::new(exporter, QueueLimits::default());
    let handle = spawn_supervised_unit(
        "export-queue",
        shutdown.clone(),
        queue.clone().run(shutdown.child_token().cancelled_owned()),
    );
    (queue, handle)
}

/// What the router is built over; consumed, because the API context takes
/// ownership of the repositories and the face matcher.
pub(super) struct RouterParts<'a> {
    pub(super) config: &'a FalconConfig,
    pub(super) probes: &'a Probes,
    pub(super) repos: Repositories,
    pub(super) storage: &'a Arc<dyn Storage>,
    pub(super) hls_registry: &'a HlsRegistry,
    pub(super) face_matcher: Arc<dyn FaceMatcher>,
    pub(super) camera_registry: &'a Arc<CameraRegistry>,
    pub(super) journal_feed: JournalFeed,
    pub(super) exports: Arc<dyn ClipExporter>,
    pub(super) alerts: Arc<dyn AlertNotifier>,
    pub(super) shutdown: &'a GracefulShutdown,
}

/// This process's camera ownership: until per-camera leases exist
/// (adr/0007), it owns every camera it runs a chain for, and a camera row
/// is a camera that needs an owner.
pub(super) fn camera_ownership(
    repos: &Repositories,
    camera_registry: &Arc<CameraRegistry>,
) -> OwnershipProbe {
    let cameras = repos.cameras.clone();
    let registry = camera_registry.clone();
    Arc::new(move || {
        let cameras = cameras.clone();
        let registry = registry.clone();
        Box::pin(async move {
            let any_expected = !cameras
                .list(1, 0)
                .await
                .map_err(|e| e.to_string())?
                .is_empty();
            Ok(CameraOwnership {
                owned: registry.running_count().await,
                any_expected,
            })
        })
    })
}

/// Build the main router and install the readiness probe both listeners'
/// `/readyz` answers from.
pub(super) async fn build_router(parts: RouterParts<'_>) -> eyre::Result<Router> {
    let RouterParts {
        config,
        probes,
        repos,
        storage,
        hls_registry,
        face_matcher,
        camera_registry,
        journal_feed,
        exports,
        alerts,
        shutdown,
    } = parts;
    let public_origin = resolve_public_origin(&config.server)?;
    // Readiness over the live dependency handles: the pool via the
    // repositories, object storage, and camera ownership; never the disk
    // (adr/0017). Built before `repos` is moved into the API context.
    probes.set_readiness(readiness_probe(
        repos.clone(),
        storage.clone(),
        camera_ownership(&repos, camera_registry),
    ));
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
        // The config file's recording settings, the same way (adr/0044).
        config_recording: Arc::new(
            config
                .cameras
                .values()
                .map(|c| (c.id, c.recording.clone()))
                .collect(),
        ),
        feed: journal_feed,
        exports,
        // Test notifications go through the running engine (adr/0043).
        alerts,
        // Ends open event streams when shutdown begins, so the listener's
        // graceful drain is not held by a connection that never finishes.
        shutdown: shutdown.child_token(),
    };
    let service =
        falcon_api::service(Api::new(context)).map_err(|e| eyre::eyre!("api router: {e}"))?;
    // The probes answer on the main listener too (the ops UI reads `/readyz`
    // same-origin), but `/metrics` exists only on the ops listener
    // (adr/0017), so these routes get no metrics handle.
    let health = ops_router(OpsState {
        probes: probes.clone(),
        metrics: None,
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
    Ok(router)
}

/// Start the `ops-http` listener on `server.ops_bind`: `/metrics`, served
/// nowhere else, and the probes (adr/0017). Started first, before anything
/// else is wired, so `/startupz` and `/livez` answer through a slow boot.
pub(super) async fn spawn_ops_listener(
    config: &FalconConfig,
    metrics: MetricsHandle,
    probes: Probes,
    shutdown: &GracefulShutdown,
) -> eyre::Result<JoinHandle<()>> {
    // Supervised like every other long-running task, so its death trips
    // process-wide shutdown.
    let ops_bind = &config.server.ops_bind;
    let ops_router = ops_router(OpsState {
        probes,
        metrics: Some(metrics),
    })
    .layer(TraceLayer::new_for_http());
    let ops_listener = tokio::net::TcpListener::bind(ops_bind)
        .await
        .with_context(|| format!("bind {ops_bind} (server.ops_bind)"))?;
    info!(bind = %ops_bind, "starting ops server (/metrics, /livez, /readyz, /startupz)");
    let ops_shutdown = shutdown.clone();
    Ok(spawn_supervised_unit(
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
