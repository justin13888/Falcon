//! HTTP wiring: the REST API, HLS and UI on one router with its middleware,
//! the event journal the API's stream replays from, the ops listener with
//! the probes, and the main listener.

mod access;
mod journal;
mod listen;

use std::sync::Arc;

use axum::Router;
use falcon_api::{
    Api, ApiContext, Authn, CameraLifecycle, CameraOwnership, EventSearcher, JournalFeed, OpsState,
    OwnershipProbe, Probes, SettingsLifecycle, SnapshotSource, StorageDisks, cors_layer,
    ops_router, readiness_probe, require_stream_access, resolve_client_ip, track_http_metrics,
    with_api,
};
use falcon_core::{
    AlertNotifier, CameraStats, ClipExporter, EventDescriptions, FaceMemory, FalconConfig,
    GracefulShutdown, StillStore, spawn_supervised,
};
use falcon_db::Repositories;
use falcon_live::{ExportQueue, Exporter, HlsRegistry, QueueLimits};
use falcon_storage::{ChunkStore, CredentialSealer, Envelope, Storage, StoreIdentities};
use falcon_vision::{FaceEnroller, FaceMatcher};
use tokio::task::JoinHandle;

use crate::camera_registry::CameraRegistry;
use crate::cluster::Cluster;
use crate::cluster::exports::SharedExports;
use crate::cluster::relay::{Relay, relay_to_owner};
use crate::export_attestor::ExportAttestor;

pub(super) use access::{announce_setup, authenticator, resolve_public_origin};
pub(super) use journal::{spawn_event_journal, spawn_journal_tail};
use listen::request_tracing;
pub(super) use listen::{RouterSlot, serve, spawn_ops_listener};

/// The clip exporter, with its job worker supervised (adr/0042). The worker
/// stops when shutdown begins, abandoning a job in progress. One of several
/// servers also tells the others of its jobs (adr/0088).
pub(super) fn spawn_export_queue(
    media: &Arc<ChunkStore>,
    repos: &Repositories,
    envelope: &Arc<Envelope>,
    cluster: &Cluster,
    shutdown: &GracefulShutdown,
) -> (Arc<dyn ClipExporter>, Vec<JoinHandle<()>>) {
    let exporter = Exporter::new(
        media.clone(),
        repos.chunks.clone(),
        repos.segments.clone(),
        repos.recordings.clone(),
    )
    .attested_by(Arc::new(ExportAttestor::new(repos, envelope.clone())));
    let queue = ExportQueue::new(exporter, repos.holds.clone(), QueueLimits::default());
    let worker = spawn_supervised("export-queue", shutdown.clone(), {
        let (queue, cancel) = (queue.clone(), shutdown.child_token());
        move || queue.clone().run(cancel.clone().cancelled_owned())
    });
    let Some(me) = cluster.me() else {
        return (queue, vec![worker]);
    };
    let shared = SharedExports::new(queue, repos.export_jobs.clone(), me);
    let teller = spawn_supervised("export-jobs", shutdown.clone(), {
        let (shared, cancel) = (shared.clone(), shutdown.child_token());
        move || shared.clone().run(cancel.clone())
    });
    (shared, vec![worker, teller])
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
    pub(super) push: Arc<dyn falcon_core::PushServer>,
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
        push,
        camera_stats,
        stills,
        snapshots,
        descriptions,
        event_search,
        disks,
        shutdown,
    } = parts;
    let public_origin = resolve_public_origin(&config.server)?;
    let export_jobs = repos.export_jobs.clone();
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
        // WS-Discovery behind the admin-gated `POST /api/discovery`.
        discovery: Arc::new(crate::discovery_backend::OnvifDiscoveryBackend),
        camera_checker: Arc::new(crate::camera_check_backend::DoctorChecker::default()),
        feed: journal_feed,
        exports,
        // Test notifications go through the running engine (adr/0072).
        alerts,
        push,
        camera_stats,
        copies: falcon_api::Copies::default(),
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
    // Middleware: an exact-origin CORS allowlist from
    // `server.cors_allow_origins` (empty ⇒ no CORS headers) and request
    // tracing on every route. HLS takes the API's credentials and camera
    // grants (adr/0039).
    let hls = hls_registry
        .clone()
        .router()
        .layer(axum::middleware::from_fn_with_state(
            authn,
            require_stream_access,
        ));
    let mut router: Router = health.merge(hls);
    // Ops UI mounted only when enabled — absent routes 404. The auth section
    // feeds the shell's static PKCE configuration and the issuer entries of
    // the UI's Content-Security-Policy.
    if config.server.enable_ui {
        router = router.merge(crate::ui::ui_router(&config.auth));
    }
    // The REST API answers every request no route above matched, unknown
    // paths included (adr/0033).
    let router = with_api(router, service);
    // Client-IP resolution through the trusted-proxy allowlist
    // (`server.trusted_proxies`): every main-bind request gets a `ClientIp`
    // extension resolved from the connection's peer address and — only for
    // allowlisted peers — `X-Forwarded-For`. Load-time validation already
    // proved the entries parse, so a failure here is a bug. Inside the
    // client's resolution, which it passes on.
    let router = if cluster.is_shared() {
        let relay = Relay::new(cluster.clone(), export_jobs)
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod slot_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod readiness_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod stream_token_tests;
