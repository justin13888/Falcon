//! `/api/review`: review items (adr/0047), newest first, their detections,
//! and a reviewer's acknowledged, bookmarked and false-positive marks.
//!
//! Each mark is a sub-resource set with `PUT` and cleared with `DELETE`;
//! both answer the item as it now stands. Marks are independent: marking
//! an item a false positive neither acknowledges nor un-bookmarks it. These
//! three are shared by every user; [`search`] has the one that is not.

pub(super) mod search;

use std::sync::Arc;

use falcon_core::ReviewItemId;
use falcon_db::{DetectionFilter, ReviewFilter, ReviewMark};
use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use crate::auth::Principal;
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::routes::camera_groups::camera_filter;
use crate::routes::{MAX_LIMIT, Page};
use crate::security::{Caller, Operate, View, principal};
use crate::types::{DetectionEvent, ReviewItem, ReviewSeverity};

/// Which review items to list. Every filter is optional; none lists all.
#[derive(Debug, Default, Schema, QueryParams)]
pub(crate) struct ReviewQuery {
    /// Only this camera's items.
    pub camera_id: Option<Uuid>,
    /// Only items of this camera group's members the caller may see; a
    /// group the caller may not see matches nothing.
    pub group_id: Option<Uuid>,
    /// Only alerts, or only detections.
    pub severity: Option<ReviewSeverity>,
    /// Only items that started at or after this instant.
    pub since: Option<Timestamp>,
    /// Only items that started before this instant.
    pub until: Option<Timestamp>,
    /// `true` only acknowledged items, `false` only the rest.
    pub acknowledged: Option<bool>,
    /// `true` only bookmarked items, `false` only the rest.
    pub bookmarked: Option<bool>,
    /// `true` only false positives, `false` only the rest.
    pub false_positive: Option<bool>,
    /// Rows to return: 50 when absent, at most 500.
    pub limit: Option<u32>,
    /// Rows to skip: 0 when absent.
    pub offset: Option<u32>,
}

/// What `/review/{review_item_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct ReviewPath {
    pub review_item_id: Uuid,
}

/// Fill in the descriptions `items` have.
pub(super) async fn describe(
    api: &ApiContext,
    items: impl IntoIterator<Item = &mut ReviewItem>,
) -> Result<(), ApiError> {
    let items: Vec<&mut ReviewItem> = items.into_iter().collect();
    let ids: Vec<ReviewItemId> = items
        .iter()
        .map(|item| ReviewItemId::from_uuid(item.id))
        .collect();
    let mut texts = api
        .descriptions
        .of(&ids)
        .await
        .map_err(|e| ApiError::internal("read descriptions", &e))?;
    for (item, id) in items.into_iter().zip(ids) {
        item.description = texts.remove(&id);
    }
    Ok(())
}

/// A review item of a camera the caller may see; any other is a 404.
pub(super) async fn load(
    api: &ApiContext,
    caller: &Principal,
    id: ReviewItemId,
) -> Result<ReviewItem, ApiError> {
    let mut item = api
        .repositories
        .reviews
        .get(id)
        .await?
        .filter(|row| caller.cameras.allows(row.camera_id))
        .map(ReviewItem::from)
        .ok_or_else(|| ApiError::NotFound("review item not found".into()))?;
    describe(api, [&mut item]).await?;
    Ok(item)
}

/// Set or clear one mark, then answer the item as it now stands.
async fn mark(
    api: &ApiContext,
    caller: Scoped<Caller, Operate>,
    id: Uuid,
    mark: ReviewMark,
    set: bool,
) -> Result<Json<ReviewItem>, ApiError> {
    let caller = principal(caller.into_inner());
    let id = ReviewItemId::from_uuid(id);
    load(api, &caller, id).await?;
    api.repositories
        .reviews
        .set_mark(id, mark, set.then(Timestamp::now))
        .await?;
    Ok(Json(load(api, &caller, id).await?))
}

/// Lists review items, newest first.
#[kynos::get("/review")]
pub(crate) async fn list_review_items(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(query): Query<ReviewQuery>,
) -> Result<Json<Vec<ReviewItem>>, ApiError> {
    let caller = principal(caller.into_inner());
    let page = Page {
        limit: query.limit,
        offset: query.offset,
    };
    let cameras = camera_filter(&api, &caller, query.group_id).await?;
    let filter = ReviewFilter {
        camera_id: query.camera_id.map(Into::into),
        severity: query.severity.map(Into::into),
        since: query.since,
        until: query.until,
        acknowledged: query.acknowledged,
        bookmarked: query.bookmarked,
        false_positive: query.false_positive,
        cameras,
        ..ReviewFilter::default()
    };
    let rows = api
        .repositories
        .reviews
        .list(&filter, page.limit(), page.offset())
        .await?;
    let mut items: Vec<ReviewItem> = rows.into_iter().map(ReviewItem::from).collect();
    describe(&api, &mut items).await?;
    Ok(Json(items))
}

/// One review item.
#[kynos::get("/review/{review_item_id}")]
pub(crate) async fn get_review_item(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ReviewPath>,
) -> Result<Json<ReviewItem>, ApiError> {
    let caller = principal(caller.into_inner());
    Ok(Json(
        load(&api, &caller, ReviewItemId::from_uuid(path.review_item_id)).await?,
    ))
}

/// The detections reported under a review item, newest first: at most one
/// per label within the detection debounce, so fewer than the objects it
/// tracked.
#[kynos::get("/review/{review_item_id}/detections")]
pub(crate) async fn list_review_item_detections(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ReviewPath>,
) -> Result<Json<Vec<DetectionEvent>>, ApiError> {
    let caller = principal(caller.into_inner());
    let id = ReviewItemId::from_uuid(path.review_item_id);
    load(&api, &caller, id).await?;
    let filter = DetectionFilter {
        review_item_id: Some(id),
        ..DetectionFilter::default()
    };
    let rows = api
        .repositories
        .detections
        .list(&filter, MAX_LIMIT, 0)
        .await?;
    Ok(Json(rows.into_iter().map(DetectionEvent::from).collect()))
}

/// Marks a review item acknowledged now.
#[kynos::put("/review/{review_item_id}/acknowledged")]
pub(crate) async fn acknowledge_review_item(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ReviewPath>,
) -> Result<Json<ReviewItem>, ApiError> {
    mark(
        &api,
        caller,
        path.review_item_id,
        ReviewMark::Acknowledged,
        true,
    )
    .await
}

/// Clears a review item's acknowledgement.
#[kynos::delete("/review/{review_item_id}/acknowledged")]
pub(crate) async fn unacknowledge_review_item(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ReviewPath>,
) -> Result<Json<ReviewItem>, ApiError> {
    mark(
        &api,
        caller,
        path.review_item_id,
        ReviewMark::Acknowledged,
        false,
    )
    .await
}

/// Bookmarks a review item.
#[kynos::put("/review/{review_item_id}/bookmarked")]
pub(crate) async fn bookmark_review_item(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ReviewPath>,
) -> Result<Json<ReviewItem>, ApiError> {
    mark(
        &api,
        caller,
        path.review_item_id,
        ReviewMark::Bookmarked,
        true,
    )
    .await
}

/// Removes a review item's bookmark.
#[kynos::delete("/review/{review_item_id}/bookmarked")]
pub(crate) async fn unbookmark_review_item(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ReviewPath>,
) -> Result<Json<ReviewItem>, ApiError> {
    mark(
        &api,
        caller,
        path.review_item_id,
        ReviewMark::Bookmarked,
        false,
    )
    .await
}

/// Marks a review item a false positive.
#[kynos::put("/review/{review_item_id}/false-positive")]
pub(crate) async fn mark_review_item_false_positive(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ReviewPath>,
) -> Result<Json<ReviewItem>, ApiError> {
    mark(
        &api,
        caller,
        path.review_item_id,
        ReviewMark::FalsePositive,
        true,
    )
    .await
}

/// Clears a review item's false-positive mark.
#[kynos::delete("/review/{review_item_id}/false-positive")]
pub(crate) async fn clear_review_item_false_positive(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ReviewPath>,
) -> Result<Json<ReviewItem>, ApiError> {
    mark(
        &api,
        caller,
        path.review_item_id,
        ReviewMark::FalsePositive,
        false,
    )
    .await
}
