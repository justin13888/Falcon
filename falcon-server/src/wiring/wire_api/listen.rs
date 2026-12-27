//! The listeners, and the slot that swaps the router they serve.

use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::response::{IntoResponse as _, Response};
use eyre::Context as _;
use falcon_api::{OpsState, Probes, ops_router};
use falcon_core::{FalconConfig, GracefulShutdown, MetricsHandle, spawn_supervised};
use tokio::task::JoinHandle;
use tower_http::classify::{ServerErrorsAsFailures, SharedClassifier};
use tower_http::trace::TraceLayer;
use tracing::info;

/// The main listener's request tracing.
pub(super) fn request_tracing()
-> TraceLayer<SharedClassifier<ServerErrorsAsFailures>, fn(&Request) -> tracing::Span> {
    TraceLayer::new_for_http().make_span_with(request_span)
}

/// The span of one request. It names the path and leaves out the query, which
/// may hold a stream token.
fn request_span(request: &Request) -> tracing::Span {
    tracing::debug_span!(
        "request",
        method = %request.method(),
        path = request.uri().path(),
        version = ?request.version(),
    )
}

/// Start the `ops-http` listener on `server.ops_bind`: `/metrics`, served
/// nowhere else, and the probes (adr/0076). Started first, before anything
/// else is wired, so `/startupz` and `/livez` answer through a slow boot.
pub(in crate::wiring) async fn spawn_ops_listener(
    config: &FalconConfig,
    metrics: MetricsHandle,
    probes: Probes,
    shutdown: &GracefulShutdown,
) -> eyre::Result<JoinHandle<()>> {
    // Supervised like every other long-running task: if it ends, it binds
    // the address again and serves on (adr/0054).
    let ops_bind = &config.server.ops_bind;
    let ops_router = ops_router(OpsState {
        probes,
        metrics: Some(metrics),
    })
    .layer(TraceLayer::new_for_http());
    let ops_listener = tokio::net::TcpListener::bind(ops_bind)
        .await
        .with_context(|| format!("bind {ops_bind} (server.ops_bind)"))?;
    // Logged once it listens, with the address it got: a port of 0 is any.
    let address = ops_listener.local_addr()?;
    info!(
        bind = %ops_bind,
        %address,
        "starting ops server (/metrics, /livez, /readyz, /startupz)"
    );
    let ops_shutdown = shutdown.clone();
    let mut bound = Some(ops_listener);
    let bind = ops_bind.clone();
    Ok(spawn_supervised("ops-http", shutdown.clone(), move || {
        let (listener, bind) = (bound.take(), bind.clone());
        let (router, drain) = (ops_router.clone(), ops_shutdown.clone());
        async move {
            let listener = match listener {
                Some(listener) => listener,
                None => tokio::net::TcpListener::bind(&bind).await?,
            };
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { drain.wait().await })
                .await
        }
    }))
}

/// The main listener's current router (adr/0046). The listener outlives
/// every runtime generation; while one is replaced the slot is empty and
/// each request answers 503 with `Retry-After: 1`.
#[derive(Clone, Default)]
pub(in crate::wiring) struct RouterSlot(Arc<parking_lot::RwLock<Option<Router>>>);

impl RouterSlot {
    /// Serve `router` from now on; `None` answers 503.
    pub(in crate::wiring) fn set(&self, router: Option<Router>) {
        *self.0.write() = router;
    }

    /// A router that hands every request to the current one.
    pub(in crate::wiring) fn router(&self) -> Router {
        let slot = self.clone();
        Router::new().fallback(move |request: Request| {
            let current = slot.0.read().clone();
            async move {
                match current {
                    Some(router) => {
                        let Ok(response) = tower::ServiceExt::oneshot(router, request).await;
                        response
                    }
                    None => swapping(),
                }
            }
        })
    }
}

/// The answer while the runtime is rebuilt on new settings.
fn swapping() -> Response {
    (
        http::StatusCode::SERVICE_UNAVAILABLE,
        [(http::header::RETRY_AFTER, "1")],
        "the server is applying new settings; retry shortly",
    )
        .into_response()
}

/// Bind `server.bind` and serve whatever `slot` holds until the shutdown
/// root fires. Binding happens here, so a taken port fails boot.
pub(in crate::wiring) async fn serve(
    config: &FalconConfig,
    slot: &RouterSlot,
    shutdown: &GracefulShutdown,
) -> eyre::Result<JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(&config.server.bind)
        .await
        .with_context(|| format!("bind {}", config.server.bind))?;
    let address = listener.local_addr()?;
    info!(bind = %config.server.bind, %address, "starting axum server");
    let router = slot.router();
    let drain = shutdown.clone();
    // `ConnectInfo<SocketAddr>` feeds the client-IP resolution; without it
    // no `ClientIp` extension is inserted and every downstream consumer
    // (auth-failure log, audit entries) omits the field.
    let mut bound = Some(listener);
    let bind = config.server.bind.clone();
    Ok(spawn_supervised("main-http", shutdown.clone(), move || {
        let (listener, bind) = (bound.take(), bind.clone());
        let (router, drain) = (router.clone(), drain.clone());
        async move {
            let listener = match listener {
                Some(listener) => listener,
                None => tokio::net::TcpListener::bind(&bind).await?,
            };
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async move { drain.wait().await })
            .await
        }
    }))
}
