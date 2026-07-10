//! GraphQL execution context.
//!
//! Bundles the dependencies the resolvers need (repositories, event bus,
//! HLS registry, public origin URL) into a single value so resolvers can
//! pull what they need via `ctx.data::<T>()`.

use std::sync::Arc;

use async_graphql::ErrorExtensions;
use falcon_core::EventBus;
use falcon_cv::FaceMatcher;
use falcon_db::Repositories;
use falcon_stream::HlsRegistry;
use url::Url;

use crate::auth::User;

/// Mutable dependencies available to GraphQL resolvers.
#[derive(Clone)]
pub struct GraphQLContext {
    pub repositories: Repositories,
    pub event_bus: Arc<dyn EventBus>,
    pub hls_registry: HlsRegistry,
    /// Absolute URL prefix to use when materializing client-facing URLs
    /// (e.g. `liveStream(cameraId)`).
    pub public_origin: Url,
    /// Face-match index. The `enrollFace` / `deleteFaceIdentity` mutations
    /// call [`FaceMatcher::refresh`] on this handle after committing so a
    /// just-enrolled (or just-deleted) identity is visible to matching without
    /// a restart (cv/face.md freshness contract).
    pub matcher: Arc<dyn FaceMatcher>,
}

impl std::fmt::Debug for GraphQLContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphQLContext")
            .field("public_origin", &self.public_origin.as_str())
            .finish_non_exhaustive()
    }
}

impl GraphQLContext {
    /// The authenticated user attached to the current request, if any.
    /// Resolvers that require a user should call [`require_user`] instead.
    pub fn current_user<'a>(ctx: &'a async_graphql::Context<'_>) -> Option<&'a User> {
        ctx.data::<User>().ok()
    }
}

/// Convenience for resolvers: returns the authenticated user or a
/// `Forbidden`-shaped error.
pub fn require_user<'a>(
    ctx: &'a async_graphql::Context<'_>,
) -> Result<&'a User, async_graphql::Error> {
    ctx.data::<User>().map_err(|_| {
        async_graphql::Error::new("authentication required")
            .extend_with(|_, e| e.set("code", "UNAUTHENTICATED"))
    })
}

/// Convenience: assert the user has a role.
pub fn require_role(
    ctx: &async_graphql::Context<'_>,
    role: &str,
) -> Result<(), async_graphql::Error> {
    let user = require_user(ctx)?;
    if user.has_role(role) {
        Ok(())
    } else {
        Err(async_graphql::Error::new(format!("role `{role}` required"))
            .extend_with(|_, e| e.set("code", "FORBIDDEN")))
    }
}
