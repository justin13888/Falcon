//! The in-process API every integration test drives: a fresh in-memory
//! database, the real router, and a [`TestClient`] that checks each
//! response against the OpenAPI description.

#![allow(dead_code, unreachable_pub, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use falcon_api::{
    Api, ApiContext, AuthFailureReason, AuthRejection, CameraLifecycle, DiscoveryBackend,
    JournalFeed, NoDiscovery, NoopCameraLifecycle, TokenVerifier, User,
};
use falcon_core::{CameraId, MaskConfig, ZoneConfig};
use kynos::test::TestClient;
use testkit::TestInfra;
use tokio_util::sync::CancellationToken;
use url::Url;

/// A bearer token [`Tokens`] resolves to an admin.
pub const ADMIN: &str = "admin-token";
/// A bearer token [`Tokens`] resolves to a user with no roles.
pub const VIEWER: &str = "viewer-token";

/// Resolves [`ADMIN`] and [`VIEWER`]; rejects anything else.
#[derive(Debug)]
pub struct Tokens;

#[async_trait]
impl TokenVerifier for Tokens {
    async fn verify(&self, token: &str) -> Result<User, AuthRejection> {
        match token {
            ADMIN => Ok(falcon_api::test_user("alice", &["admin"])),
            VIEWER => Ok(falcon_api::test_user("victor", &[])),
            _ => Err(AuthRejection::new(AuthFailureReason::BadSignature, None)),
        }
    }

    fn name(&self) -> &'static str {
        "test-tokens"
    }
}

/// What a test may swap out of the context.
pub struct Options {
    pub lifecycle: Arc<dyn CameraLifecycle>,
    pub discovery: Arc<dyn DiscoveryBackend>,
    pub config_zones: HashMap<CameraId, Vec<ZoneConfig>>,
    pub config_masks: HashMap<CameraId, Vec<MaskConfig>>,
    pub verifier: Arc<dyn TokenVerifier>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            lifecycle: Arc::new(NoopCameraLifecycle),
            discovery: Arc::new(NoDiscovery),
            config_zones: HashMap::new(),
            config_masks: HashMap::new(),
            verifier: Arc::new(Tokens),
        }
    }
}

/// The API over a fresh database.
pub struct Harness {
    pub infra: TestInfra,
    pub api: Api,
    pub client: TestClient<Api>,
}

impl Harness {
    pub async fn new() -> Self {
        Self::with(Options::default()).await
    }

    pub async fn with(options: Options) -> Self {
        let infra = TestInfra::new().await.unwrap();
        let context = ApiContext {
            repositories: infra.repos.clone(),
            public_origin: Url::parse("https://nvr.example").unwrap(),
            matcher: Arc::new(falcon_vision::CosineFaceMatcher::new(
                Arc::new(infra.repos.clone()),
                0.9,
            )),
            camera_lifecycle: options.lifecycle,
            discovery: options.discovery,
            config_zones: Arc::new(options.config_zones),
            config_masks: Arc::new(options.config_masks),
            feed: JournalFeed::default(),
            shutdown: CancellationToken::new(),
        };
        let api = Api::new(context, options.verifier);
        let client = TestClient::new(falcon_api::service(api.clone()).unwrap());
        Self { infra, api, client }
    }

    /// Insert a camera row directly, bypassing the API.
    pub async fn camera(&self, name: &str) -> CameraId {
        self.infra.insert_camera(name).await.unwrap()
    }
}
