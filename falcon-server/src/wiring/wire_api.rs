//! HTTP wiring: the GraphQL/HLS/UI router with its middleware, the split
//! ops listener, and the main listener.

use std::sync::Arc;

use axum::Router;
use eyre::Context as _;
use falcon_api::{
    ApiState, NoAuthVerifier, OidcVerifier, OpsState, ReadinessProbe, TokenVerifier, api_router,
    build_schema, cors_layer, ops_router, readiness_probe, refuse_foreign_requests,
    resolve_client_ip, track_http_metrics,
};
use falcon_core::{
    EventBus, FalconConfig, GracefulShutdown, MetricsHandle, ObservabilityGuard, ServerConfig,
    spawn_supervised_unit,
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
        // Not an error: a proxy may rewrite `Host` to an address the Host
        // check allows ([api/http] Host and Origin checks).
        if let Some(url::Host::Domain(host)) = origin.host()
            && !server.allows_host(host)
        {
            warn!(
                host,
                "server.public_origin names a host server.allowed_hosts does not list; \
                 requests that keep it as Host are refused with 403"
            );
        }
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
    let origin = Url::parse(&format!("http://{}", server.bind)).map_err(|e| {
        WiringError::PublicOrigin(format!(
            "server.public_origin is unset and the fallback `http://{}` is not a valid URL: {e}. \
             Set server.public_origin explicitly.",
            server.bind
        ))
    })?;
    info!(
        public_origin = %origin,
        "server.public_origin is unset; absolute URLs fall back to the bind address"
    );
    Ok(origin)
}

/// What the router is built over; consumed, because the GraphQL context
/// takes ownership of the repositories and the face matcher.
pub(super) struct RouterParts<'a> {
    pub(super) config: &'a FalconConfig,
    pub(super) guard: &'a ObservabilityGuard,
    pub(super) repos: Repositories,
    pub(super) storage: &'a Arc<dyn Storage>,
    pub(super) disk_monitor: Option<Arc<DiskMonitor>>,
    pub(super) event_bus: &'a Arc<dyn EventBus>,
    pub(super) hls_registry: &'a HlsRegistry,
    pub(super) face_matcher: Arc<dyn FaceMatcher>,
    pub(super) camera_registry: &'a Arc<CameraRegistry>,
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
        event_bus,
        hls_registry,
        face_matcher,
        camera_registry,
    } = parts;
    // GraphQL + HLS + health + metrics router.
    let public_origin = resolve_public_origin(&config.server)?;
    // Readiness probe over the live dependency handles (pool via the
    // repositories, object storage, disk watermark). Built before `repos` is
    // moved into the GraphQL context ([api/http] readiness Design).
    let readiness = readiness_probe(repos.clone(), storage.clone(), disk_monitor);
    let gctx = falcon_api::GraphQLContext {
        repositories: repos,
        event_bus: event_bus.clone(),
        hls_registry: hls_registry.clone(),
        public_origin,
        matcher: face_matcher,
        // The camera mutations drive the runtime registry after their DB
        // writes commit ([server/wiring] runtime lifecycle).
        camera_lifecycle: Arc::new(crate::camera_registry::RegistryCameraLifecycle::new(
            camera_registry.clone(),
        )),
        // PTZ over the ONVIF client, endpoint-mapped from
        // `cameras.*.onvif_url` (api/graphql.md PTZ, stream/onvif.md D7).
        ptz: Arc::new(crate::ptz::OnvifPtzBackend::from_config(config)),
        // WS-Discovery behind the admin-gated `discoverCameras` query
        // (api/graphql.md discovery, stream/onvif.md).
        discovery: Arc::new(crate::discovery_backend::OnvifDiscoveryBackend),
        // The config file's zone lists, snapshotted for the `Camera.zones`
        // fallback when no `zones_json` override exists (api/graphql.md
        // zone surface; config is immutable per process, configuration.md
        // A1).
        config_zones: Arc::new(
            config
                .cameras
                .values()
                .map(|c| (c.id, c.zones.clone()))
                .collect(),
        ),
    };
    let schema = build_schema().data(gctx).finish();
    let verifier: Arc<dyn TokenVerifier> = if config.auth.enabled {
        Arc::new(
            OidcVerifier::from_config(&config.auth)
                .await
                .map_err(|e| eyre::eyre!("oidc verifier init: {e}"))?,
        )
    } else {
        Arc::new(NoAuthVerifier)
    };
    #[cfg(not(feature = "dev-noauth"))]
    if !config.auth.enabled {
        eyre::bail!(
            "auth.enabled = false but the `dev-noauth` feature is not compiled in. \
             Refusing to start without auth."
        );
    }
    let dev_noauth = !config.auth.enabled;
    // With a split ops bind (`observability.metrics_bind`), `/metrics` exists
    // only on the ops listener: the main `ApiState` gets no metrics handle, so
    // `api_router` never mounts the route ([api/http] route table).
    let metrics = MetricsHandle::new(guard.metrics_handle());
    let split_ops = config.observability.metrics_bind.is_some();
    let api_state = ApiState {
        schema,
        verifier,
        metrics: if split_ops {
            None
        } else {
            Some(metrics.clone())
        },
        enable_playground: config.server.enable_playground,
        dev_noauth,
        readiness: Some(readiness.clone()),
    };
    // Middleware: an exact-origin CORS allowlist from `server.cors_allow_origins`
    // (empty ⇒ no CORS headers) and request tracing on every route
    // ([server/wiring] HTTP-middleware row, [api/http] CORS policy).
    let mut router: Router = api_router(api_state).merge(hls_registry.clone().router());
    // Ops UI mounted only when enabled — absent routes 404 (api/http.md D3).
    // The auth section feeds the shell's static PKCE configuration and the
    // issuer entries of the UI's Content-Security-Policy ([server/ops-ui]).
    if config.server.enable_ui {
        router = router.merge(crate::ui::ui_router(&config.auth));
    }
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
    // Host and Origin checks on every main-listener request (DNS rebinding,
    // cross-site requests, [api/http]). Outside the CORS layer, which answers
    // preflights itself, so preflights are checked too. The HTTP metrics sit
    // outside both, so refusals and CORS-answered preflights are counted
    // under their route label. The ops listener is not guarded.
    let router = router
        .layer(cors_layer(&config.server.cors_allow_origins))
        .layer(axum::middleware::from_fn_with_state(
            Arc::new(config.server.clone()),
            refuse_foreign_requests,
        ))
        .layer(axum::middleware::from_fn(track_http_metrics))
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
    info!(
        bind = %config.server.bind,
        allowed_hosts = ?config.server.allowed_hosts,
        "starting axum server"
    );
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
