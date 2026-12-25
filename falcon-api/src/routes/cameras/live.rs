//! Where a camera's live stream is, and the token that plays it.

use std::sync::Arc;

use falcon_core::CameraId;
use jiff::Timestamp;
use kynos::prelude::*;

use super::{CameraPath, load, load_visible};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Caller, View, principal};
use crate::types::{LiveStream, StreamKind, StreamToken};

/// Which stream to watch.
#[derive(Debug, Schema, QueryParams)]
pub(crate) struct LiveQuery {
    /// When absent, the substream of a camera that has one and the main
    /// stream of any other.
    pub stream: Option<StreamKind>,
}

/// Where a camera's live HLS stream is served. Asking for the substream of
/// a camera without one is a 404.
#[kynos::get("/cameras/{camera_id}/live")]
pub(crate) async fn live_stream(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Query(query): Query<LiveQuery>,
) -> Result<Json<LiveStream>, ApiError> {
    let caller = principal(caller.into_inner());
    let id = CameraId::from(path.camera_id);
    load_visible(&api, &caller, id).await?;
    let has_substream = load(&api, id).await?.settings.substream_url.is_some();
    let stream = match query.stream {
        Some(StreamKind::Sub) if !has_substream => {
            return Err(ApiError::NotFound("camera has no substream".into()));
        }
        Some(stream) => stream,
        None if has_substream => StreamKind::Sub,
        None => StreamKind::Main,
    };
    let origin = api.public_origin.as_str().trim_end_matches('/');
    let base = format!("{origin}/streams/{id}/live/{stream}");
    let (token, token_expires_at) = issue_stream_token(&api, id);
    Ok(Json(LiveStream {
        camera_id: path.camera_id,
        stream,
        master_url: format!("{base}/master.m3u8?token={token}"),
        playlist_url: format!("{base}/playlist.m3u8?token={token}"),
        token,
        token_expires_at,
    }))
}

/// Issue a stream token for a camera, to replace one about to expire.
#[kynos::post("/cameras/{camera_id}/stream-token")]
pub(crate) async fn renew_stream_token(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<StreamToken>, ApiError> {
    let caller = principal(caller.into_inner());
    let id = CameraId::from(path.camera_id);
    load_visible(&api, &caller, id).await?;
    let (token, expires_at) = issue_stream_token(&api, id);
    Ok(Json(StreamToken { token, expires_at }))
}

/// A stream token for a camera the caller was just found to see.
pub(in crate::routes) fn issue_stream_token(api: &ApiContext, id: CameraId) -> (String, Timestamp) {
    api.auth.settings().stream_key.issue(id, Timestamp::now())
}
