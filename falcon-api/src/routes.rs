//! HTTP router: GraphQL endpoint, subscription WebSocket, GraphQL Playground,
//! `/health/live`, `/health/ready`, `/metrics`.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;

use async_graphql::http::{GraphQLPlaygroundConfig, playground_source};
use async_graphql_axum::{GraphQLProtocol, GraphQLRequest, GraphQLResponse, GraphQLWebSocket};
use axum::Json;
use axum::Router;
use axum::extract::{ConnectInfo, Extension, MatchedPath, Request, State, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use falcon_core::{BuildInfo, MetricsHandle};
use falcon_db::Repositories;
use falcon_storage::{DiskMonitor, Storage, StorageKey};
use ipnet::IpNet;
use tower_http::cors::CorsLayer;
use tracing::debug;
use url::Url;

use crate::auth::{
    AuthFailureReason, AuthRejection, AuthTransport, TokenVerifier, User, record_auth_failure,
};
use crate::schema::FalconSchema;

#[derive(Clone)]
pub struct ApiState {
    pub schema: FalconSchema,
    pub verifier: Arc<dyn TokenVerifier>,
    pub metrics: Option<MetricsHandle>,
    pub enable_playground: bool,
    pub dev_noauth: bool,
    /// Composition-root-provided probe for `/health/ready`. `None` disables
    /// dependency checks (readiness collapses to liveness) — used by tests and
    /// any embedding that has no dependencies to probe.
    pub readiness: Option<ReadinessProbe>,
}

/// Outcome of a single readiness dependency check.
#[derive(Debug, Clone)]
pub enum CheckStatus {
    Ok,
    /// The dependency is unreachable; the string is a human-readable detail.
    Failed(String),
}

/// Per-dependency outcomes produced by a [`ReadinessProbe`]. Ready iff every
/// check is [`CheckStatus::Ok`].
#[derive(Debug, Clone, Default)]
pub struct ReadinessReport {
    pub checks: BTreeMap<String, CheckStatus>,
}

impl ReadinessReport {
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.checks.values().all(|s| matches!(s, CheckStatus::Ok))
    }
}

/// A closure that probes live dependencies (the database pool and object
/// storage) and reports each check's outcome. Built by the composition root via
/// [`readiness_probe`] and handed to [`ApiState`] so `/health/ready` consults
/// real dependencies rather than answering unconditionally.
pub type ReadinessProbe =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ReadinessReport> + Send>> + Send + Sync>;

/// Build the readiness probe from the runtime dependency handles. The probe
/// runs a lightweight database query through the pool (`database` check), a
/// storage `head` on a sentinel key (`storage` check — a missing sentinel
/// object still proves the backend is reachable; only an error is a failure),
/// and, when a [`DiskMonitor`] is wired, its free-space watermark (`disk`
/// check). Readiness is the alert channel, not a kill switch: a failing
/// `disk` check degrades `/health/ready` while recording continues
/// best-effort ([api/http] D5).
#[must_use]
pub fn readiness_probe(
    repos: Repositories,
    storage: Arc<dyn Storage>,
    disk: Option<Arc<DiskMonitor>>,
) -> ReadinessProbe {
    Arc::new(move || {
        let repos = repos.clone();
        let storage = storage.clone();
        let disk = disk.clone();
        Box::pin(async move {
            let mut checks = BTreeMap::new();

            let database = match repos.cameras.list(1, 0).await {
                Ok(_) => CheckStatus::Ok,
                Err(e) => CheckStatus::Failed(e.to_string()),
            };
            checks.insert("database".to_string(), database);

            let storage_status = match StorageKey::new("_falcon/readiness-probe") {
                Ok(sentinel) => match storage.head(&sentinel).await {
                    Ok(_) => CheckStatus::Ok,
                    Err(e) => CheckStatus::Failed(e.to_string()),
                },
                Err(e) => CheckStatus::Failed(e.to_string()),
            };
            checks.insert("storage".to_string(), storage_status);

            if let Some(monitor) = disk.as_ref() {
                let disk_status = match monitor.check() {
                    Ok(()) => CheckStatus::Ok,
                    Err(detail) => CheckStatus::Failed(detail),
                };
                checks.insert("disk".to_string(), disk_status);
            }

            ReadinessReport { checks }
        })
    })
}

/// Build the CORS layer from the configured exact-origin allowlist
/// (`server.cors_allow_origins`). An **empty** list yields a layer that adds no
/// CORS headers at all: browsers fall back to same-origin, non-browser clients
/// are unaffected. Otherwise only the listed origins (compared by their
/// canonical ASCII serialization, no wildcards/regex) are echoed back.
#[must_use]
pub fn cors_layer(origins: &[Url]) -> CorsLayer {
    if origins.is_empty() {
        return CorsLayer::new();
    }
    let allow: Vec<HeaderValue> = origins
        .iter()
        .filter_map(|o| o.origin().ascii_serialization().parse::<HeaderValue>().ok())
        .collect();
    CorsLayer::new()
        .allow_origin(allow)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
}

/// The client IP resolved for one request through the trusted-proxy
/// allowlist ([`client_ip`], docs/api/http.md). Injected as a request
/// extension by [`resolve_client_ip`] and consumed by the auth-failure
/// telemetry (docs/api/auth.md) and admin-mutation audit entries
/// (docs/api/graphql.md). Telemetry only, never an authorization input
/// (api/http.md D7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientIp(pub IpAddr);

impl std::fmt::Display for ClientIp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Resolve the client IP for a request (docs/api/http.md):
///
/// 1. A peer **not** in `trusted` is the client — `X-Forwarded-For` is
///    ignored entirely (any direct client can set it; believing it would let
///    an attacker write arbitrary addresses into the security log).
/// 2. A trusted peer's `X-Forwarded-For` is walked **right to left**; trusted
///    entries are skipped and the first non-trusted entry — the rightmost
///    untrusted hop — wins. Everything further left was appended by something
///    Falcon does not trust and is discarded.
/// 3. Every entry trusted, or the header absent/malformed/unparseable ⇒ fall
///    back to the peer address. A malformed header is never a request error:
///    client IP is telemetry, not authorization input (api/http.md D7).
#[must_use]
pub fn client_ip(peer_addr: IpAddr, headers: &HeaderMap, trusted: &[IpNet]) -> IpAddr {
    let is_trusted = |ip: IpAddr| trusted.iter().any(|net| net.contains(&ip));
    if !is_trusted(peer_addr) {
        return peer_addr;
    }
    // Join repeated X-Forwarded-For headers in arrival order — per RFC 9110
    // list semantics that is equivalent to one comma-separated header, which
    // is what append-style proxy chains produce (api/http.md A4).
    let mut chain = String::new();
    for value in headers.get_all("x-forwarded-for") {
        let Ok(part) = value.to_str() else {
            // A non-ASCII header is malformed: fall back to the peer.
            return peer_addr;
        };
        if !chain.is_empty() {
            chain.push(',');
        }
        chain.push_str(part);
    }
    for entry in chain.split(',').rev() {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Ok(ip) = entry.parse::<IpAddr>() else {
            // A malformed entry poisons everything left of it — an untrusted
            // writer put it there — so degrade to the peer address.
            return peer_addr;
        };
        if !is_trusted(ip) {
            return ip;
        }
    }
    peer_addr
}

/// Middleware resolving one [`ClientIp`] per request from the connection's
/// peer address, the `X-Forwarded-For` header, and the
/// `server.trusted_proxies` allowlist ([`client_ip`]). Installed by the
/// composition root on the main router; requires the server to be driven
/// with `into_make_service_with_connect_info::<SocketAddr>()`. Without
/// connect info (unit tests, embeddings) no extension is inserted and
/// downstream consumers simply omit the field.
pub async fn resolve_client_ip(
    State(trusted): State<Arc<Vec<IpNet>>>,
    mut req: Request,
    next: Next,
) -> Response {
    if let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>().copied() {
        let ip = client_ip(peer.ip(), req.headers(), &trusted);
        req.extensions_mut().insert(ClientIp(ip));
    }
    next.run(req).await
}

/// Per-request HTTP metrics: `falcon_http_requests_total{route, status}` and
/// `falcon_http_request_seconds{route}` ([core/observability] catalog).
/// Routes are labeled by axum's `MatchedPath` template (e.g.
/// `/streams/{camera_id}/playlist.m3u8`), never the raw URI, so label
/// cardinality stays bounded; requests that matched no route are lumped under
/// `unmatched`. Installed by the composition root on the main router only —
/// the ops listener is internal scrape traffic not worth instrumenting.
pub async fn track_http_metrics(req: Request, next: Next) -> Response {
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "unmatched".to_string(), |path| path.as_str().to_string());
    let started = std::time::Instant::now();
    let response = next.run(req).await;
    metrics::counter!(
        "falcon_http_requests_total",
        "route" => route.clone(),
        "status" => response.status().as_u16().to_string()
    )
    .increment(1);
    metrics::histogram!("falcon_http_request_seconds", "route" => route)
        .record(started.elapsed().as_secs_f64());
    response
}

impl std::fmt::Debug for ApiState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiState")
            .field("verifier", &self.verifier.name())
            .field("enable_playground", &self.enable_playground)
            .field("dev_noauth", &self.dev_noauth)
            .finish()
    }
}

/// Mount the API routes onto the given Router. Returns a new router; the
/// caller chains other surfaces (HLS, etc.) onto it.
///
/// `/health/*` is always mounted here (orchestrator probes target the app
/// port); `/metrics` only when `state.metrics` is present. With a split ops
/// bind (`observability.metrics_bind`), the composition root passes
/// `metrics: None` so the scrape target exists only on the ops listener
/// ([api/http] route table).
pub fn api_router(state: ApiState) -> Router {
    let mut r = Router::new()
        .route("/graphql", post(graphql_handler).get(graphql_ws_handler))
        .route("/health/live", get(health_live))
        .route("/health/ready", get(health_ready))
        .route("/version", get(version));
    if state.enable_playground {
        r = r.route("/playground", get(playground));
    }
    if state.metrics.is_some() {
        r = r.route("/metrics", get(metrics_handler));
    }
    r.with_state(state)
}

/// State for the operational listener: metrics render handle and readiness
/// probe only — no schema, no verifier, nothing to authenticate.
#[derive(Clone)]
pub struct OpsState {
    pub metrics: Option<MetricsHandle>,
    pub readiness: Option<ReadinessProbe>,
}

impl std::fmt::Debug for OpsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpsState")
            .field("metrics", &self.metrics.is_some())
            .field("readiness", &self.readiness.is_some())
            .finish()
    }
}

/// Router for the split ops bind (`observability.metrics_bind`): `/metrics`,
/// `/health/live`, `/health/ready` and nothing else. Unauthenticated by
/// design — the operator scopes the ops port via network policy
/// ([api/http] A2).
pub fn ops_router(state: OpsState) -> Router {
    Router::new()
        .route("/health/live", get(health_live))
        .route(
            "/health/ready",
            get(
                |State(s): State<OpsState>| async move { render_ready(s.readiness.as_ref()).await },
            ),
        )
        .route(
            "/metrics",
            get(|State(s): State<OpsState>| async move { render_metrics(s.metrics.as_ref()) }),
        )
        .with_state(state)
}

async fn graphql_handler(
    State(state): State<ApiState>,
    client_ip: Option<Extension<ClientIp>>,
    headers: HeaderMap,
    req: GraphQLRequest,
) -> Response {
    let client_ip = client_ip.map(|Extension(ip)| ip);
    let mut request = req.into_inner();
    // Make the resolved client IP visible to resolvers (audit entries,
    // api/graphql.md) alongside the authenticated user.
    if let Some(ip) = client_ip {
        request = request.data(ip);
    }
    match resolve_user(&state, &headers).await {
        Ok(Some(user)) => {
            request = request.data(user);
        }
        Ok(None) if state.dev_noauth => {
            request = request.data(crate::auth::User::dev_admin());
        }
        Ok(None) => {
            return (
                StatusCode::UNAUTHORIZED,
                "missing or invalid Authorization header".to_string(),
            )
                .into_response();
        }
        Err(rejection) => {
            // One WARN + one counter increment per rejected token, no token
            // material; the client gets the opaque 401 (api/auth.md D7).
            record_auth_failure(
                &rejection,
                client_ip.map(|ip| ip.0),
                AuthTransport::Http,
                "/graphql",
            );
            let e = crate::error::ApiError::from(rejection);
            return (StatusCode::UNAUTHORIZED, e.to_string()).into_response();
        }
    }
    let response: GraphQLResponse = state.schema.execute(request).await.into();
    response.into_response()
}

async fn graphql_ws_handler(
    State(state): State<ApiState>,
    client_ip: Option<Extension<ClientIp>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    protocol: GraphQLProtocol,
) -> Response {
    let client_ip = client_ip.map(|Extension(ip)| ip);
    // Resolve the bearer token from the `Authorization` header before the
    // upgrade (non-browser clients). Browsers cannot set handshake headers, so
    // the token may instead arrive in the `graphql-transport-ws`
    // `connection_init` payload, verified in `on_connection_init` below.
    let (header_user, header_error) = match resolve_user(&state, &headers).await {
        Ok(user) => (user, None),
        Err(rejection) => {
            // Recorded at the handshake — the rejection is decided here even
            // though the connection closes later, in `on_connection_init`.
            record_auth_failure(
                &rejection,
                client_ip.map(|ip| ip.0),
                AuthTransport::Websocket,
                "/graphql",
            );
            (
                None,
                Some(crate::error::ApiError::from(rejection).to_string()),
            )
        }
    };
    let schema = state.schema.clone();
    let verifier = state.verifier.clone();
    let dev_noauth = state.dev_noauth;

    ws.protocols(["graphql-transport-ws", "graphql-ws"])
        .on_upgrade(move |stream| {
            GraphQLWebSocket::new(stream, schema, protocol)
                .on_connection_init(move |payload| async move {
                    match resolve_ws_user(
                        &verifier,
                        dev_noauth,
                        header_user,
                        header_error,
                        &payload,
                        client_ip,
                    )
                    .await
                    {
                        Ok(user) => {
                            let mut data = async_graphql::Data::default();
                            data.insert(user);
                            Ok(data)
                        }
                        Err(msg) => {
                            debug!(error = %msg, "graphql-ws connection_init auth rejected");
                            Err(async_graphql::Error::new(msg))
                        }
                    }
                })
                .serve()
        })
}

/// Decide which authenticated [`User`] (if any) a subscription WebSocket
/// connection carries, from the pre-upgrade header outcome plus the
/// `connection_init` payload. Rejecting (returning `Err`) fails the handshake
/// with a `connection_error` rather than the old silent fallthrough that let
/// unauthenticated connections open and fail every operation `UNAUTHENTICATED`.
async fn resolve_ws_user(
    verifier: &Arc<dyn TokenVerifier>,
    dev_noauth: bool,
    header_user: Option<User>,
    header_error: Option<String>,
    payload: &serde_json::Value,
    client_ip: Option<ClientIp>,
) -> Result<User, String> {
    // 1. A valid `Authorization` header wins (non-browser clients).
    if let Some(user) = header_user {
        return Ok(user);
    }
    // 2. A header was present but invalid → reject; do not fall through.
    //    (Already recorded by the handshake handler.)
    if let Some(err) = header_error {
        return Err(err);
    }
    // 3. dev-noauth: inject the synthetic admin (no credentials required).
    if dev_noauth {
        return Ok(User::dev_admin());
    }
    // 4. Browser path: the token rides in the `connection_init` payload as
    //    `{"Authorization": "Bearer <token>"}`. A rejected payload token is
    //    recorded like a rejected header token; a payload with no token at
    //    all is not — nothing was presented.
    match bearer_from_init_payload(payload) {
        Some(token) => match verifier.verify_classified(&token).await {
            Ok(user) => Ok(user),
            Err(rejection) => {
                record_auth_failure(
                    &rejection,
                    client_ip.map(|ip| ip.0),
                    AuthTransport::Websocket,
                    "/graphql",
                );
                Err(crate::error::ApiError::from(rejection).to_string())
            }
        },
        None => {
            let presented = payload
                .get("Authorization")
                .or_else(|| payload.get("authorization"))
                .is_some();
            if presented {
                // A credential was presented but is not `Bearer <token>` —
                // the payload twin of a header without the Bearer prefix.
                let rejection = AuthRejection::new(AuthFailureReason::Malformed, None);
                record_auth_failure(
                    &rejection,
                    client_ip.map(|ip| ip.0),
                    AuthTransport::Websocket,
                    "/graphql",
                );
                Err(crate::error::ApiError::from(rejection).to_string())
            } else {
                Err("missing or invalid Authorization in connection_init payload".to_string())
            }
        }
    }
}

/// Extract a bearer token from a `connection_init` payload's `Authorization`
/// field (case-insensitive key), requiring the `Bearer ` prefix.
fn bearer_from_init_payload(payload: &serde_json::Value) -> Option<String> {
    let raw = payload
        .get("Authorization")
        .or_else(|| payload.get("authorization"))?
        .as_str()?;
    raw.strip_prefix("Bearer ").map(str::to_string)
}

/// Resolve the `Authorization` header to a user, or classify why the
/// presented credential was rejected. `Ok(None)` means *nothing was
/// presented* (or dev-noauth defers injection) — never a rejection, so it is
/// neither logged nor counted.
async fn resolve_user(
    state: &ApiState,
    headers: &HeaderMap,
) -> Result<Option<crate::auth::User>, AuthRejection> {
    if state.dev_noauth {
        return Ok(None); // injected later
    }
    let Some(auth) = headers.get(header::AUTHORIZATION) else {
        return Ok(None);
    };
    // A non-ASCII header or a missing `Bearer ` prefix is a malformed
    // credential (api/auth.md reason taxonomy).
    let token = auth
        .to_str()
        .ok()
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(|| AuthRejection::new(AuthFailureReason::Malformed, None))?;
    let user = state.verifier.verify_classified(token).await?;
    Ok(Some(user))
}

async fn playground() -> impl IntoResponse {
    Html(playground_source(
        GraphQLPlaygroundConfig::new("/graphql").subscription_endpoint("/graphql"),
    ))
}

async fn health_live() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

/// Build identity and the AGPL-3.0 source offer ([api/http] route table).
///
/// **Deliberately unauthenticated**, like the health probes. Falcon is
/// AGPL-3.0-only and is reached over a network, so licence section 13
/// requires that a remote user be offered the Corresponding Source of the
/// version they are interacting with. An offer that first demands
/// credentials is not an offer, so this route sits outside the auth layer
/// and carries nothing an unauthenticated caller should not see: a version,
/// a build revision, a licence identifier, and a URL. It exposes no
/// configuration, no camera, and no deployment detail.
async fn version() -> impl IntoResponse {
    (StatusCode::OK, Json(BuildInfo::current()))
}

async fn health_ready(State(state): State<ApiState>) -> Response {
    render_ready(state.readiness.as_ref()).await
}

/// Shared readiness rendering for both listeners (main + ops). No probe wired
/// ⇒ readiness collapses to liveness.
async fn render_ready(readiness: Option<&ReadinessProbe>) -> Response {
    let Some(probe) = readiness else {
        return (
            StatusCode::OK,
            axum::Json(serde_json::json!({ "status": "ready", "checks": {} })),
        )
            .into_response();
    };
    let report = probe().await;
    let checks: serde_json::Map<String, serde_json::Value> = report
        .checks
        .iter()
        .map(|(name, status)| {
            let value = match status {
                CheckStatus::Ok => serde_json::Value::String("ok".to_string()),
                CheckStatus::Failed(detail) => serde_json::Value::String(detail.clone()),
            };
            (name.clone(), value)
        })
        .collect();
    if report.is_ready() {
        (
            StatusCode::OK,
            axum::Json(serde_json::json!({ "status": "ready", "checks": checks })),
        )
            .into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({ "status": "degraded", "checks": checks })),
        )
            .into_response()
    }
}

async fn metrics_handler(State(state): State<ApiState>) -> impl IntoResponse {
    render_metrics(state.metrics.as_ref())
}

/// Shared metrics rendering for both listeners (main + ops).
fn render_metrics(metrics: Option<&MetricsHandle>) -> Response {
    let Some(handle) = metrics else {
        return (StatusCode::NOT_FOUND, "metrics not enabled".to_string()).into_response();
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        handle.render(),
    )
        .into_response()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::error::ApiError;

    /// Verifier that accepts exactly one token and rejects everything else, so
    /// tests can drive both the accept and reject branches of the WS
    /// `connection_init` path.
    #[derive(Debug)]
    struct FakeVerifier;

    #[async_trait]
    impl TokenVerifier for FakeVerifier {
        async fn verify(&self, token: &str) -> Result<User, ApiError> {
            if token == "good" {
                Ok(User {
                    sub: "alice".into(),
                    email: None,
                    name: None,
                    roles: vec![],
                })
            } else {
                Err(ApiError::Unauthorized("bad token".into()))
            }
        }
        fn name(&self) -> &'static str {
            "fake"
        }
    }

    fn verifier() -> Arc<dyn TokenVerifier> {
        Arc::new(FakeVerifier)
    }

    #[tokio::test]
    async fn ws_header_user_wins_ignoring_payload() {
        let user = User::dev_admin();
        let out = resolve_ws_user(&verifier(), false, Some(user), None, &json!({}), None).await;
        assert_eq!(out.unwrap().sub, "dev");
    }

    #[tokio::test]
    async fn ws_bad_header_rejects_without_fallthrough() {
        // A header was present but failed verification: the connection must be
        // rejected, not silently opened with no user.
        let out = resolve_ws_user(
            &verifier(),
            false,
            None,
            Some("bad token".to_string()),
            &json!({ "Authorization": "Bearer good" }),
            None,
        )
        .await;
        assert_eq!(out.unwrap_err(), "bad token");
    }

    #[tokio::test]
    async fn ws_dev_noauth_injects_admin() {
        let out = resolve_ws_user(&verifier(), true, None, None, &json!({}), None).await;
        assert_eq!(out.unwrap().sub, "dev");
    }

    #[tokio::test]
    async fn ws_connection_init_payload_token_accepted() {
        let out = resolve_ws_user(
            &verifier(),
            false,
            None,
            None,
            &json!({ "Authorization": "Bearer good" }),
            None,
        )
        .await;
        assert_eq!(out.unwrap().sub, "alice");
    }

    #[tokio::test]
    async fn ws_connection_init_bad_token_rejected() {
        let out = resolve_ws_user(
            &verifier(),
            false,
            None,
            None,
            &json!({ "Authorization": "Bearer nope" }),
            None,
        )
        .await;
        assert!(out.is_err(), "bad connection_init token must be rejected");
    }

    #[tokio::test]
    async fn ws_no_credentials_rejected() {
        let out = resolve_ws_user(&verifier(), false, None, None, &json!({}), None).await;
        assert!(out.is_err(), "no credentials must reject the handshake");
    }

    #[test]
    fn cors_empty_list_is_headerless() {
        // Smoke test: an empty allowlist builds without panicking. Behavioural
        // (ACAO echo/absence) coverage lives in the integration test.
        let _ = cors_layer(&[]);
    }

    #[test]
    fn bearer_from_payload_requires_prefix() {
        assert_eq!(
            bearer_from_init_payload(&json!({ "Authorization": "Bearer t" })),
            Some("t".to_string())
        );
        assert_eq!(
            bearer_from_init_payload(&json!({ "Authorization": "t" })),
            None
        );
        assert_eq!(bearer_from_init_payload(&json!({})), None);
    }

    // -- client_ip resolution (docs/api/http.md) ---------------------------

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn nets(entries: &[&str]) -> Vec<IpNet> {
        entries
            .iter()
            .map(|e| {
                e.parse::<IpNet>()
                    .or_else(|_| e.parse::<IpAddr>().map(IpNet::from))
                    .unwrap()
            })
            .collect()
    }

    fn xff(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", value.parse().unwrap());
        headers
    }

    #[test]
    fn untrusted_peer_spoofed_xff_is_ignored() {
        // A direct client forging X-Forwarded-For must not be believed: the
        // header is not parsed at all when the peer is not allowlisted.
        let peer = ip("203.0.113.7");
        let got = client_ip(peer, &xff("10.9.9.9"), &nets(&["127.0.0.1/32"]));
        assert_eq!(got, peer);
    }

    #[test]
    fn empty_allowlist_never_honors_xff() {
        let peer = ip("127.0.0.1");
        assert_eq!(client_ip(peer, &xff("10.9.9.9"), &[]), peer);
    }

    #[test]
    fn trusted_peer_resolves_the_rightmost_untrusted_hop() {
        // Chain: attacker-prepended spoof, then the real client, appended by
        // the trusted proxy. Walking right to left, the first non-trusted
        // entry — the real client — wins; the spoof is discarded.
        let trusted = nets(&["127.0.0.1/32"]);
        let got = client_ip(ip("127.0.0.1"), &xff("10.9.9.9, 198.51.100.4"), &trusted);
        assert_eq!(got, ip("198.51.100.4"));
    }

    #[test]
    fn trusted_intermediate_hops_are_skipped() {
        // Two chained proxies both allowlisted (CIDR + bare address): the
        // client is the leftmost entry the trusted chain vouches for.
        let trusted = nets(&["127.0.0.1", "172.18.0.0/16"]);
        let got = client_ip(ip("127.0.0.1"), &xff("198.51.100.4, 172.18.0.10"), &trusted);
        assert_eq!(got, ip("198.51.100.4"));
    }

    #[test]
    fn every_entry_trusted_falls_back_to_peer() {
        let trusted = nets(&["127.0.0.0/8"]);
        let got = client_ip(ip("127.0.0.1"), &xff("127.0.0.2, 127.0.0.3"), &trusted);
        assert_eq!(got, ip("127.0.0.1"));
    }

    #[test]
    fn absent_or_malformed_header_falls_back_to_peer() {
        let trusted = nets(&["127.0.0.1/32"]);
        let peer = ip("127.0.0.1");
        assert_eq!(client_ip(peer, &HeaderMap::new(), &trusted), peer);
        assert_eq!(client_ip(peer, &xff("not-an-ip"), &trusted), peer);
        assert_eq!(client_ip(peer, &xff(""), &trusted), peer);
        // A malformed entry left of a trusted one degrades to the peer too:
        // with the whole loopback net trusted, the walk skips 127.0.0.2,
        // hits the unparseable entry, and falls back.
        let loopback = nets(&["127.0.0.0/8"]);
        assert_eq!(client_ip(peer, &xff("garbage, 127.0.0.2"), &loopback), peer);
    }

    #[test]
    fn ipv6_peer_and_hops_resolve() {
        let trusted = nets(&["::1", "fd00::/8"]);
        let got = client_ip(ip("::1"), &xff("2001:db8::5, fd00::10"), &trusted);
        assert_eq!(got, ip("2001:db8::5"));
    }

    #[test]
    fn repeated_xff_headers_are_joined_in_order() {
        let trusted = nets(&["127.0.0.1/32"]);
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", "10.9.9.9".parse().unwrap());
        headers.append("x-forwarded-for", "198.51.100.4".parse().unwrap());
        assert_eq!(
            client_ip(ip("127.0.0.1"), &headers, &trusted),
            ip("198.51.100.4")
        );
    }

    #[tokio::test]
    async fn resolve_client_ip_middleware_inserts_the_extension() {
        use tower::ServiceExt as _;

        let trusted = Arc::new(nets(&["127.0.0.1/32"]));
        // Echo handler: report the resolved ClientIp (or "none") in the body.
        let app = Router::new()
            .route(
                "/probe",
                get(|req: Request| async move {
                    req.extensions()
                        .get::<ClientIp>()
                        .map_or_else(|| "none".to_string(), ToString::to_string)
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                trusted,
                resolve_client_ip,
            ));

        // Trusted peer + XFF: the extension carries the rightmost untrusted hop.
        let mut req = axum::http::Request::builder()
            .uri("/probe")
            .header("x-forwarded-for", "198.51.100.4")
            .body(axum::body::Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4444))));
        let res = app.clone().oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"198.51.100.4");

        // No connect info (a bare test request): no extension is inserted.
        let req = axum::http::Request::builder()
            .uri("/probe")
            .body(axum::body::Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"none");
    }
}
