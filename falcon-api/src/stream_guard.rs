//! The credential check in front of the HLS routes (`/streams/{camera_id}/...`),
//! which are plain axum routes outside the Kynos router (adr/0039).
//!
//! A player sends what the API accepts: the session cookie, which a
//! same-origin `<video>` or hls.js request carries by itself, or an
//! `Authorization: Bearer` header. Playback is a read, so no CSRF header is
//! asked for. A camera the caller is not granted answers 404, as the API
//! does.

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use falcon_core::CameraId;
use http::{HeaderMap, StatusCode, header};

use crate::auth::{AuthTransport, Authn, AuthnError, Permission, Principal, record_auth_failure};
use crate::host::ClientIp;
use crate::request::RequestMeta;
use crate::security::SESSION_COOKIE;

/// Admit a request under `/streams/` only for a caller with `view` on the
/// camera its path names; pass anything else through.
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
    let meta = RequestMeta {
        client_ip: req.extensions().get::<ClientIp>().map(|c| c.0),
        path: Some(req.uri().path().to_owned()),
    };
    match authorize(&authn, req.headers(), camera, &meta).await {
        Ok(()) => next.run(req).await,
        Err(status) => status.into_response(),
    }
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

async fn authorize(
    authn: &Authn,
    headers: &HeaderMap,
    camera: Result<CameraId, ()>,
    meta: &RequestMeta,
) -> Result<(), StatusCode> {
    let (result, transport) = if let Some(token) = bearer(headers) {
        (authn.authenticate_bearer(token).await, AuthTransport::Http)
    } else if let Some(secret) = cookie(headers, SESSION_COOKIE) {
        (
            authn.authenticate_cookie(secret).await,
            AuthTransport::Cookie,
        )
    } else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    let principal: Principal = match result {
        Ok(p) => p,
        Err(AuthnError::Rejected(rejection)) => {
            record_auth_failure(
                &rejection,
                meta.client_ip,
                transport,
                meta.path.as_deref().unwrap_or("/streams"),
            );
            return Err(StatusCode::UNAUTHORIZED);
        }
        Err(AuthnError::Unavailable) => return Err(StatusCode::SERVICE_UNAVAILABLE),
    };
    if !principal.has(Permission::View) {
        return Err(StatusCode::FORBIDDEN);
    }
    match camera {
        Ok(id) if principal.cameras.allows(id) => Ok(()),
        _ => Err(StatusCode::NOT_FOUND),
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim())
        .filter(|t| !t.is_empty())
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(n, _)| *n == name)
        .map(|(_, v)| v)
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
    fn credentials_are_read_from_either_carrier() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "a=1; falcon_session=s3cret; b=2".parse().unwrap(),
        );
        assert_eq!(cookie(&headers, SESSION_COOKIE), Some("s3cret"));
        assert_eq!(bearer(&headers), None);
        headers.insert(header::AUTHORIZATION, "Bearer  tok ".parse().unwrap());
        assert_eq!(bearer(&headers), Some("tok"));
        headers.insert(header::AUTHORIZATION, "Basic tok".parse().unwrap());
        assert_eq!(bearer(&headers), None);
    }
}
