//! The token check in front of the HLS routes (`/streams/{camera_id}/...`),
//! which are plain axum routes outside the Kynos router (adr/0066).
//!
//! Every playlist, init, segment and part request carries a stream token
//! for its camera in the `token` query parameter. The API's own credentials
//! are not taken here: the caller presented them, and its camera grant was
//! checked, when the API issued the token.

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use falcon_core::CameraId;
use http::StatusCode;
use jiff::Timestamp;

use crate::auth::{AuthRejection, AuthTransport, Authn, record_auth_failure};
use crate::host::ClientIp;

/// Admit a request under `/streams/` only with a current stream token for
/// the camera its path names; pass anything else through.
pub async fn require_stream_access(
    State(authn): State<Authn>,
    req: Request,
    next: Next,
) -> Response {
    // `dev-noauth` keeps HLS open, as it was before accounts existed.
    if !authn.settings().enforced {
        return next.run(req).await;
    }
    let Some(camera) = stream_camera(req.uri().path()) else {
        return next.run(req).await;
    };
    let Ok(camera) = camera else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(token) = req.uri().query().and_then(token) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let key = &authn.settings().stream_key;
    if let Err(reason) = key.verify(token, camera, Timestamp::now()) {
        record_auth_failure(
            &AuthRejection::because(reason),
            req.extensions().get::<ClientIp>().map(|c| c.0),
            AuthTransport::StreamToken,
            req.uri().path(),
        );
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

/// The `token` parameter of a query. A token needs no escaping, so a value
/// that has any is not one; of several, the first counts.
fn token(query: &str) -> Option<&str> {
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))
        .filter(|token| !token.is_empty())
}

/// The camera a `/streams/{camera_id}/...` path names, read from the raw
/// path. An id this cannot parse is refused, never left to the route: axum
/// percent-decodes the path before `Path<CameraId>` reads it, so a raw
/// segment the guard cannot parse (`%30...`) may still decode to a camera.
fn stream_camera(path: &str) -> Option<Result<CameraId, ()>> {
    let rest = path.strip_prefix("/streams/")?;
    let id = rest.split('/').next().unwrap_or_default();
    Some(id.parse::<uuid::Uuid>().map(CameraId::from).map_err(|_| ()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_stream_paths_are_guarded() {
        let id = CameraId::new();
        assert_eq!(
            stream_camera(&format!("/streams/{id}/master.m3u8")),
            Some(Ok(id))
        );
        assert_eq!(stream_camera("/streams/nope/init.m4s"), Some(Err(())));
        assert_eq!(stream_camera("/api/cameras"), None);
        assert_eq!(stream_camera("/streamsx/a"), None);
    }

    #[test]
    fn the_token_is_read_from_the_query() {
        assert_eq!(token("token=1.ab"), Some("1.ab"));
        assert_eq!(token("rec=x&token=1.ab&_HLS_msn=3"), Some("1.ab"));
        assert_eq!(token("token=1.a&token=1.b"), Some("1.a"));
        assert_eq!(token("token="), None);
        assert_eq!(token("mytoken=1.ab"), None);
    }
}
