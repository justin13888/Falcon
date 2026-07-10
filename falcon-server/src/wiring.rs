//! Build the dependency graph and run the server until shutdown.

use std::sync::Arc;

use axum::Router;
use eyre::Context as _;
use falcon_api::{
    ApiState, NoAuthVerifier, OidcVerifier, TokenVerifier, api_router, build_schema, cors_layer,
    readiness_probe,
};
use falcon_core::{
    BroadcastEventBus, CameraConfig, EventBus, FalconConfig, GracefulShutdown, MetricsHandle,
    ObservabilityGuard, ServerConfig, WallClock, await_with_timeout, spawn_supervised,
    spawn_supervised_unit,
};
use falcon_cv::{
    ConstantDecoder, CosineFaceMatcher, DetectionScheduler, FaceMatcher, SchedulerConfig,
    SchedulerKeyframe, StubFaceDetector, StubFaceEmbedder, StubObjectDetector,
};
use falcon_db::{DbError, Pool, Repositories};
use falcon_storage::{
    ChaCha20Encryption, EncryptedStorage, OpendalStorage, RedundantStorage, Storage, StorageError,
    build_key_vault,
};
use falcon_stream::{
    AlwaysRecord, CameraIngest, CameraRetention, CameraSupervisor, ConcatSegmentMuxer,
    HlsAssembler, HlsRegistry, KeyframeBroadcaster, MotionGate, PayloadDeltaGate, Recorder,
    RecorderConfig, RetentionConfig, RetentionSweeper, RetinaCameraIngest, SupervisorConfig,
    SyntheticCameraIngest,
};
use futures::StreamExt as _;
use tower_http::trace::TraceLayer;
use tracing::{info, instrument, warn};
use url::Url;

use crate::signal;

/// Errors raised while assembling the server's runtime dependency graph
/// (storage backends, database). These are honest wiring failures — not the
/// config-file read errors that [`falcon_core::ConfigError::Read`] models.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WiringError {
    #[error("failed to build storage backend: {0}")]
    Storage(#[from] StorageError),
    #[error("failed to initialise database: {0}")]
    Database(#[from] DbError),
    #[error("{0}")]
    PublicOrigin(String),
}

/// Resolve the externally reachable origin used to materialize absolute URLs
/// (HLS playlist `liveStream` query, share links).
///
/// An explicit `server.public_origin` always wins. Otherwise we fall back to
/// `http://{server.bind}` — but only for concrete loopback/routable binds. A
/// wildcard bind (`0.0.0.0` / `[::]`) has no client-usable host, so rather than
/// silently emitting `http://0.0.0.0:3000/…` URLs that no client can reach, we
/// fail startup with an actionable error naming `server.public_origin`
/// ([server/wiring](../../docs/server/wiring.md) Design).
fn resolve_public_origin(server: &ServerConfig) -> Result<Url, WiringError> {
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

/// Payload-size delta (bytes) above which [`PayloadDeltaGate`] treats a frame
/// as motion. Keyframes are markedly larger than inter-frames, so this
/// threshold separates them in the synthetic / low-motion path. The
/// SSIM-grade gate is future work behind the same trait
/// ([stream/recording](../../docs/stream/recording.md) Design).
const MOTION_GATE_DELTA_BYTES: u32 = 512;

/// Interval between periodic face-matcher index refreshes — the safety net for
/// out-of-band enrollment DB edits (direct SQL, backup restores) that bypass
/// the GraphQL mutations (cv/face.md Design, [server/wiring] matrix). The
/// mutation-triggered refresh keeps the common enroll/delete path fresh within
/// milliseconds; this bound caps staleness for everything else.
const FACE_MATCHER_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Select a camera's motion gate from its `cameras.*.motion_gating` flag
/// ([stream/recording](../../docs/stream/recording.md) Design,
/// [server/wiring](../../docs/server/wiring.md) matrix): `true` selects the
/// `PayloadDeltaGate` stand-in, `false` the neutral `AlwaysRecord`. Pure so it
/// is unit-testable without standing up the whole camera chain.
fn select_motion_gate(motion_gating: bool) -> Arc<dyn MotionGate> {
    if motion_gating {
        Arc::new(PayloadDeltaGate::new(MOTION_GATE_DELTA_BYTES))
    } else {
        Arc::new(AlwaysRecord)
    }
}

/// Which ingest implementation a camera's URL selects
/// ([server/wiring](../../docs/server/wiring.md) matrix). Pure so the scheme
/// dispatch is unit-testable without opening any connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IngestKind {
    /// Production RTSP ingest (`rtsp://`).
    Retina,
    /// Synthetic dev/test ingest (any non-`rtsp` scheme).
    Synthetic,
}

fn select_ingest_kind(url: &Url) -> IngestKind {
    if url.scheme() == "rtsp" {
        IngestKind::Retina
    } else {
        IngestKind::Synthetic
    }
}

/// Build the camera's ingest per the selection matrix. `rtsp://` cameras get the
/// production `RetinaCameraIngest`; every other scheme (http/https dev/test
/// configs) gets the `SyntheticCameraIngest` with the pinned cadence.
fn build_camera_ingest(cam_cfg: &CameraConfig) -> Arc<dyn CameraIngest> {
    match select_ingest_kind(&cam_cfg.url) {
        IngestKind::Retina => Arc::new(RetinaCameraIngest::new(cam_cfg.id, cam_cfg)),
        IngestKind::Synthetic => Arc::new(
            SyntheticCameraIngest::new(cam_cfg.id)
                .with_keyframe_every(30)
                .with_frame_interval(std::time::Duration::from_millis(
                    (cam_cfg.segment_duration_seconds * 1000.0 / 30.0) as u64,
                )),
        ),
    }
}

/// Run the `serve` command end-to-end against `config`. Returns when the
/// graceful shutdown root fires.
#[instrument(skip_all)]
pub(crate) async fn run_server(
    config: FalconConfig,
    guard: ObservabilityGuard,
) -> eyre::Result<()> {
    let shutdown = GracefulShutdown::new();
    // Signal handler stops the server on Ctrl-C / SIGTERM. Supervised so that
    // an unexpected early exit (before it trips shutdown itself) still brings
    // the process down rather than leaving it deaf to signals.
    let _signal_handle = spawn_supervised_unit(
        "signal-handler",
        shutdown.clone(),
        signal::install(shutdown.clone()),
    );

    let pool = Pool::connect(&config.database)
        .await
        .map_err(WiringError::Database)?;
    if config.database.auto_migrate {
        pool.migrate().await.map_err(WiringError::Database)?;
    }
    let repos = Repositories::from_pool(pool.clone());

    // Storage backends.
    let storage = build_storage(&config).await?;

    // Event bus.
    let event_bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(2_048));

    // HLS registry and per-camera assemblers (bootstrapped from DB).
    let hls_registry = HlsRegistry::new();

    // CV: stub detector + matcher. Real ORT impls require model files in
    // `config.detection.model_path` etc; for the dev-noauth / synthetic-
    // ingest path we ship a no-op pipeline so the GraphQL surface still
    // sees events.
    let detector = Arc::new(StubObjectDetector::new(vec![]));
    let face_detector: Option<Arc<dyn falcon_cv::FaceDetector>> = if config.face.enabled {
        Some(Arc::new(StubFaceDetector { faces: vec![] }))
    } else {
        None
    };
    let face_embedder: Option<Arc<dyn falcon_cv::FaceEmbedder>> = if config.face.enabled {
        Some(Arc::new(StubFaceEmbedder::zeros(512)))
    } else {
        None
    };
    // Face matcher: a `CosineFaceMatcher` is built unconditionally so the
    // GraphQL `enrollFace` / `deleteFaceIdentity` mutations always have a handle
    // to `refresh()` after they commit (cv/face.md freshness contract). It is
    // only handed to the scheduler for live matching when `face.enabled`.
    let face_matcher: Arc<dyn FaceMatcher> = Arc::new(CosineFaceMatcher::new(
        repos.faces.clone(),
        config.face.match_threshold,
    ));
    if let Err(e) = face_matcher.refresh().await {
        warn!(error = %e, "face matcher initial refresh failed");
    }
    let scheduler_face_matcher: Option<Arc<dyn FaceMatcher>> = if config.face.enabled {
        Some(face_matcher.clone())
    } else {
        None
    };
    let clock = WallClock::shared();

    // Spawn per-camera supervisors + HLS assemblers + tee to keyframe bus.
    let keyframe_bus = Arc::new(KeyframeBroadcaster::new(128));
    let mut camera_handles = Vec::new();
    for (label, cam_cfg) in &config.cameras {
        let assembler = Arc::new(HlsAssembler::new(
            cam_cfg.id,
            storage.clone(),
            repos.segments.clone(),
            repos.recordings.clone(),
            cam_cfg.segment_duration_seconds.ceil() as u32,
            12,
        ));
        if let Err(e) = assembler.bootstrap().await {
            warn!(camera = %label, error = %e, "hls assembler bootstrap failed");
        }
        hls_registry.register(assembler.clone());

        // Subscribe to SegmentWritten events to keep the assembler current.
        let bus_sub = event_bus.subscribe();
        let asm = assembler.clone();
        let bus_cancel = shutdown.child_token();
        let bus_handle = spawn_supervised_unit("hls-bus-listener", shutdown.clone(), async move {
            tokio::pin!(bus_sub);
            loop {
                tokio::select! {
                    () = bus_cancel.cancelled() => break,
                    evt = bus_sub.next() => match evt {
                        Some(evt) => {
                            if let falcon_core::EventPayload::SegmentWritten(s) = &evt.payload {
                                asm.ingest_event(s);
                            }
                        }
                        None => break,
                    },
                }
            }
        });
        camera_handles.push(bus_handle);

        // Ingest source selected by URL scheme ([server/wiring] matrix):
        // `rtsp://` -> production `RetinaCameraIngest`; any other scheme
        // (http/https dev/test configs) -> `SyntheticCameraIngest`.
        let ingest = build_camera_ingest(cam_cfg);

        let muxer = Arc::new(ConcatSegmentMuxer);
        let motion = select_motion_gate(cam_cfg.motion_gating);
        let recorder = Arc::new(Recorder::new(
            RecorderConfig {
                target_segment_duration: std::time::Duration::from_secs_f32(
                    cam_cfg.segment_duration_seconds,
                ),
                ..RecorderConfig::defaults_for_camera(cam_cfg.id)
            },
            storage.clone(),
            muxer,
            motion,
            repos.segments.clone(),
            repos.recordings.clone(),
            event_bus.clone(),
        ));

        // Wrap the camera supervisor so we tee keyframes to the broadcaster
        // before they reach the recorder. We do this by wrapping the ingest:
        // the supervisor would normally call ingest.start() and pipe to
        // recorder.run; here we have the supervisor own the lifecycle.
        let supervisor = CameraSupervisor::new(
            SupervisorConfig {
                camera_id: cam_cfg.id,
                ..SupervisorConfig::default()
            },
            ingest,
            recorder,
            repos.cameras.clone(),
            event_bus.clone(),
            clock.clone(),
        );

        let cam_cancel = shutdown.child_token();
        let handle = spawn_supervised("camera-supervisor", shutdown.clone(), async move {
            supervisor.run(cam_cancel).await
        });
        camera_handles.push(handle);
    }

    // Retention sweeper: one supervised task iterating every configured
    // camera each tick, honoring that camera's own `retention_days`
    // (0 = keep forever). Disabled outright when every camera opts out
    // ([stream/retention](../../docs/stream/retention.md) Design).
    let retention_cameras: Vec<CameraRetention> = config
        .cameras
        .values()
        .map(|c| CameraRetention {
            camera_id: c.id,
            retention_days: c.retention_days,
        })
        .collect();
    let sweeper = RetentionSweeper::new(
        RetentionConfig::new(retention_cameras, std::time::Duration::from_secs(3600)),
        storage.clone(),
        repos.segments.clone(),
    );
    let sweep_cancel = shutdown.child_token();
    let sweep_handle = spawn_supervised("retention-sweeper", shutdown.clone(), async move {
        sweeper.run(sweep_cancel).await
    });

    // CV scheduler — consumes keyframes from the broadcaster.
    let scheduler = Arc::new(DetectionScheduler::new(
        SchedulerConfig {
            sample_interval: config.detection.interval,
            event_debounce: config.detection.event_debounce,
            min_confidence: config.detection.confidence_threshold,
            face_enabled: config.face.enabled,
            max_faces_per_frame: 8,
        },
        Arc::new(ConstantDecoder::default()),
        detector,
        face_detector,
        face_embedder,
        scheduler_face_matcher,
        repos.detections.clone(),
        repos.faces.clone(),
        event_bus.clone(),
        clock,
    ));
    let scheduler_for_task = scheduler.clone();
    let kf_bus_clone = keyframe_bus.clone();
    let cv_cancel = shutdown.child_token();
    let cv_handle = spawn_supervised("detection-scheduler", shutdown.clone(), async move {
        let stream = kf_bus_clone.subscribe();
        let mapped = stream.map(|notice| SchedulerKeyframe {
            camera_id: notice.camera_id,
            payload: notice.payload,
        });
        tokio::pin!(mapped);
        scheduler_for_task.run(&mut mapped, cv_cancel).await
    });

    // Face matcher periodic refresh: a supervised safety-net task that
    // reconciles the in-memory index with out-of-band DB edits (direct SQL,
    // restores) that bypass the enrollFace/deleteFaceIdentity mutations. The
    // interval is pinned at 60s (cv/face.md Design). Child-token `select!` so it
    // unwinds promptly on shutdown; its handle joins the drain set.
    let refresh_matcher = face_matcher.clone();
    let refresh_cancel = shutdown.child_token();
    let refresh_handle =
        spawn_supervised_unit("face-matcher-refresh", shutdown.clone(), async move {
            let mut interval = tokio::time::interval(FACE_MATCHER_REFRESH_INTERVAL);
            // Skip the immediate first tick: startup already refreshed once.
            interval.tick().await;
            loop {
                tokio::select! {
                    () = refresh_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        if let Err(e) = refresh_matcher.refresh().await {
                            warn!(error = %e, "periodic face matcher refresh failed");
                        }
                    }
                }
            }
        });

    // GraphQL + HLS + health + metrics router.
    let public_origin = resolve_public_origin(&config.server)?;
    // Readiness probe over the live dependency handles (pool via the
    // repositories, object storage). Built before `repos` is moved into the
    // GraphQL context ([api/http] readiness Design).
    let readiness = readiness_probe(repos.clone(), storage.clone());
    let gctx = falcon_api::GraphQLContext {
        repositories: repos,
        event_bus: event_bus.clone(),
        hls_registry: hls_registry.clone(),
        public_origin,
        matcher: face_matcher,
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
    let api_state = ApiState {
        schema,
        verifier,
        metrics: Some(MetricsHandle::new(guard.metrics_handle())),
        enable_playground: config.server.enable_playground,
        dev_noauth,
        readiness: Some(readiness),
    };
    // Middleware: an exact-origin CORS allowlist from `server.cors_allow_origins`
    // (empty ⇒ no CORS headers) and request tracing on every route
    // ([server/wiring] HTTP-middleware row, [api/http] CORS policy).
    let router: Router = api_router(api_state)
        .merge(hls_registry.router())
        .layer(cors_layer(&config.server.cors_allow_origins))
        .layer(TraceLayer::new_for_http());

    info!(bind = %config.server.bind, "starting axum server");
    let listener = tokio::net::TcpListener::bind(&config.server.bind)
        .await
        .with_context(|| format!("bind {}", config.server.bind))?;
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown.wait().await;
        })
        .await?;

    // Drain the supervised long-running tasks with a bounded deadline
    // ([core/shutdown] `await_with_timeout`): after the root token has fired,
    // wait up to 30s for the camera supervisors, HLS bus-listeners, retention
    // sweeper, CV scheduler, and face-matcher refresh to unwind. Stragglers are
    // reported, not
    // aborted — the container runtime's SIGKILL is the hard deadline.
    let mut handles = camera_handles;
    handles.push(sweep_handle);
    handles.push(cv_handle);
    handles.push(refresh_handle);
    let pending = await_with_timeout(handles, std::time::Duration::from_secs(30)).await;
    if pending > 0 {
        warn!(
            pending,
            "some supervised tasks did not drain before the deadline"
        );
    }
    // The keyframe broadcaster + tee_keyframes are wired up in Phase 9 when
    // the retina ingest path is in place; for the synthetic path the CV
    // scheduler simply doesn't see keyframes (it gets none from this side).
    let _ = keyframe_bus;
    drop(guard);
    Ok(())
}

type SecretResolver = Box<dyn Fn(&str) -> Option<String>>;

async fn build_storage(config: &FalconConfig) -> Result<Arc<dyn Storage>, WiringError> {
    let resolver: SecretResolver = Box::new(|name: &str| std::env::var(name).ok());
    let primary = OpendalStorage::from_config(&config.storage.primary, resolver.as_ref())?;
    let mut fallbacks: Vec<Arc<dyn Storage>> = Vec::new();
    for cfg in &config.storage.fallbacks {
        fallbacks.push(Arc::new(OpendalStorage::from_config(
            cfg,
            resolver.as_ref(),
        )?));
    }
    let mut replicas: Vec<Arc<dyn Storage>> = Vec::new();
    for cfg in &config.storage.replicas {
        replicas.push(Arc::new(OpendalStorage::from_config(
            cfg,
            resolver.as_ref(),
        )?));
    }
    let base: Arc<dyn Storage> = if fallbacks.is_empty() && replicas.is_empty() {
        Arc::new(primary)
    } else {
        Arc::new(RedundantStorage::new(
            Arc::new(primary) as Arc<dyn Storage>,
            fallbacks,
            replicas,
            config.storage.fallback_budget,
        ))
    };
    if config.storage.encryption.enabled {
        let vault = build_key_vault(&config.storage.encryption.key_vault);
        let enc = Arc::new(ChaCha20Encryption::new(vault));
        Ok(Arc::new(EncryptedStorage::new(base, enc)) as Arc<dyn Storage>)
    } else {
        Ok(base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mirrors the wiring pattern: a long-running task that exits early (a
    /// dead retention sweeper / CV scheduler) must trip the shared root token
    /// so the whole process winds down rather than running half-alive
    /// ([architecture] D5, [core/shutdown] D1).
    #[tokio::test]
    async fn dead_supervised_task_trips_root_token() {
        let shutdown = GracefulShutdown::new();
        let handle = spawn_supervised("sweeper-like", shutdown.clone(), async {
            Err::<(), &str>("sweeper died")
        });
        let _ = handle.await;
        assert!(
            shutdown.is_shutting_down(),
            "a supervised task exit must trip the root token"
        );
    }

    /// Mirrors the post-serve drain: supervised tasks that honor their child
    /// token unwind promptly once the root fires, so `await_with_timeout`
    /// reports zero pending well inside the 30s deadline.
    #[tokio::test]
    async fn drain_joins_cancellation_aware_tasks_within_timeout() {
        let shutdown = GracefulShutdown::new();
        let mut handles = Vec::new();
        for _ in 0..3 {
            let token = shutdown.child_token();
            handles.push(spawn_supervised_unit(
                "worker",
                shutdown.clone(),
                async move {
                    token.cancelled().await;
                },
            ));
        }
        shutdown.trigger();
        let pending = await_with_timeout(handles, std::time::Duration::from_secs(30)).await;
        assert_eq!(pending, 0, "cancellation-aware tasks must drain in time");
    }

    #[test]
    fn storage_failure_maps_to_wiring_error_without_fabricated_path() {
        let storage_err = StorageError::InvalidKey {
            key: "s3://oops".into(),
            reason: "bad key",
        };
        let wiring: WiringError = storage_err.into();
        assert!(matches!(wiring, WiringError::Storage(_)));
        let msg = wiring.to_string();
        assert!(msg.starts_with("failed to build storage backend:"), "{msg}");
        // The old code fabricated a file path like "storage.primary"; the
        // honest error must not pretend a config file was read.
        assert!(!msg.contains("storage.primary"), "{msg}");
        assert!(!msg.contains("read configuration file"), "{msg}");
    }

    fn server_config(bind: &str, public_origin: Option<&str>) -> ServerConfig {
        ServerConfig {
            bind: bind.to_string(),
            public_origin: public_origin.map(|s| Url::parse(s).expect("valid test URL")),
            ..ServerConfig::default()
        }
    }

    #[test]
    fn wildcard_bind_without_public_origin_errors_naming_the_key() {
        // Default bind is the wildcard `0.0.0.0:3000`; with no public_origin the
        // http://{bind} fallback is unusable, so startup must refuse with a
        // message naming `server.public_origin`.
        let cfg = server_config("0.0.0.0:3000", None);
        let err = resolve_public_origin(&cfg).expect_err("wildcard bind must error");
        assert!(matches!(err, WiringError::PublicOrigin(_)));
        let msg = err.to_string();
        assert!(msg.contains("server.public_origin"), "{msg}");
        assert!(msg.contains("0.0.0.0:3000"), "{msg}");
    }

    #[test]
    fn ipv6_wildcard_bind_without_public_origin_errors() {
        let cfg = server_config("[::]:3000", None);
        let err = resolve_public_origin(&cfg).expect_err("ipv6 wildcard bind must error");
        assert!(matches!(err, WiringError::PublicOrigin(_)));
        assert!(err.to_string().contains("server.public_origin"), "{err}");
    }

    #[test]
    fn loopback_bind_without_public_origin_falls_back_to_http_bind() {
        let cfg = server_config("127.0.0.1:3000", None);
        let origin = resolve_public_origin(&cfg).expect("loopback fallback must succeed");
        assert_eq!(origin.as_str(), "http://127.0.0.1:3000/");
    }

    #[test]
    fn explicit_public_origin_always_wins_even_for_wildcard_bind() {
        let cfg = server_config("0.0.0.0:3000", Some("https://falcon.example.com"));
        let origin = resolve_public_origin(&cfg).expect("explicit origin must win");
        assert_eq!(origin.as_str(), "https://falcon.example.com/");
    }

    #[test]
    fn motion_gating_on_selects_payload_delta_gate() {
        // `cameras.*.motion_gating = true` must select the PayloadDeltaGate
        // stand-in ([stream/recording] Design, [server/wiring] matrix).
        assert_eq!(select_motion_gate(true).name(), "payload_delta");
    }

    #[test]
    fn motion_gating_off_selects_always_record() {
        // `false` selects the neutral gate, so recording is unconditional.
        assert_eq!(select_motion_gate(false).name(), "always_record");
    }

    #[test]
    fn rtsp_scheme_selects_retina_ingest() {
        // `cameras.*.url` with an `rtsp://` scheme selects the production ingest
        // ([server/wiring] matrix, Camera ingest row).
        let url = Url::parse("rtsp://cam.example/stream").unwrap();
        assert_eq!(select_ingest_kind(&url), IngestKind::Retina);
    }

    #[test]
    fn non_rtsp_schemes_select_synthetic_ingest() {
        // http/https dev/test configs fall back to the synthetic generator.
        for u in ["http://cam.example/mjpeg", "https://cam.example/mjpeg"] {
            let url = Url::parse(u).unwrap();
            assert_eq!(select_ingest_kind(&url), IngestKind::Synthetic, "{u}");
        }
    }

    #[test]
    fn database_failure_maps_to_wiring_error() {
        let db_err = DbError::NotFound {
            entity: "camera",
            id: "abc".into(),
        };
        let wiring: WiringError = db_err.into();
        assert!(matches!(wiring, WiringError::Database(_)));
        assert!(
            wiring
                .to_string()
                .starts_with("failed to initialise database:"),
            "{wiring}"
        );
    }
}
