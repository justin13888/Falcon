//! `/api/stills`: the pictures analysis keeps (adr/0064), and a camera's
//! on-demand snapshot.

use std::sync::Arc;

use falcon_core::StillId;
use falcon_db::StillFilter;
use jiff::Timestamp;
use kynos::extract::body::binary::Binary;
use kynos::http::media::MediaType;
use kynos::prelude::*;
use kynos::response::headers::WithHeaders;
use uuid::Uuid;

use super::cameras::CameraPath;
use crate::context::{ApiContext, SnapshotError};
use crate::error::ApiError;
use crate::routes::camera_groups::camera_filter;
use crate::routes::{Page, require_camera};
use crate::security::{Caller, View, principal};
use crate::types::{Still, StillKind};

/// `image/jpeg`.
#[derive(Debug)]
pub(crate) struct Jpeg;

impl MediaType for Jpeg {
    const MEDIA_TYPE: &'static str = "image/jpeg";
}

/// Which stills to list. Every filter is optional; none lists all.
#[derive(Debug, Default, Schema, QueryParams)]
pub(crate) struct StillQuery {
    /// Only this camera's stills.
    pub camera_id: Option<Uuid>,
    /// Only stills of this camera group's members the caller may see; a
    /// group the caller may not see matches nothing.
    pub group_id: Option<Uuid>,
    /// Only snapshots, only thumbnails or only previews.
    pub kind: Option<StillKind>,
    /// Only this review item's stills.
    pub review_item_id: Option<Uuid>,
    /// Only stills that end at or after this instant, so a preview is
    /// listed for any range it overlaps.
    pub since: Option<Timestamp>,
    /// Only stills that start before this instant.
    pub until: Option<Timestamp>,
    /// Rows to return: 50 when absent, at most 500.
    pub limit: Option<u32>,
    /// Rows to skip: 0 when absent.
    pub offset: Option<u32>,
}

/// What `/stills/{still_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct StillPath {
    pub still_id: Uuid,
}

/// How long a client may keep an image.
#[derive(Debug, HeaderParams)]
pub(crate) struct ImageCaching {
    #[header(rename = "Cache-Control")]
    pub cache_control: String,
}

/// What comes with an on-demand snapshot.
#[derive(Debug, HeaderParams)]
pub(crate) struct SnapshotHeaders {
    #[header(rename = "Cache-Control")]
    pub cache_control: String,
    /// When the camera's frame was received, in RFC 3339.
    #[header(rename = "Falcon-Captured-At")]
    pub captured_at: String,
}

/// Lists the still frames kept of review items and of the timeline, newest
/// first. A camera without detection, or whose analysed stream is H.265,
/// has none.
#[kynos::get("/stills")]
pub(crate) async fn list_stills(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(query): Query<StillQuery>,
) -> Result<Json<Vec<Still>>, ApiError> {
    let caller = principal(caller.into_inner());
    let page = Page {
        limit: query.limit,
        offset: query.offset,
    };
    let cameras = camera_filter(&api, &caller, query.group_id).await?;
    let filter = StillFilter {
        camera_id: query.camera_id.map(Into::into),
        kind: query.kind.map(Into::into),
        review_item_id: query.review_item_id.map(Into::into),
        since: query.since,
        until: query.until,
        cameras,
    };
    let rows = api
        .repositories
        .stills
        .list(&filter, page.limit(), page.offset())
        .await?;
    Ok(Json(rows.into_iter().map(Still::from).collect()))
}

/// A still frame's JPEG.
#[kynos::get("/stills/{still_id}/image")]
pub(crate) async fn still_image(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<StillPath>,
) -> Result<WithHeaders<Binary<Jpeg>, ImageCaching>, ApiError> {
    let caller = principal(caller.into_inner());
    let not_found = || ApiError::NotFound("still not found".into());
    let still = api
        .repositories
        .stills
        .get(StillId::from_uuid(path.still_id))
        .await?
        .filter(|still| caller.cameras.allows(still.camera_id))
        .ok_or_else(not_found)?;
    let jpeg = api
        .stills
        .open(&still)
        .await
        .map_err(|e| ApiError::internal("read a still", &e))?
        .ok_or_else(not_found)?;
    Ok(WithHeaders::new(
        Binary::new(jpeg),
        ImageCaching {
            // A still never changes, but retention may delete it.
            cache_control: "private, max-age=3600".into(),
        },
    ))
}

/// The camera's main stream now, as a full-size JPEG with its privacy masks
/// applied: the latest keyframe, decoded for this request and not stored.
///
/// Answers 422 when the main stream is not H.264, because Falcon decodes no
/// other codec, and 503 while the camera has sent no recent keyframe or too
/// many snapshots are being made.
#[kynos::get("/cameras/{camera_id}/snapshot")]
pub(crate) async fn camera_snapshot(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<WithHeaders<Binary<Jpeg>, SnapshotHeaders>, ApiError> {
    let caller = principal(caller.into_inner());
    let camera_id = path.camera_id.into();
    require_camera(&caller, camera_id)?;
    if api.repositories.cameras.get(camera_id).await?.is_none() {
        return Err(ApiError::NotFound("camera not found".into()));
    }
    let snapshot = api
        .snapshots
        .snapshot(camera_id)
        .await
        .map_err(|e| match e {
            SnapshotError::NoKeyframe | SnapshotError::Busy => ApiError::Unavailable(e.to_string()),
            SnapshotError::UnsupportedCodec(_) | SnapshotError::Undecodable => {
                ApiError::Unprocessable(e.to_string())
            }
        })?;
    Ok(WithHeaders::new(
        Binary::new(snapshot.jpeg),
        SnapshotHeaders {
            cache_control: "no-store".into(),
            captured_at: snapshot.captured_at.to_string(),
        },
    ))
}
