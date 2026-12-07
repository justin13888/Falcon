//! `/api/detections` and `/api/audio-events`: what analysis found, newest
//! first, and acknowledging it.

use std::sync::Arc;

use falcon_core::EventId;
use falcon_db::{AudioFilter, DetectionFilter};
use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use crate::context::ApiContext;
use crate::error::ApiError;
use crate::routes::Page;
use crate::routes::camera_groups::camera_filter;
use crate::security::{Caller, Operate, View, principal};
use crate::types::{AudioEvent, DetectionEvent};

/// Which events to list. Every filter is optional; none lists everything.
#[derive(Debug, Default, Schema, QueryParams)]
pub(crate) struct EventQuery {
    /// Only this camera's events.
    pub camera_id: Option<Uuid>,
    /// Only events of this camera group's members the caller may see; a
    /// group the caller may not see matches nothing.
    pub group_id: Option<Uuid>,
    /// Only events with this label (`person`, `car`, `glass_break`, ...).
    pub label: Option<String>,
    /// Only events at or after this instant.
    pub since: Option<Timestamp>,
    /// Only events before this instant.
    pub until: Option<Timestamp>,
    /// Only events nobody has acknowledged.
    pub only_unacknowledged: Option<bool>,
    /// Rows to return: 50 when absent, at most 500.
    pub limit: Option<u32>,
    /// Rows to skip: 0 when absent.
    pub offset: Option<u32>,
}

impl EventQuery {
    fn page(&self) -> Page {
        Page {
            limit: self.limit,
            offset: self.offset,
        }
    }
}

/// What `/{kind}/{event_id}/acknowledge` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct EventPath {
    pub event_id: Uuid,
}

/// Lists detections, newest first.
#[kynos::get("/detections")]
pub(crate) async fn list_detections(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(query): Query<EventQuery>,
) -> Result<Json<Vec<DetectionEvent>>, ApiError> {
    let caller = principal(caller.into_inner());
    let page = query.page();
    let filter = DetectionFilter {
        camera_id: query.camera_id.map(Into::into),
        label: query.label,
        since: query.since,
        until: query.until,
        only_unacknowledged: query.only_unacknowledged.unwrap_or(false),
        review_item_id: None,
        cameras: camera_filter(&api, &caller, query.group_id).await?,
    };
    let rows = api
        .repositories
        .detections
        .list(&filter, page.limit(), page.offset())
        .await?;
    Ok(Json(rows.into_iter().map(DetectionEvent::from).collect()))
}

/// Marks a detection acknowledged now.
///
/// A detection seen live may not be stored yet while the database is
/// unavailable; acknowledging it then is a 404.
#[kynos::post("/detections/{event_id}/acknowledge")]
pub(crate) async fn acknowledge_detection(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<EventPath>,
) -> Result<NoContent, ApiError> {
    let caller = principal(caller.into_inner());
    let id = EventId::from(path.event_id);
    let event = api.repositories.detections.get(id).await?;
    if !event.is_some_and(|e| caller.cameras.allows(e.camera_id)) {
        return Err(ApiError::NotFound("detection not found".into()));
    }
    api.repositories
        .detections
        .acknowledge(id, Timestamp::now())
        .await?;
    Ok(NoContent)
}

/// Lists sound events, newest first.
#[kynos::get("/audio-events")]
pub(crate) async fn list_audio_events(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(query): Query<EventQuery>,
) -> Result<Json<Vec<AudioEvent>>, ApiError> {
    let caller = principal(caller.into_inner());
    let page = query.page();
    let filter = AudioFilter {
        camera_id: query.camera_id.map(Into::into),
        label: query.label,
        since: query.since,
        until: query.until,
        only_unacknowledged: query.only_unacknowledged.unwrap_or(false),
        cameras: camera_filter(&api, &caller, query.group_id).await?,
    };
    let rows = api
        .repositories
        .audio
        .list(&filter, page.limit(), page.offset())
        .await?;
    Ok(Json(rows.into_iter().map(AudioEvent::from).collect()))
}

/// Marks a sound event acknowledged now.
#[kynos::post("/audio-events/{event_id}/acknowledge")]
pub(crate) async fn acknowledge_audio_event(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<EventPath>,
) -> Result<NoContent, ApiError> {
    let caller = principal(caller.into_inner());
    let id = EventId::from(path.event_id);
    let event = api.repositories.audio.get(id).await?;
    if !event.is_some_and(|e| caller.cameras.allows(e.camera_id)) {
        return Err(ApiError::NotFound("audio event not found".into()));
    }
    api.repositories
        .audio
        .acknowledge(id, Timestamp::now())
        .await?;
    Ok(NoContent)
}
