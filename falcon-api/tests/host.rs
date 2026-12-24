//! The axum host over a real socket: readiness checks, the exact-origin
//! CORS allowlist, and the bridge that hands unmatched requests to the API
//! with the resolved client IP.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use falcon_api::{
    AuthSettings, CameraOwnership, MAX_API_BODY, MAX_ENROLLMENT_BODY, OpsState, OwnershipProbe,
    Probes, ReadinessProbe, StartupStep, cors_layer, ops_router, readiness_probe,
    resolve_client_ip, with_api,
};
use falcon_storage::{
    MemoryStoreLedger, MockStorage, OpendalStorage, Storage, StorageError, StoreIdentities,
    StoreIdentity, StoreRole,
};
use ipnet::IpNet;
use support::{ADMIN, Harness, Options, PASSWORD};
use tower::ServiceExt as _;
use url::Url;

/// The server's composition, minus the HLS and UI routes: the probes on
/// axum, everything else through the bridge, CORS and client-IP resolution
/// over both. A `readiness` probe comes with a finished startup.
fn host(h: &Harness, readiness: Option<ReadinessProbe>, origins: &[Url]) -> Router {
    let probes = Probes::new();
    if let Some(readiness) = readiness {
        for step in StartupStep::ALL {
            probes.startup().complete(step);
        }
        probes.set_readiness(readiness);
    }
    let ops = ops_router(OpsState {
        probes,
        metrics: None,
    });
    let trusted: Arc<Vec<IpNet>> = Arc::new(vec!["127.0.0.1/32".parse().unwrap()]);
    with_api(ops, falcon_api::service(h.api.clone()).unwrap())
        .layer(cors_layer(origins))
        .layer(axum::middleware::from_fn_with_state(
            trusted,
            resolve_client_ip,
        ))
}

/// Serve `router` on `127.0.0.1:0` and return the base URL.
async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{addr}")
}

/// An ownership probe answering `ownership` verbatim.
fn owning(ownership: Result<CameraOwnership, String>) -> OwnershipProbe {
    Arc::new(move || {
        let ownership = ownership.clone();
        Box::pin(async move { ownership })
    })
}

const NO_CAMERAS: CameraOwnership = CameraOwnership {
    running: 0,
    any_expected: false,
};

async fn ready(
    h: &Harness,
    storage: Arc<dyn Storage>,
    ownership: Result<CameraOwnership, String>,
) -> reqwest::Response {
    ready_with(h, storage, StoreIdentities::default(), ownership).await
}

async fn ready_with(
    h: &Harness,
    storage: Arc<dyn Storage>,
    stores: StoreIdentities,
    ownership: Result<CameraOwnership, String>,
) -> reqwest::Response {
    let probe = readiness_probe(h.infra.repos.clone(), storage, stores, owning(ownership));
    let base = serve(host(h, Some(probe), &[])).await;
    reqwest::get(format!("{base}/readyz")).await.unwrap()
}

/// The checks are exactly the database, storage, store identity and camera
/// ownership: the
/// disk is never a readiness input (adr/0017).
#[tokio::test]
async fn ready_is_200_with_live_dependencies() {
    let h = Harness::new().await;
    let resp = ready(
        &h,
        Arc::new(OpendalStorage::memory().unwrap()),
        Ok(NO_CAMERAS),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "status": "ready",
            "checks": { "cameras": "ok", "database": "ok", "storage": "ok", "stores": "ok" },
        })
    );
}

#[tokio::test]
async fn ready_is_503_when_storage_is_unavailable() {
    let h = Harness::new().await;
    let mut mock = MockStorage::new();
    mock.expect_head().returning(|_| {
        Err(StorageError::InvalidKey {
            key: "_falcon/readiness-probe".into(),
            reason: "injected probe failure",
        })
    });
    let resp = ready(&h, Arc::new(mock), Ok(NO_CAMERAS)).await;
    assert_eq!(resp.status().as_u16(), 503);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["checks"]["database"], "ok");
    assert_ne!(body["checks"]["storage"], "ok");
}

/// Issue #72: a store that belongs to another database fails readiness with
/// the cause, though the store itself answers.
#[tokio::test]
async fn ready_is_503_when_a_store_is_refused() {
    let h = Harness::new().await;
    let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
    let store = || {
        Arc::new(StoreIdentity::new(
            "fs:/data/segments".into(),
            StoreRole::Replica,
            storage.clone(),
            Arc::new(MemoryStoreLedger::default()),
        ))
    };
    store().check().await.unwrap();
    let ours = store();
    let stores = StoreIdentities::new(vec![ours.clone()]);
    stores.check_all().await;

    let resp = ready_with(&h, storage.clone(), stores.clone(), Ok(NO_CAMERAS)).await;
    assert_eq!(resp.status().as_u16(), 503);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["checks"]["storage"], "ok");
    let detail = body["checks"]["stores"].as_str().unwrap();
    assert!(
        detail.contains("fs:/data/segments") && detail.contains("another database"),
        "{detail}"
    );

    ours.adopt().await.unwrap();
    let resp = ready_with(&h, storage.clone(), stores, Ok(NO_CAMERAS)).await;
    assert_eq!(resp.status().as_u16(), 200);
}

#[tokio::test]
async fn ready_is_503_when_the_database_is_unavailable() {
    let h = Harness::new().await;
    h.infra.pool.shutdown(false).await;
    let resp = ready(
        &h,
        Arc::new(OpendalStorage::memory().unwrap()),
        Ok(NO_CAMERAS),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 503);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "degraded");
    assert_ne!(body["checks"]["database"], "ok");
    assert_eq!(body["checks"]["storage"], "ok");
}

/// Cameras to record with none running is not ready; one running camera, or
/// none to record, is (adr/0076).
#[tokio::test]
async fn ready_requires_a_running_camera_when_cameras_are_expected() {
    let h = Harness::new().await;
    let storage = || Arc::new(OpendalStorage::memory().unwrap()) as Arc<dyn Storage>;
    let idle = CameraOwnership {
        running: 0,
        any_expected: true,
    };
    let resp = ready(&h, storage(), Ok(idle)).await;
    assert_eq!(resp.status().as_u16(), 503);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "degraded");
    assert_ne!(body["checks"]["cameras"], "ok");

    let recording = CameraOwnership {
        running: 1,
        any_expected: true,
    };
    assert_eq!(
        ready(&h, storage(), Ok(recording)).await.status().as_u16(),
        200
    );

    let resp = ready(&h, storage(), Err("lease table unreachable".into())).await;
    assert_eq!(resp.status().as_u16(), 503);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["checks"]["cameras"], "lease table unreachable");
}

/// The old `/health/*` paths are gone, not aliased.
#[tokio::test]
async fn the_old_health_paths_are_not_served() {
    let h = Harness::new().await;
    let base = serve(host(&h, None, &[])).await;
    for path in ["/health/live", "/health/ready"] {
        let resp = reqwest::get(format!("{base}{path}")).await.unwrap();
        assert_eq!(resp.status().as_u16(), 404, "{path}");
    }
}

async fn preflight(base: &str, origin: &str, method: &str) -> reqwest::Response {
    reqwest::Client::new()
        .request(reqwest::Method::OPTIONS, format!("{base}/api/cameras/x"))
        .header("Origin", origin)
        .header("Access-Control-Request-Method", method)
        .header(
            "Access-Control-Request-Headers",
            "authorization, last-event-id",
        )
        .send()
        .await
        .unwrap()
}

fn header<'a>(resp: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    resp.headers().get(name).map(|v| v.to_str().unwrap())
}

/// An allowed origin may use every method the API declares, and send the
/// `Last-Event-ID` the event stream resumes from.
#[tokio::test]
async fn cors_admits_only_listed_origins_for_every_api_method() {
    let h = Harness::new().await;
    let origins = [Url::parse("https://app.example.com").unwrap()];
    let base = serve(host(&h, None, &origins)).await;

    for method in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
        let resp = preflight(&base, "https://app.example.com", method).await;
        assert_eq!(
            header(&resp, "access-control-allow-origin"),
            Some("https://app.example.com")
        );
        assert!(
            header(&resp, "access-control-allow-methods")
                .unwrap()
                .contains(method)
        );
        assert!(
            header(&resp, "access-control-allow-headers")
                .unwrap()
                .contains("last-event-id")
        );
    }
    let resp = preflight(&base, "https://evil.example.com", "DELETE").await;
    assert!(header(&resp, "access-control-allow-origin").is_none());
}

#[tokio::test]
async fn an_empty_cors_allowlist_emits_no_cors_headers() {
    let h = Harness::new().await;
    let base = serve(host(&h, None, &[])).await;
    let resp = preflight(&base, "https://app.example.com", "GET").await;
    assert!(header(&resp, "access-control-allow-origin").is_none());
}

/// The bridge forwards method, path, headers and body to the API, and the
/// API sees the client IP the host resolved: a trusted proxy's
/// `X-Forwarded-For` lands in the audit entry.
#[tokio::test]
async fn the_bridge_forwards_requests_with_the_resolved_client_ip() {
    let h = Harness::new().await;
    let base = serve(host(&h, None, &[])).await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/api/cameras"))
        .bearer_auth(ADMIN)
        .header("x-forwarded-for", "198.51.100.4")
        .json(&serde_json::json!({ "name": "porch", "url": "rtsp://cam.lan/main" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 201);
    let audit = h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    assert_eq!(
        audit[0].details.as_ref().unwrap()["client_ip"],
        "198.51.100.4"
    );

    let resp = client.get(format!("{base}/version")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let resp = client
        .get(format!("{base}/api/nope"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 404);
    // GraphQL and its playground are gone.
    for path in ["/graphql", "/playground"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 404, "{path}");
    }
}

/// Wrong setup tokens lock out the client address that sent them, not
/// setup itself: another client can still create the first admin.
#[tokio::test]
async fn setup_guesses_lock_out_only_their_client() {
    let h = Harness::with(Options {
        seed: false,
        settings: AuthSettings {
            login_max_failures: 1,
            ..AuthSettings::default()
        },
        ..Options::default()
    })
    .await;
    let token = h
        .api
        .context()
        .auth
        .issue_setup_token()
        .await
        .unwrap()
        .unwrap();
    let base = serve(host(&h, None, &[])).await;
    let client = reqwest::Client::new();
    let setup = |from: &'static str, token: String| {
        let (client, base) = (client.clone(), base.clone());
        async move {
            client
                .post(format!("{base}/api/setup"))
                .header("x-forwarded-for", from)
                .json(&serde_json::json!({
                    "setup_token": token, "username": "root", "password": PASSWORD,
                }))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    assert_eq!(setup("198.51.100.1", "guess".into()).await, 401);
    assert_eq!(setup("198.51.100.1", token.clone()).await, 429);
    assert_eq!(setup("198.51.100.2", token).await, 201);
}

#[tokio::test]
async fn an_oversized_body_is_refused_before_the_api() {
    let h = Harness::new().await;
    let base = serve(host(&h, None, &[])).await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/api/cameras"))
        .bearer_auth(ADMIN)
        .header("content-type", "application/json")
        .body(vec![b' '; MAX_API_BODY + 1])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 413);
    assert_eq!(
        header(&resp, "content-type"),
        Some("application/problem+json")
    );
}

/// Photos are larger than any other body: one past what other routes and
/// Kynos's own default take reaches the operation, one past the
/// enrollment's limit does not.
#[tokio::test]
async fn an_enrollment_takes_photos_and_no_more() {
    let h = Harness::new().await;
    let base = serve(host(&h, None, &[])).await;
    let post = |body: Vec<u8>| {
        reqwest::Client::new()
            .post(format!("{base}/api/faces/enrollments"))
            .bearer_auth(ADMIN)
            .header("content-type", "application/json")
            .body(body)
            .send()
    };
    // Base64 of zeros: read whole, then refused for not being a photo.
    let photo = "A".repeat(3 * 1024 * 1024);
    let body = serde_json::json!({ "name": "carol", "photos": [photo] });
    let resp = post(body.to_string().into_bytes()).await.unwrap();
    assert_eq!(resp.status().as_u16(), 422);
    let problem: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        problem["detail"],
        "photo 1: not a readable JPEG or PNG image"
    );

    let resp = post(vec![b' '; MAX_ENROLLMENT_BODY + 1]).await.unwrap();
    assert_eq!(resp.status().as_u16(), 413);
}

/// An enrollment whose body never arrives.
fn stalled_upload() -> axum::http::Request<axum::body::Body> {
    let never = futures::stream::pending::<Result<bytes::Bytes, std::io::Error>>();
    axum::http::Request::post("/api/faces/enrollments")
        .body(axum::body::Body::from_stream(never))
        .unwrap()
}

/// Bodies are buffered before the caller is known, so only a few large ones
/// are taken at a time, and one that stalls gives its place back.
#[tokio::test]
async fn enrollment_uploads_are_few_and_do_not_stall_for_good() {
    let h = Harness::new().await;
    let app = with_api(Router::new(), falcon_api::service(h.api.clone()).unwrap());
    let mut uploads: Vec<_> = (0..4)
        .map(|_| Box::pin(app.clone().oneshot(stalled_upload())))
        .collect();
    for upload in &mut uploads {
        assert!(futures::poll!(upload).is_pending());
    }
    let refused = app.clone().oneshot(stalled_upload()).await.unwrap();
    assert_eq!(refused.status().as_u16(), 503);
    assert_eq!(refused.headers()["retry-after"], "5");

    // The clock jumps to the timeout, since nothing else can happen.
    tokio::time::pause();
    let timed_out = uploads.remove(0).await.unwrap();
    assert_eq!(timed_out.status().as_u16(), 408);
    let empty = axum::http::Request::post("/api/faces/enrollments")
        .body(axum::body::Body::empty())
        .unwrap();
    let admitted = app.oneshot(empty).await.unwrap();
    assert_eq!(admitted.status().as_u16(), 401);
}
