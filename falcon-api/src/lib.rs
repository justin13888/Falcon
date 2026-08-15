//! Falcon HTTP / GraphQL API: schema, OIDC middleware, subscriptions,
//! health endpoints.

pub mod auth;
pub mod context;
pub mod error;
pub mod routes;
pub mod scalars;
pub mod schema;
pub mod types;

pub use auth::{
    AuthFailureReason, AuthRejection, AuthTransport, NoAuthVerifier, OidcVerifier, TokenVerifier,
    User, record_auth_failure,
};
pub use context::{
    CameraLifecycle, CameraLifecycleError, GraphQLContext, NoopCameraLifecycle, require_role,
    require_user,
};
pub use error::ApiError;
pub use routes::{
    ApiState, CheckStatus, ClientIp, OpsState, ReadinessProbe, ReadinessReport, api_router,
    client_ip, cors_layer, ops_router, readiness_probe, resolve_client_ip, track_http_metrics,
};
pub use schema::{FalconSchema, Mutation, Query, SubscriptionRoot, build as build_schema};
