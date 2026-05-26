//! HTTP router: GraphQL endpoint, subscription WebSocket, GraphQL Playground,
//! `/health/live`, `/health/ready`, `/metrics`.

use std::sync::Arc;

use async_graphql::http::{GraphQLPlaygroundConfig, playground_source};
use async_graphql_axum::{GraphQLProtocol, GraphQLRequest, GraphQLResponse, GraphQLWebSocket};
use axum::Router;
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use falcon_core::MetricsHandle;
use tracing::warn;

use crate::auth::TokenVerifier;
use crate::context::GraphQLContext;
use crate::schema::{FalconSchema, build};

#[derive(Clone)]
pub struct ApiState {
    pub schema: FalconSchema,
    pub verifier: Arc<dyn TokenVerifier>,
    pub metrics: Option<MetricsHandle>,
    pub enable_playground: bool,
    pub dev_noauth: bool,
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
    let user = resolve_user(&state, &headers).await;
    let schema = state.schema.clone();
    let dev_noauth = state.dev_noauth;
    ws.protocols(["graphql-transport-ws", "graphql-ws"])
        .on_upgrade(move |stream| {
            let mut data = async_graphql::Data::default();
            match user {
                Ok(Some(u)) => {
                    data.insert(u);
                }
                Ok(None) if dev_noauth => {
                    data.insert(crate::auth::User::dev_admin());
                }
                _ => {}
            }
            GraphQLWebSocket::new(stream, schema, protocol)
                .with_data(data)
                .serve()
        })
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

async fn health_ready(State(_state): State<ApiState>) -> impl IntoResponse {
    // For now `ready` = `live`. Once we wire in dependency checks (db, storage)
    // we'll consult them here.
    (StatusCode::OK, "ready")
}

async fn metrics_handler(State(state): State<ApiState>) -> impl IntoResponse {
    let Some(handle) = state.metrics.as_ref() else {
        return (StatusCode::NOT_FOUND, "metrics not enabled".to_string()).into_response();
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        handle.render(),
    )
        .into_response()
}
