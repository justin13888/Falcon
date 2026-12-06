//! The axum host over a real socket: readiness checks, the exact-origin
//! CORS allowlist, and the bridge that hands unmatched requests to the API
//! with the resolved client IP.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use falcon_api::{
    AuthSettings, MAX_API_BODY, OpsState, ReadinessProbe, cors_layer, ops_router, readiness_probe,
    resolve_client_ip, with_api,
};
use falcon_storage::{DiskMonitor, MockStorage, OpendalStorage, Storage, StorageError};
use ipnet::IpNet;
use support::{ADMIN, Harness, Options, PASSWORD};
use url::Url;

/// The server's composition, minus the HLS and UI routes: health on axum,
/// everything else through the bridge, CORS and client-IP resolution over
/// both.
fn host(h: &Harness, readiness: Option<ReadinessProbe>, origins: &[Url]) -> Router {
    let ops = ops_router(OpsState {
        metrics: None,
        readiness,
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

async fn ready(
    h: &Harness,
    storage: Arc<dyn Storage>,
    disk: Option<Arc<DiskMonitor>>,
) -> reqwest::Response {
    let probe = readiness_probe(h.infra.repos.clone(), storage, disk);
    let base = serve(host(h, Some(probe), &[])).await;
    reqwest::get(format!("{base}/health/ready")).await.unwrap()
}

#[tokio::test]
async fn ready_is_200_with_live_dependencies() {
    let h = Harness::new().await;
    let resp = ready(&h, Arc::new(OpendalStorage::memory().unwrap()), None).await;
    assert_eq!(resp.status().as_u16(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "ready");
    assert_eq!(body["checks"]["database"], "ok");
    assert_eq!(body["checks"]["storage"], "ok");
}

/// Readiness is the alert channel, not a kill switch: a disk below the
/// watermark degrades it while recording continues best-effort.
#[tokio::test]
async fn ready_is_503_below_the_disk_watermark() {
    let h = Harness::new().await;
    let tmp = tempfile::tempdir().unwrap();
    let monitor = Arc::new(DiskMonitor::new(vec![tmp.path().to_path_buf()], u64::MAX));
    let resp = ready(
        &h,
        Arc::new(OpendalStorage::memory().unwrap()),
        Some(monitor),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 503);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "degraded");
    assert_eq!(body["checks"]["database"], "ok");
    let disk = body["checks"]["disk"].as_str().unwrap();
    assert!(disk.contains("disk_min_free_bytes"), "{disk}");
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
    let resp = ready(&h, Arc::new(mock), None).await;
    assert_eq!(resp.status().as_u16(), 503);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["checks"]["database"], "ok");
    assert_ne!(body["checks"]["storage"], "ok");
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
        .post(format!("{base}/api/faces/enrollments"))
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
