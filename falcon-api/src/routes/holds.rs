//! Retention holds (adr/0063): footage nothing deletes until its hold is.
//! A hold is on a review item or on a camera and time range. Those a running
//! export takes are its own and never appear here.

use std::sync::Arc;

use falcon_core::{CameraId, HoldId, ReviewItemId};
use falcon_db::HoldFilter;
use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use super::cameras::CameraPath;
use super::review::ReviewPath;
use super::{PREFIX, Page, record_audit, require_camera, review};
use crate::auth::Principal;
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Caller, Operate, View, principal};
use crate::types::{CreateHold, Hold};

/// What `/holds/{hold_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct HoldPath {
    pub hold_id: Uuid,
}

/// Which holds to list. Every filter is optional; none lists all.
#[derive(Debug, Default, Schema, QueryParams)]
pub(crate) struct HoldQuery {
    /// Only holds on this camera's footage.
    pub camera_id: Option<Uuid>,
    /// Only holds on this review item.
    pub review_item_id: Option<Uuid>,
    /// Rows to return: 50 when absent, at most 500.
    pub limit: Option<u32>,
    /// Rows to skip: 0 when absent.
    pub offset: Option<u32>,
}

/// A hold on a camera the caller may see; any other is a 404.
async fn load(
    api: &ApiContext,
    caller: &Principal,
    id: HoldId,
) -> Result<falcon_db::Hold, ApiError> {
    api.repositories
        .holds
        .get(id)
        .await?
        .filter(|hold| caller.cameras.allows(hold.camera_id))
        .ok_or_else(|| ApiError::NotFound("hold not found".into()))
}

/// Store `hold`, audit it, and answer it.
async fn create(
    api: &ApiContext,
    caller: &Principal,
    hold: falcon_db::Hold,
) -> Result<Created<Json<Hold>>, ApiError> {
    api.repositories.holds.create(&hold).await?;
    record_audit(
        api,
        caller,
        "hold.create",
        "hold",
        Some(hold.id.to_string()),
    )
    .await;
    let location = format!(
        "{PREFIX}{}",
        get_hold::relative_uri(HoldPath {
            hold_id: hold.id.as_uuid(),
        })
    )
    .parse::<http::Uri>()
    .map_err(|e| ApiError::internal("hold location", &e))?;
    Ok(Created::at(location, Json(Hold::from(hold))))
}

/// Holds a camera's footage from `from` to `to`: nothing deletes it until
/// the hold is deleted, not even to free a full disk. Held footage counts
/// towards the camera's quota.
#[kynos::post("/cameras/{camera_id}/holds")]
pub(crate) async fn hold_camera_range(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Json(body): Json<CreateHold>,
) -> Result<Created<Json<Hold>>, ApiError> {
    let caller = principal(caller.into_inner());
    let camera_id = CameraId::from(path.camera_id);
    require_camera(&caller, camera_id)?;
    if body.from >= body.to {
        return Err(ApiError::BadRequest(
            "invalid range: from must be before to".into(),
        ));
    }
    let hold = falcon_db::Hold {
        id: HoldId::new(),
        camera_id,
        review_item_id: None,
        from: body.from,
        to: Some(body.to),
        created_by: caller.actor(),
        created_at: Timestamp::now(),
    };
    create(&api, &caller, hold).await
}

/// Holds a review item's footage, as `POST /cameras/{camera_id}/holds` does
/// a range. An item still open is held until it ends. Holding it again adds
/// a second hold, and both must be deleted to release it.
#[kynos::post("/review/{review_item_id}/holds")]
pub(crate) async fn hold_review_item(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ReviewPath>,
) -> Result<Created<Json<Hold>>, ApiError> {
    let caller = principal(caller.into_inner());
    let id = ReviewItemId::from_uuid(path.review_item_id);
    let item = review::load(&api, &caller, id).await?;
    let hold = falcon_db::Hold {
        id: HoldId::new(),
        camera_id: CameraId::from(item.camera_id),
        review_item_id: Some(id),
        from: item.started_at,
        to: item.ended_at,
        created_by: caller.actor(),
        created_at: Timestamp::now(),
    };
    create(&api, &caller, hold).await
}

/// Lists the holds on the caller's cameras, newest first.
#[kynos::get("/holds")]
pub(crate) async fn list_holds(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(query): Query<HoldQuery>,
) -> Result<Json<Vec<Hold>>, ApiError> {
    let caller = principal(caller.into_inner());
    let page = Page {
        limit: query.limit,
        offset: query.offset,
    };
    let filter = HoldFilter {
        camera_id: query.camera_id.map(Into::into),
        review_item_id: query.review_item_id.map(Into::into),
        cameras: caller.cameras.filter(),
    };
    let rows = api
        .repositories
        .holds
        .list(&filter, page.limit(), page.offset())
        .await?;
    Ok(Json(rows.into_iter().map(Hold::from).collect()))
}

/// One hold.
#[kynos::get("/holds/{hold_id}")]
pub(crate) async fn get_hold(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<HoldPath>,
) -> Result<Json<Hold>, ApiError> {
    let caller = principal(caller.into_inner());
    let hold = load(&api, &caller, path.hold_id.into()).await?;
    Ok(Json(Hold::from(hold)))
}

/// Deletes a hold, whoever created it. Footage no other hold keeps is again
/// subject to the camera's retention, so it may be deleted within minutes.
#[kynos::delete("/holds/{hold_id}")]
pub(crate) async fn delete_hold(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<HoldPath>,
) -> Result<NoContent, ApiError> {
    let caller = principal(caller.into_inner());
    let hold = load(&api, &caller, path.hold_id.into()).await?;
    api.repositories.holds.delete(hold.id).await?;
    record_audit(
        &api,
        &caller,
        "hold.delete",
        "hold",
        Some(hold.id.to_string()),
    )
    .await;
    Ok(NoContent)
}
