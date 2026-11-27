//! The main listener refuses requests from a foreign `Host` (DNS rebinding)
//! or a foreign `Origin` (cross-site requests and WebSockets) with `403`.
//!
//! A `Host` is accepted when it is absent, an IP literal, `localhost` or a
//! `*.localhost` name, or a `server.allowed_hosts` entry (hostnames,
//! case-insensitive, port ignored). An `Origin` is accepted when absent,
//! when its host and port equal the request's `Host` (default ports
//! normalized), or when it is `server.public_origin` or in
//! `server.cors_allow_origins`; `Origin: null` is refused.
//!
//! Each test binds the main router (GraphQL plus the HLS routes) behind
//! `refuse_foreign_requests` on an ephemeral port and talks raw HTTP/1.1 to
//! it, because the requests set `Host` and `Origin` exactly as a hostile
//! client would and HTTP client libraries manage both themselves.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use falcon_api::{ApiState, GraphQLContext, api_router, build_schema, refuse_foreign_requests};
use falcon_core::{CameraId, ServerConfig};
use falcon_live::HlsRegistry;
use testkit::TestInfra;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

/// Serve the main router behind the guard, configured from `server`.
async fn serve(server: ServerConfig) -> SocketAddr {
    let infra = TestInfra::new().await.unwrap();
    let hls_registry = HlsRegistry::new();
    let gctx = GraphQLContext {
        repositories: infra.repos.clone(),
        event_bus: infra.bus.clone(),
        hls_registry: hls_registry.clone(),
        public_origin: Url::parse("http://localhost:3000").unwrap(),
        matcher: Arc::new(falcon_vision::CosineFaceMatcher::new(
            Arc::new(infra.repos.clone()),
            0.9,
        )),
        camera_lifecycle: Arc::new(falcon_api::NoopCameraLifecycle),
        ptz: Arc::new(falcon_api::NoPtzBackend),
        discovery: Arc::new(falcon_api::NoDiscovery),
        config_zones: Arc::new(std::collections::HashMap::new()),
    };
    let schema = build_schema()
        .data(gctx)
        .data(falcon_api::User::dev_admin())
        .finish();
    let state = ApiState {
        schema,
        verifier: Arc::new(falcon_api::NoAuthVerifier),
        metrics: None,
        enable_playground: false,
        dev_noauth: true,
        readiness: None,
    };
    let router =
        api_router(state)
            .merge(hls_registry.router())
            .layer(axum::middleware::from_fn_with_state(
                Arc::new(server),
                refuse_foreign_requests,
            ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    addr
}

/// The guard's configuration: `allowed_hosts` and `cors_allow_origins`, all
/// else default.
fn server_config(allowed_hosts: &[&str], cors_allow_origins: &[&str]) -> ServerConfig {
    ServerConfig {
        allowed_hosts: allowed_hosts.iter().map(ToString::to_string).collect(),
        cors_allow_origins: cors_allow_origins
            .iter()
            .map(|o| Url::parse(o).unwrap())
            .collect(),
        ..ServerConfig::default()
    }
}

/// A response: status code and body.
struct Reply {
    status: u16,
    body: String,
}

fn status_of(head: &str) -> u16 {
    head.split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {head:?}"))
}

/// One HTTP/1.1 exchange on a fresh connection. `host` and `origin` are sent
/// verbatim when present; the connection closes after the response.
async fn exchange(
    addr: SocketAddr,
    method: &str,
    path: &str,
    host: Option<&str>,
    origin: Option<&str>,
) -> Reply {
    let body = if method == "POST" {
        r#"{"query":"{ __typename }"}"#
    } else {
        ""
    };
    let mut request = format!("{method} {path} HTTP/1.1\r\n");
    if let Some(host) = host {
        request.push_str(&format!("Host: {host}\r\n"));
    }
    if let Some(origin) = origin {
        request.push_str(&format!("Origin: {origin}\r\n"));
    }
    request.push_str(&format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw))
        .await
        .expect("response within 10s")
        .unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    Reply {
        status: status_of(head),
        body: body.to_string(),
    }
}

/// `POST /graphql` with `{ __typename }`.
async fn graphql(addr: SocketAddr, host: Option<&str>, origin: Option<&str>) -> Reply {
    exchange(addr, "POST", "/graphql", host, origin).await
}

/// The status of a `graphql-transport-ws` upgrade handshake on `/graphql`.
async fn websocket_upgrade_status(addr: SocketAddr, origin: &str) -> u16 {
    let request = format!(
        "GET /graphql HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Protocol: graphql-transport-ws\r\n\r\n"
    );
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    // The upgraded connection stays open, so read the status line only.
    let mut raw = Vec::new();
    let mut chunk = [0u8; 512];
    while !raw.windows(2).any(|w| w == b"\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk))
            .await
            .expect("handshake response within 10s")
            .unwrap();
        assert!(n > 0, "connection closed before a status line");
        raw.extend_from_slice(&chunk[..n]);
    }
    status_of(&String::from_utf8_lossy(&raw))
}

/// The body of every refusal ([api/http] D1).
fn refusal_body() -> serde_json::Value {
    serde_json::json!({ "error": "forbidden: foreign Host or Origin", "code": 403 })
}

/// Hosts that are neither IP literals, `localhost` names, nor allowlisted —
/// a rebound DNS name among them, and a bare service name like a compose
/// stack's.
const FOREIGN_HOSTS: [&str; 7] = [
    "evil.example",
    "evil.example:3000",
    "localhost.evil.example",
    "127.0.0.1.evil.example",
    "falcon",
    // Malformed authorities.
    "evil.example:",
    "localhost:abc",
];

#[tokio::test]
async fn a_foreign_host_is_refused_on_every_route() {
    let addr = serve(server_config(&[], &[])).await;
    let stream_path = format!("/streams/{}/master.m3u8", CameraId::new());
    let mut bodies = Vec::new();
    for host in FOREIGN_HOSTS {
        for (method, path) in [
            ("POST", "/graphql"),
            ("GET", "/health/live"),
            ("GET", stream_path.as_str()),
        ] {
            let reply = exchange(addr, method, path, Some(host), None).await;
            assert_eq!(reply.status, 403, "{method} {path} with Host {host}");
            assert!(
                !reply.body.contains(host),
                "the refusal must not echo the Host: {:?}",
                reply.body
            );
            bodies.push(reply.body);
        }
    }
    assert!(
        bodies.iter().all(|b| *b == bodies[0]),
        "every refusal carries the same fixed body: {bodies:?}"
    );
    // Transport-level failures carry the JSON `{error, code}` body
    // ([api/http] D1).
    let body: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    assert_eq!(body, refusal_body());
}

#[tokio::test]
async fn ip_literal_and_localhost_hosts_are_allowed() {
    let addr = serve(server_config(&[], &[])).await;
    let own = addr.to_string();
    for host in [
        own.as_str(),
        "127.0.0.1",
        "10.0.0.7:8080",
        "[::1]:3000",
        "[::1]",
        "localhost",
        "LOCALHOST:3000",
        "cam.localhost",
        "Cam.LocalHost:8080",
        // One trailing `.` is the fully qualified form of the same name.
        "localhost.",
        "localhost.:3000",
    ] {
        assert_eq!(
            graphql(addr, Some(host), None).await.status,
            200,
            "Host {host}"
        );
    }
}

#[tokio::test]
async fn allowed_hosts_entries_are_allowed_case_insensitively() {
    let addr = serve(server_config(&["Falcon.Example.COM"], &[])).await;
    for host in [
        "falcon.example.com",
        "FALCON.example.com:8443",
        "falcon.example.com.",
    ] {
        assert_eq!(
            graphql(addr, Some(host), None).await.status,
            200,
            "Host {host}"
        );
    }
    // An entry names exactly one host: not its subdomains, not a suffix.
    for host in [
        "sub.falcon.example.com",
        "falcon.example.com.evil.example",
        "falcon.example.com..",
    ] {
        assert_eq!(
            graphql(addr, Some(host), None).await.status,
            403,
            "Host {host}"
        );
    }
}

#[tokio::test]
async fn a_request_without_host_or_origin_is_allowed() {
    let addr = serve(server_config(&[], &[])).await;
    assert_eq!(graphql(addr, None, None).await.status, 200);
    let own = addr.to_string();
    assert_eq!(graphql(addr, Some(&own), None).await.status, 200);
}

#[tokio::test]
async fn a_cross_site_origin_is_refused_on_graphql_post() {
    let addr = serve(server_config(&[], &[])).await;
    let own = addr.to_string();
    let other_port = format!("http://127.0.0.1:{}", addr.port().wrapping_add(1));
    for (host, origin) in [
        (own.as_str(), "https://evil.example"),
        (own.as_str(), other_port.as_str()),
        // `localhost` and `127.0.0.1` are different origins.
        ("localhost:3000", "http://127.0.0.1:3000"),
        // An opaque origin has no host to compare.
        ("localhost:3000", "foo://localhost:3000"),
    ] {
        let reply = graphql(addr, Some(host), Some(origin)).await;
        assert_eq!(reply.status, 403, "Host {host}, Origin {origin}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&reply.body).unwrap(),
            refusal_body(),
            "Host {host}, Origin {origin}"
        );
    }
}

/// Without a `Host` there is no own origin to match, so only a configured
/// Origin passes.
#[tokio::test]
async fn an_origin_without_a_host_passes_only_when_listed() {
    let addr = serve(server_config(&[], &["https://app.example.com"])).await;
    assert_eq!(
        graphql(addr, None, Some("https://evil.example"))
            .await
            .status,
        403
    );
    assert_eq!(
        graphql(addr, None, Some("https://app.example.com"))
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn a_null_origin_is_refused() {
    let addr = serve(server_config(&[], &[])).await;
    let own = addr.to_string();
    assert_eq!(graphql(addr, Some(&own), Some("null")).await.status, 403);
}

#[tokio::test]
async fn a_cross_site_origin_is_refused_on_the_websocket_upgrade() {
    let addr = serve(server_config(&[], &[])).await;
    assert_eq!(
        websocket_upgrade_status(addr, "https://evil.example").await,
        403
    );
    // The same handshake from the page's own origin upgrades.
    assert_eq!(
        websocket_upgrade_status(addr, &format!("http://{addr}")).await,
        101
    );
}

#[tokio::test]
async fn same_origin_and_allowlisted_origins_are_allowed() {
    let addr = serve(server_config(
        &["falcon.example.com"],
        &["https://app.example.com"],
    ))
    .await;
    let own = addr.to_string();
    let own_origin = format!("http://{addr}");
    let own_https_origin = format!("https://{addr}");
    for (host, origin) in [
        (own.as_str(), own_origin.as_str()),
        // The same host on another scheme still names the same authority.
        (own.as_str(), own_https_origin.as_str()),
        (own.as_str(), "https://app.example.com"),
        // Default ports normalize: a port-less Host is the Origin scheme's
        // default port.
        ("falcon.example.com", "https://falcon.example.com"),
        ("falcon.example.com:443", "https://falcon.example.com"),
        ("falcon.example.com", "http://falcon.example.com:80"),
        ("falcon.example.com:8443", "https://falcon.example.com:8443"),
        ("[::1]:3000", "http://[::1]:3000"),
        // One trailing `.` on the Host is the same address.
        ("127.0.0.1.:3000", "http://127.0.0.1:3000"),
    ] {
        assert_eq!(
            graphql(addr, Some(host), Some(origin)).await.status,
            200,
            "Host {host}, Origin {origin}"
        );
    }
}

/// `server.public_origin` admits an Origin, never a Host: its host still has
/// to be listed in `server.allowed_hosts` (ADR 0033).
#[tokio::test]
async fn the_public_origin_does_not_make_its_host_allowed() {
    let addr = serve(ServerConfig {
        public_origin: Some(Url::parse("https://nvr.example.com").unwrap()),
        ..ServerConfig::default()
    })
    .await;
    assert_eq!(
        graphql(
            addr,
            Some("nvr.example.com"),
            Some("https://nvr.example.com")
        )
        .await
        .status,
        403
    );
}

/// `server.public_origin` is Falcon's own externally reachable origin, so a
/// page served from it passes even when a proxy hands Falcon another `Host`.
#[tokio::test]
async fn the_public_origin_is_allowed_whatever_the_host() {
    let addr = serve(ServerConfig {
        public_origin: Some(Url::parse("https://nvr.example.com").unwrap()),
        ..ServerConfig::default()
    })
    .await;
    let own = addr.to_string();
    assert_eq!(
        graphql(addr, Some(&own), Some("https://nvr.example.com"))
            .await
            .status,
        200
    );
    // Only that origin: its other ports and schemes are still foreign.
    for origin in ["https://nvr.example.com:8443", "http://nvr.example.com"] {
        assert_eq!(
            graphql(addr, Some(&own), Some(origin)).await.status,
            403,
            "Origin {origin}"
        );
    }
}
