//! Falcon HTTP / GraphQL API: schema, OIDC middleware, subscriptions,
//! health endpoints.

mod auth;
mod context;
mod discovery;
mod error;
mod ptz;
mod request_origin;
mod routes;
mod scalars;
mod schema;
mod types;

#[doc(hidden)]
pub use auth::test_user;
pub use auth::{
    AuthFailureReason, AuthRejection, AuthTransport, NoAuthVerifier, OidcVerifier, TokenVerifier,
    User, record_auth_failure,
};
pub use context::{
    CameraLifecycle, CameraLifecycleError, GraphQLContext, NoopCameraLifecycle, require_role,
    require_user,
};
pub use discovery::{DiscoveredDeviceInfo, DiscoveryBackend, DiscoveryError, NoDiscovery};
pub use error::ApiError;
pub use ptz::{NoPtzBackend, PtzBackend, PtzCommandError};
pub use request_origin::refuse_foreign_requests;
pub use routes::{
    ApiState, CheckStatus, ClientIp, OpsState, ReadinessProbe, ReadinessReport, api_router,
    client_ip, cors_layer, ops_router, readiness_probe, resolve_client_ip, track_http_metrics,
};
pub use schema::{FalconSchema, Mutation, Query, SubscriptionRoot, build as build_schema};
