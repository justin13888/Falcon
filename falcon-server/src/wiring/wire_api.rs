//! HTTP wiring: the REST API, HLS and UI on one router with its middleware,
//! the event journal the API's stream replays from, the ops listener with
//! the probes, and the main listener.

use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::response::{IntoResponse as _, Response};
use eyre::Context as _;
use falcon_api::{
    Api, ApiContext, AuthSettings, Authn, CameraLifecycle, CameraOwnership, EventSearcher,
    JournalFeed, OidcVerifier, OpsState, OwnershipProbe, Probes, SettingsLifecycle, SnapshotSource,
    StorageDisks, StreamKey, TokenVerifier, cors_layer, ops_router, readiness_probe,
    require_stream_access, resolve_client_ip, run_journal_writer, tail_journal, track_http_metrics,
    with_api,
};
use falcon_core::{
    AlertNotifier, AuthConfig, CameraStats, ClipExporter, EventBus, EventDescriptions, FaceMemory,
    FalconConfig, GracefulShutdown, MetricsHandle, ServerConfig, StillStore, spawn_supervised,
};
use falcon_db::Repositories;
use falcon_live::{ExportQueue, Exporter, HlsRegistry, QueueLimits};
use falcon_storage::{ChunkStore, CredentialSealer, Storage, StoreIdentities};
use falcon_vision::{FaceEnroller, FaceMatcher};
use tokio::task::JoinHandle;
use tower_http::classify::{ServerErrorsAsFailures, SharedClassifier};
use tower_http::trace::TraceLayer;
use tracing::{info, warn};
use url::Url;

use super::WiringError;
use crate::camera_registry::CameraRegistry;
use crate::cluster::Cluster;
use crate::cluster::relay::{Relay, relay_to_owner};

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
async fn stream_key(keys: &CredentialSealer) -> StreamKey {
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
    let handle = spawn_supervised("event-journal", shutdown.clone(), {
        let (bus, journal, feed) = (event_bus.clone(), repos.journal.clone(), feed.clone());
        let cancel = shutdown.child_token();
        // Subscribed now, so nothing published before the task first runs
        // is missed; a restart subscribes afresh.
        let mut first = Some(bus.subscribe());
        move || {
            run_journal_writer(
                first.take().unwrap_or_else(|| bus.subscribe()),
                journal.clone(),
                feed.clone(),
                cancel.clone(),
            )
        }
    });
    (feed, handle)
}

/// On one of several servers, put the events the others journal on `feed`
/// too, supervised (adr/0075).
pub(super) fn spawn_journal_tail(
    cluster: &Arc<Cluster>,
    feed: &JournalFeed,
    repos: &Repositories,
    shutdown: &GracefulShutdown,
) -> Option<JoinHandle<()>> {
    if !cluster.is_shared() {
        return None;
    }
    let (journal, feed) = (repos.journal.clone(), feed.clone());
    let (wake, seen) = (cluster.journaled(), Arc::default());
    let cancel = shutdown.child_token();
    Some(spawn_supervised(
        "journal-tail",
        shutdown.clone(),
        move || {
            tail_journal(
                journal.clone(),
                feed.clone(),
                wake.clone(),
                Arc::clone(&seen),
                cancel.clone(),
            )
        },
    ))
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
        repos.chunks.clone(),
        repos.segments.clone(),
        repos.recordings.clone(),
    );
    let queue = ExportQueue::new(exporter, repos.holds.clone(), QueueLimits::default());
    let handle = spawn_supervised("export-queue", shutdown.clone(), {
        let (queue, cancel) = (queue.clone(), shutdown.child_token());
        move || queue.clone().run(cancel.clone().cancelled_owned())
    });
    (queue, handle)
}

/// What the router is built over: the process's lasting handles and the
/// generation's models and cameras.
pub(super) struct RouterParts<'a> {
    pub(super) config: &'a FalconConfig,
    pub(super) probes: &'a Probes,
    pub(super) repos: Repositories,
    pub(super) storage: &'a Arc<dyn Storage>,
    pub(super) stores: StoreIdentities,
    pub(super) hls_registry: &'a HlsRegistry,
    pub(super) face_matcher: Arc<dyn FaceMatcher>,
    pub(super) face_enroller: Option<Arc<FaceEnroller>>,
    pub(super) face_memory: Arc<dyn FaceMemory>,
    pub(super) camera_registry: &'a Arc<CameraRegistry>,
    pub(super) cluster: &'a Arc<Cluster>,
    pub(super) camera_lifecycle: Arc<dyn CameraLifecycle>,
    pub(super) settings_lifecycle: Arc<dyn SettingsLifecycle>,
    pub(super) credentials: CredentialSealer,
    pub(super) authn: Authn,
    pub(super) journal_feed: JournalFeed,
    pub(super) exports: Arc<dyn ClipExporter>,
    pub(super) alerts: Arc<dyn AlertNotifier>,
    pub(super) camera_stats: CameraStats,
    pub(super) stills: Arc<dyn StillStore>,
    pub(super) snapshots: Arc<dyn SnapshotSource>,
    pub(super) descriptions: Arc<dyn EventDescriptions>,
    pub(super) event_search: Option<Arc<dyn EventSearcher>>,
    pub(super) disks: Option<StorageDisks>,
    /// The generation's scope: open event streams end when it does.
    pub(super) shutdown: &'a GracefulShutdown,
}

/// How this server stands with the cameras it is to record (adr/0076): the
/// ones it leases, or every stored one when it is alone. One of several that
/// lost touch with the database is not ready, whatever it runs.
pub(super) fn camera_ownership(
    repos: &Repositories,
    camera_registry: &Arc<CameraRegistry>,
    cluster: &Arc<Cluster>,
) -> OwnershipProbe {
    let cameras = repos.cameras.clone();
    let registry = camera_registry.clone();
    let cluster = cluster.clone();
    Arc::new(move || {
        let cameras = cameras.clone();
        let registry = registry.clone();
        let (current, leased) = {
            let share = cluster.share();
            (share.current, share.owned())
        };
        Box::pin(async move {
            if !current {
                return Err("this server holds no current camera leases".to_owned());
            }
            let any_expected = match leased {
                Some(leased) => leased > 0,
                None => !cameras
                    .list(1, 0)
                    .await
                    .map_err(|e| e.to_string())?
                    .is_empty(),
            };
            Ok(CameraOwnership {
                running: registry.running_count().await,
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
        stores,
        hls_registry,
        face_matcher,
        face_enroller,
        face_memory,
        camera_registry,
        cluster,
        camera_lifecycle,
        settings_lifecycle,
        credentials,
        authn,
        journal_feed,
        exports,
        alerts,
        camera_stats,
        stills,
        snapshots,
        descriptions,
        event_search,
        disks,
        shutdown,
    } = parts;
    let public_origin = resolve_public_origin(&config.server)?;
    // Readiness over the live dependency handles: the pool via the
    // repositories, object storage, the stores' identity, and camera
    // ownership; never the disk (adr/0076). Built before `repos` is moved into the API context.
    probes.set_readiness(readiness_probe(
        repos.clone(),
        storage.clone(),
        stores,
        camera_ownership(&repos, camera_registry, cluster),
    ));
    let context = ApiContext {
        auth: authn.clone(),
        repositories: repos,
        public_origin,
        matcher: face_matcher,
        enroller: face_enroller,
        face_memory,
        // Camera writes reconcile the camera after they commit, settings
        // writes rebuild the generation (adr/0046).
        camera_lifecycle,
        settings_lifecycle,
        talkback: Arc::new(crate::talk_backend::CameraTalkback::new(
            credentials.clone(),
            camera_registry.ingest().clone(),
        )),
        credentials,
        // WS-Discovery behind the admin-gated `POST /api/discovery`
        // (stream/onvif.md).
        discovery: Arc::new(crate::discovery_backend::OnvifDiscoveryBackend),
        camera_checker: Arc::new(crate::camera_check_backend::DoctorChecker::default()),
        feed: journal_feed,
        exports,
        // Test notifications go through the running engine (adr/0072).
        alerts,
        camera_stats,
        stills,
        snapshots,
        descriptions,
        event_search,
        disks,
        // Ends open event streams when the generation ends, so neither a
        // settings change nor the listener's graceful drain is held by a
        // connection that never finishes.
        shutdown: shutdown.child_token(),
    };
    let service =
        falcon_api::service(Api::new(context)).map_err(|e| eyre::eyre!("api router: {e}"))?;
    // The probes answer on the main listener too (the ops UI reads `/readyz`
    // same-origin), but `/metrics` exists only on the ops listener
    // (adr/0076), so these routes get no metrics handle.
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
    // Inside the client's resolution, which it passes on.
    let router = if cluster.is_shared() {
        let relay = Relay::new(cluster.clone())
            .map_err(|e| eyre::eyre!("the client for the other servers: {e}"))?;
        router.layer(axum::middleware::from_fn_with_state(relay, relay_to_owner))
    } else {
        router
    };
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
        .layer(request_tracing());
    Ok(router)
}

/// The main listener's request tracing.
fn request_tracing()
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
pub(super) async fn spawn_ops_listener(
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
    info!(bind = %ops_bind, "starting ops server (/metrics, /livez, /readyz, /startupz)");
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
pub(super) struct RouterSlot(Arc<parking_lot::RwLock<Option<Router>>>);

impl RouterSlot {
    /// Serve `router` from now on; `None` answers 503.
    pub(super) fn set(&self, router: Option<Router>) {
        *self.0.write() = router;
    }

    /// A router that hands every request to the current one.
    pub(super) fn router(&self) -> Router {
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
pub(super) async fn serve(
    config: &FalconConfig,
    slot: &RouterSlot,
    shutdown: &GracefulShutdown,
) -> eyre::Result<JoinHandle<()>> {
    info!(bind = %config.server.bind, "starting axum server");
    let listener = tokio::net::TcpListener::bind(&config.server.bind)
        .await
        .with_context(|| format!("bind {}", config.server.bind))?;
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod slot_tests {
    use super::*;

    fn get() -> http::Request<axum::body::Body> {
        http::Request::builder()
            .uri("/probe")
            .body(axum::body::Body::empty())
            .unwrap()
    }

    /// adr/0046: the listener answers 503 with `Retry-After` while the
    /// slot is empty, and serves whichever router it holds otherwise.
    #[tokio::test]
    async fn an_empty_slot_answers_retry_after() {
        let slot = RouterSlot::default();
        let router = slot.router();
        let res = tower::ServiceExt::oneshot(router.clone(), get())
            .await
            .unwrap();
        assert_eq!(res.status(), http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(res.headers()[http::header::RETRY_AFTER], "1");

        slot.set(Some(
            Router::new().route("/probe", axum::routing::get(|| async { "one" })),
        ));
        let res = tower::ServiceExt::oneshot(router.clone(), get())
            .await
            .unwrap();
        assert_eq!(res.status(), http::StatusCode::OK);

        slot.set(Some(
            Router::new().route("/probe", axum::routing::get(|| async { "two" })),
        ));
        let res = tower::ServiceExt::oneshot(router, get()).await.unwrap();
        let body = axum::body::to_bytes(res.into_body(), 64).await.unwrap();
        assert_eq!(&body[..], b"two");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod readiness_tests {
    use std::time::Duration;

    use falcon_api::CheckStatus;
    use falcon_core::ReplicaId;
    use testkit::{TestInfra, camera_record, synthetic_camera_config};

    use super::*;
    use crate::camera_registry::test_registry;

    /// One server of `cluster` on `infra`'s database, and what its `/readyz`
    /// makes of its cameras: `None`, or why it is not ready.
    struct Server<'a> {
        infra: &'a TestInfra,
        registry: Arc<CameraRegistry>,
        cluster: Arc<Cluster>,
    }

    impl<'a> Server<'a> {
        fn new(infra: &'a TestInfra, cluster: Arc<Cluster>) -> Self {
            Self {
                infra,
                registry: test_registry(infra, &GracefulShutdown::new(), None),
                cluster,
            }
        }

        fn sharing(infra: &'a TestInfra) -> Self {
            let leases = infra.repos.camera_leases.clone();
            let ttl = Duration::from_secs(60);
            Self::new(infra, Cluster::shared(leases, ReplicaId::new(), None, ttl))
        }

        async fn unready(&self) -> Option<String> {
            let TestInfra { repos, storage, .. } = self.infra;
            let ownership = camera_ownership(repos, &self.registry, &self.cluster);
            let stores = StoreIdentities::default();
            let probe = readiness_probe(repos.clone(), storage.clone(), stores, ownership);
            let report = probe().await;
            match report.checks["cameras"].clone() {
                CheckStatus::Ok => {
                    assert!(report.is_ready(), "{report:?}");
                    None
                }
                CheckStatus::Failed(why) => Some(why),
            }
        }
    }

    /// adr/0076: a server sharing the database is ready once it knows its
    /// place and runs what it holds a lease on. One with no camera of its
    /// own is ready, and one out of touch is not, whatever it runs.
    #[tokio::test]
    async fn readiness_asks_for_the_cameras_a_server_leases() {
        let infra = TestInfra::new().await.unwrap();
        let camera = synthetic_camera_config(falcon_core::CameraId::new());
        let record = camera_record(&camera);
        infra.repos.cameras.create_record(&record).await.unwrap();
        let (first, spare) = (Server::sharing(&infra), Server::sharing(&infra));

        let why = first.unready().await.unwrap();
        assert!(why.contains("no current camera leases"), "{why}");
        first.cluster.beat_now().await;
        assert!(first.cluster.share().owns(camera.id));
        let why = first.unready().await.unwrap();
        assert!(why.contains("runs none of the cameras"), "{why}");
        first.registry.start(&camera, 1).await.unwrap();
        assert_eq!(first.unready().await, None);

        // The one stored camera is taken.
        assert!(spare.unready().await.is_some(), "before its first beat");
        spare.cluster.beat_now().await;
        assert_eq!(spare.cluster.share().owned(), Some(0));
        assert_eq!(spare.unready().await, None);

        first.cluster.fence_now();
        assert_eq!(first.registry.running_count().await, 1);
        let why = first.unready().await.unwrap();
        assert!(why.contains("no current camera leases"), "{why}");
        first.cluster.beat_now().await;
        assert_eq!(first.unready().await, None);
        first.registry.stop_all().await;

        // Alone, every stored camera is its own to run.
        let alone = Server::new(&infra, Cluster::alone());
        assert!(alone.unready().await.is_some());
        infra.repos.cameras.delete(camera.id).await.unwrap();
        assert_eq!(alone.unready().await, None, "there is none to run");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod stream_token_tests {
    use std::path::Path;

    use falcon_core::{CameraId, KeyVaultConfig};
    use falcon_storage::{Envelope, MemoryDekStore, build_key_vault};
    use jiff::Timestamp;
    use tracing_subscriber::fmt::format::FmtSpan;

    use super::*;

    /// A process's own sealer, over its own data key store, on the master
    /// key in `path`.
    fn sealer(path: &Path) -> CredentialSealer {
        let vault = build_key_vault(&KeyVaultConfig::File { path: path.into() });
        CredentialSealer::new(Arc::new(Envelope::new(
            vault,
            Arc::new(MemoryDekStore::default()),
        )))
    }

    /// adr/0068: a replica, or this process after a restart, takes the
    /// tokens signed under the same master key, and only those.
    #[tokio::test]
    async fn stream_tokens_follow_the_master_key() {
        let dir = tempfile::tempdir().unwrap();
        let [ours, theirs] = [1, 2].map(|byte: u8| {
            let path = dir.path().join(format!("{byte}.key"));
            std::fs::write(&path, [byte; 32]).unwrap();
            path
        });
        let (camera, now) = (CameraId::new(), Timestamp::now());
        let (first, second) = (
            stream_key(&sealer(&ours)).await,
            stream_key(&sealer(&ours)).await,
        );
        for (signer, reader) in [(&first, &second), (&second, &first)] {
            let (token, _) = signer.issue(camera, now);
            assert_eq!(reader.verify(&token, camera, now), Ok(()));
        }
        let (token, _) = first.issue(camera, now);
        let foreign = stream_key(&sealer(&theirs)).await;
        assert!(foreign.verify(&token, camera, now).is_err());
        // The master key itself signs nothing.
        assert!(
            StreamKey::new(&[1; 32])
                .verify(&token, camera, now)
                .is_err()
        );
    }

    /// Without a master key each process signs with a key of its own.
    #[tokio::test]
    async fn without_a_master_key_tokens_are_the_process_s_own() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.key");
        let (camera, now) = (CameraId::new(), Timestamp::now());
        let (first, second) = (
            stream_key(&sealer(&missing)).await,
            stream_key(&sealer(&missing)).await,
        );
        let (token, _) = first.issue(camera, now);
        assert_eq!(first.verify(&token, camera, now), Ok(()));
        assert!(second.verify(&token, camera, now).is_err());
    }

    /// Everything the request tracing logs of a media request, at the most
    /// verbose level and for one that fails, names its path and no token.
    #[tokio::test]
    async fn request_logs_leave_out_the_stream_token() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_span_events(FmtSpan::FULL)
            .with_ansi(false)
            .with_writer(Arc::new(log.reopen().unwrap()))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let path = "/streams/0190a5c0-0000-7000-8000-000000000000/vod.m3u8";
        let router = Router::new()
            .route(
                path,
                axum::routing::get(|| async { http::StatusCode::INTERNAL_SERVER_ERROR }),
            )
            .layer(request_tracing());
        let request = http::Request::builder()
            .uri(format!("{path}?start=1&token=1900000000.the-mac"))
            .body(axum::body::Body::empty())
            .unwrap();
        tower::ServiceExt::oneshot(router, request).await.unwrap();

        let logged = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            logged.contains(path) && logged.contains("response failed"),
            "{logged}"
        );
        assert!(
            !logged.contains("token") && !logged.contains("the-mac"),
            "{logged}"
        );
    }
}
