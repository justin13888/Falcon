//! The axum listener the API is served from (adr/0033).
//!
//! axum still owns the socket, the Kubernetes probes, `/metrics`, the HLS
//! routes and the ops UI; the REST API is a Kynos [`Service`] that receives
//! every request no axum route matched. The host's middleware (client-IP
//! resolution, CORS, metrics, tracing) wraps both.

mod client_ip;
mod probes;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{MatchedPath, Request};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use kynos::router::service::Service;
use tokio::sync::Semaphore;
use tower_http::cors::CorsLayer;
use url::Url;

pub use client_ip::{ClientIp, client_ip, resolve_client_ip};
pub use probes::{
    CameraOwnership, CheckStatus, HEARTBEAT_INTERVAL, Heartbeat, LIVENESS_STALL, OpsState,
    OwnershipProbe, ProbeFuture, Probes, ReadinessProbe, ReadinessReport, Startup, StartupStep,
    ops_router, readiness_probe,
};

use crate::context::Api;
use crate::request::RequestMeta;

/// The largest request body forwarded to the API, enrollment photos aside.
/// Its bodies are small JSON documents.
pub const MAX_API_BODY: usize = 1024 * 1024;

/// The largest body of a face enrollment: about 12 MB of photos in base64.
pub const MAX_ENROLLMENT_BODY: usize = 16 * 1024 * 1024;

const ENROLLMENT_PATH: &str = "/api/faces/enrollments";

/// Enrollment bodies held at once. A body is buffered before its credential
/// is checked, so this bounds the memory anyone can make the recorder take.
const ENROLLMENT_UPLOADS: usize = 4;

/// How long an enrollment body may take to arrive, so that stalled uploads
/// do not hold their places for good.
const ENROLLMENT_UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// Hand every request no axum route matched to the Kynos `service`.
///
/// The body is buffered (up to [`MAX_API_BODY`], or [`MAX_ENROLLMENT_BODY`]
/// for a face enrollment, else 413) because a Kynos request body is built
/// from bytes; responses stream, so the event stream is not buffered. The
/// resolved [`ClientIp`] and the path are made available to the service
/// through [`RequestMeta`].
pub fn with_api(router: Router, service: Service<Api>) -> Router {
    let service = Arc::new(service);
    let uploads = Arc::new(Semaphore::new(ENROLLMENT_UPLOADS));
    router.fallback(move |req: Request| {
        let (service, uploads) = (Arc::clone(&service), Arc::clone(&uploads));
        async move { forward(&service, &uploads, req).await }
    })
}

/// A request refused before it reached the API.
fn refused(status: StatusCode) -> Response {
    let title = status.canonical_reason().unwrap_or_default();
    (
        status,
        [(header::CONTENT_TYPE, "application/problem+json")],
        format!(
            r#"{{"type":"about:blank","title":"{title}","status":{}}}"#,
            status.as_u16()
        ),
    )
        .into_response()
}

async fn forward(service: &Service<Api>, uploads: &Semaphore, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    // Held until the response, as the body is.
    let mut _upload = None;
    let bytes = if parts.method == Method::POST && parts.uri.path() == ENROLLMENT_PATH {
        let Ok(permit) = uploads.try_acquire() else {
            let mut response = refused(StatusCode::SERVICE_UNAVAILABLE);
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
            return response;
        };
        _upload = Some(permit);
        let read = axum::body::to_bytes(body, MAX_ENROLLMENT_BODY);
        match tokio::time::timeout(ENROLLMENT_UPLOAD_TIMEOUT, read).await {
            Ok(read) => read,
            Err(_) => return refused(StatusCode::REQUEST_TIMEOUT),
        }
    } else {
        axum::body::to_bytes(body, MAX_API_BODY).await
    };
    let Ok(bytes) = bytes else {
        return refused(StatusCode::PAYLOAD_TOO_LARGE);
    };
    let meta = RequestMeta {
        client_ip: parts.extensions.get::<ClientIp>().map(|ip| ip.0),
        path: Some(parts.uri.path().to_owned()),
    };
    let request = http::Request::from_parts(parts, kynos::http::body::Body::from_bytes(bytes));
    meta.scope(service.call(request))
        .await
        .map(axum::body::Body::new)
}

/// Build the CORS layer from the configured exact-origin allowlist
/// (`server.cors_allow_origins`). An **empty** list yields a layer that adds
/// no CORS headers at all: browsers fall back to same-origin, non-browser
/// clients are unaffected. Otherwise only the listed origins (compared by
/// their canonical ASCII serialization, no wildcards) are echoed back, with
/// every method the API uses and the `Last-Event-ID` the event stream reads.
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
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::HeaderName::from_static("last-event-id"),
        ])
        .expose_headers([header::LOCATION])
}

/// Record one request in `falcon_http_requests_total{route, status}` and
/// `falcon_http_request_seconds{route}` ([core/observability] catalog).
/// `route` is always a path template, never the raw URI, so label
/// cardinality stays bounded.
fn record_http_metrics(route: String, status: StatusCode, elapsed: std::time::Duration) {
    metrics::counter!(
        "falcon_http_requests_total",
        "route" => route.clone(),
        "status" => status.as_u16().to_string()
    )
    .increment(1);
    metrics::histogram!("falcon_http_request_seconds", "route" => route)
        .record(elapsed.as_secs_f64());
}

/// HTTP metrics for requests an axum route matched, labeled by its
/// `MatchedPath` template. The rest went to the API, whose [`ApiMetrics`]
/// observer labels them by the Kynos template, or `unmatched`.
pub async fn track_http_metrics(req: Request, next: Next) -> Response {
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_string());
    let started = std::time::Instant::now();
    let response = next.run(req).await;
    if let Some(route) = route {
        record_http_metrics(route, response.status(), started.elapsed());
    }
    response
}

/// HTTP metrics for the API's requests, labeled by the operation's path
/// template, or `unmatched` when no operation matched. `elapsed` is the time
/// to the response head, so an event stream counts its setup only.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApiMetrics;

impl<C> kynos::middleware::Observer<C> for ApiMetrics {
    fn on_request(
        &self,
        _request: &kynos::http::Request,
        _route: Option<kynos::router::operation::Route<'_>>,
        _context: &C,
    ) {
    }

    fn on_response(
        &self,
        response: &kynos::http::Response,
        route: Option<kynos::router::operation::Route<'_>>,
        elapsed: std::time::Duration,
    ) {
        let route = route.map_or_else(|| "unmatched".to_owned(), |r| r.path().to_owned());
        record_http_metrics(route, response.status(), elapsed);
    }
}
