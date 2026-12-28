//! Falcon's REST API: the Kynos operations, their OpenAPI 3.2 description,
//! the SSE event stream with its journal, and the axum host they are served
//! from (adr/0001, adr/0033).
//!
//! [`router`] is the one assembly of every operation. The server builds it
//! into a service with [`service`], the committed `openapi.json` is
//! [`openapi_json`], and the tests drive the same router in-process.

mod auth;
mod camera_check;
mod context;
mod copies;
mod discovery;
mod error;
mod host;
mod journal;
mod request;
mod routes;
mod security;
mod stream_guard;
mod types;

use kynos::openapi::{Document, Info, License, SpecVersion};
use kynos::router::service::Service;

pub use auth::{
    Attempt, AuthFailureReason, AuthRejection, AuthSettings, AuthTransport, Authn, AuthnError,
    CameraAccess, CredentialKind, LimitKey, LoginLimiter, MAX_PASSWORD_BYTES, MIN_PASSWORD_CHARS,
    OidcClaims, OidcInitError, OidcSignIn, OidcVerifier, PasswordError, Permission, Principal,
    STREAM_TOKEN_TTL, SecretKind, StreamKey, TokenVerifier, generate_secret, hash_password,
    hash_password_blocking, normalize_username, record_auth_failure, role_from_claims,
    secret_digest, validate_password,
};
pub use camera_check::{CameraCheckError, CameraCheckTarget, CameraChecker, NoCameraCheck};
pub use context::{
    Api, ApiContext, CameraLifecycle, CameraLifecycleError, EventMatch, EventQuery, EventSearcher,
    NoopCameraLifecycle, SettingsLifecycle, Snapshot, SnapshotError, SnapshotSource, StorageDisks,
    TalkError, Talkback, Talker,
};
pub use copies::Copies;
pub use discovery::{DiscoveredDeviceInfo, DiscoveryBackend, DiscoveryError, NoDiscovery};
pub use error::{ApiError, PROBLEM_BASE};
pub use host::{
    ApiMetrics, CameraOwnership, CheckStatus, ClientIp, HEARTBEAT_INTERVAL, Heartbeat,
    LIVENESS_STALL, MAX_API_BODY, MAX_ENROLLMENT_BODY, OpsState, OwnershipProbe, ProbeFuture,
    Probes, ReadinessProbe, ReadinessReport, Startup, StartupStep, client_ip, cors_layer,
    ops_router, readiness_probe, resolve_client_ip, track_http_metrics, with_api,
};
pub use journal::{
    FEED_CAPACITY, JOURNAL_RETENTION, JournalFeed, run_journal_writer, tail_journal,
};
pub use request::RequestMeta;
pub use routes::{ApiRouter, DEFAULT_LIMIT, MAX_LIMIT};
pub use security::{
    Admin, BearerAuth, CSRF_HEADER, Caller, Operate, SESSION_COOKIE, SessionCookie, View,
};
pub use stream_guard::require_stream_access;
pub use types::*;

/// The API contract's version: `info.version` of the OpenAPI document.
///
/// Versioned apart from the crate, because clients gate on the contract, not
/// the build: bump it when `openapi.json` changes, by semver on the
/// contract. A release that leaves the API untouched leaves it alone, and the
/// committed document stays byte-identical.
pub const API_VERSION: &str = "0.17.0";

/// Every operation, with the document's metadata.
#[must_use]
pub fn router() -> ApiRouter {
    routes::router().info(Info {
        summary: Some("Self-hosted network video recorder".to_owned()),
        license: Some(License::spdx("AGPL-3.0-only", "AGPL-3.0-only")),
        ..Info::new("Falcon API", API_VERSION)
    })
}

/// The OpenAPI 3.2 description of [`router`]. Pinned to 3.2 so the emitted
/// version never floats with what the operations happen to need.
///
/// # Errors
///
/// When the router cannot be described, which is a build-time defect.
pub fn openapi() -> kynos::Result<Document> {
    router().openapi_as(SpecVersion::V3_2)
}

/// The committed `falcon-api/openapi.json`: [`openapi`] as pretty JSON with
/// a trailing newline.
///
/// # Errors
///
/// As [`openapi`].
pub fn openapi_json() -> kynos::Result<String> {
    let mut json = openapi()?.to_json()?;
    json.push('\n');
    Ok(json)
}

/// [`router`] built over `api`, with HTTP metrics observed.
///
/// # Errors
///
/// When the router is invalid, which is a build-time defect.
pub fn service(api: Api) -> kynos::Result<Service<Api>> {
    router().observe(ApiMetrics).build(api)
}
