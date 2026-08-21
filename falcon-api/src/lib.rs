//! Falcon HTTP / GraphQL API: schema, OIDC middleware, subscriptions,
//! health endpoints.

mod auth;
mod context;
mod error;
mod routes;
mod scalars;
mod schema;
mod types;

#[doc(hidden)]
pub use auth::test_user;
pub use auth::{NoAuthVerifier, OidcVerifier, TokenVerifier, User};
pub use context::{GraphQLContext, require_role, require_user};
pub use error::ApiError;
pub use routes::{
    ApiState, CheckStatus, OpsState, ReadinessProbe, ReadinessReport, api_router, cors_layer,
    ops_router, readiness_probe, track_http_metrics,
};
pub use schema::{FalconSchema, Mutation, Query, SubscriptionRoot, build as build_schema};
