//! HTTP router: GraphQL endpoint, subscription WebSocket, GraphQL Playground,
//! `/health/live`, `/health/ready`, `/metrics`.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_graphql::http::{GraphQLPlaygroundConfig, playground_source};
use async_graphql_axum::{GraphQLProtocol, GraphQLRequest, GraphQLResponse, GraphQLWebSocket};
use axum::Router;
use axum::extract::{MatchedPath, Request, State, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use falcon_core::MetricsHandle;
use falcon_db::Repositories;
use falcon_storage::{DiskMonitor, Storage, StorageKey};
use tower_http::cors::CorsLayer;
use tracing::warn;
use url::Url;

use crate::auth::{TokenVerifier, User};
use crate::context::GraphQLContext;
use crate::schema::{FalconSchema, build};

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

impl ApiState {
    pub fn build_schema(gctx: GraphQLContext) -> FalconSchema {
        build().data(gctx).finish()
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
        .route("/health/ready", get(health_ready));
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
    headers: HeaderMap,
    req: GraphQLRequest,
) -> Response {
    let mut request = req.into_inner();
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
        Err(e) => {
            warn!(error = %e, "graphql auth failed");
            return (StatusCode::UNAUTHORIZED, e.to_string()).into_response();
        }
    }
    let response: GraphQLResponse = state.schema.execute(request).await.into();
    response.into_response()
}

async fn graphql_ws_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    protocol: GraphQLProtocol,
) -> Response {
    // Resolve the bearer token from the `Authorization` header before the
    // upgrade (non-browser clients). Browsers cannot set handshake headers, so
    // the token may instead arrive in the `graphql-transport-ws`
    // `connection_init` payload, verified in `on_connection_init` below.
    let (header_user, header_error) = match resolve_user(&state, &headers).await {
        Ok(user) => (user, None),
        Err(e) => (None, Some(e.to_string())),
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
                    )
                    .await
                    {
                        Ok(user) => {
                            let mut data = async_graphql::Data::default();
                            data.insert(user);
                            Ok(data)
                        }
                        Err(msg) => {
                            warn!(error = %msg, "graphql-ws connection_init auth rejected");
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
) -> Result<User, String> {
    // 1. A valid `Authorization` header wins (non-browser clients).
    if let Some(user) = header_user {
        return Ok(user);
    }
    // 2. A header was present but invalid → reject; do not fall through.
    if let Some(err) = header_error {
        return Err(err);
    }
    // 3. dev-noauth: inject the synthetic admin (no credentials required).
    if dev_noauth {
        return Ok(User::dev_admin());
    }
    // 4. Browser path: the token rides in the `connection_init` payload as
    //    `{"Authorization": "Bearer <token>"}`.
    match bearer_from_init_payload(payload) {
        Some(token) => verifier.verify(&token).await.map_err(|e| e.to_string()),
        None => Err("missing or invalid Authorization in connection_init payload".to_string()),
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

async fn resolve_user(
    state: &ApiState,
    headers: &HeaderMap,
) -> Result<Option<crate::auth::User>, crate::error::ApiError> {
    if state.dev_noauth {
        return Ok(None); // injected later
    }
    let Some(auth) = headers.get(header::AUTHORIZATION) else {
        return Ok(None);
    };
    let value = auth
        .to_str()
        .map_err(|_| crate::error::ApiError::Unauthorized("non-ascii Authorization".into()))?;
    let token = value.strip_prefix("Bearer ").ok_or_else(|| {
        crate::error::ApiError::Unauthorized("expected `Bearer <token>` Authorization".into())
    })?;
    let user = state.verifier.verify(token).await?;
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
        let out = resolve_ws_user(&verifier(), false, Some(user), None, &json!({})).await;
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
        )
        .await;
        assert_eq!(out.unwrap_err(), "bad token");
    }

    #[tokio::test]
    async fn ws_dev_noauth_injects_admin() {
        let out = resolve_ws_user(&verifier(), true, None, None, &json!({})).await;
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
        )
        .await;
        assert!(out.is_err(), "bad connection_init token must be rejected");
    }

    #[tokio::test]
    async fn ws_no_credentials_rejected() {
        let out = resolve_ws_user(&verifier(), false, None, None, &json!({})).await;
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
}
