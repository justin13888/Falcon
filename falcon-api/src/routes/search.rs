//! `GET /api/search`: events searched in words (adr/0081).

use std::sync::Arc;

use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use super::Page;
use crate::context::{ApiContext, EventQuery};
use crate::error::ApiError;
use crate::routes::camera_groups::camera_filter;
use crate::security::{Caller, View, principal};
use crate::types::SearchMatch;

/// Longest text searched for, in characters. The model reads some 75 words
/// at most.
const MAX_QUERY: usize = 1000;

/// What to search for, and among which events.
#[derive(Debug, Schema, QueryParams)]
pub(crate) struct SearchQuery {
    /// What the picture shows, in English, such as "a person carrying a
    /// parcel": 1 to 1000 characters, of which about the first 75 words
    /// count.
    pub query: String,
    /// Only this camera's events.
    pub camera_id: Option<Uuid>,
    /// Only events of this camera group's members the caller may see; a
    /// group the caller may not see matches nothing.
    pub group_id: Option<Uuid>,
    /// Only thumbnails taken at or after this instant.
    pub since: Option<Timestamp>,
    /// Only thumbnails taken before this instant.
    pub until: Option<Timestamp>,
    /// Matches to return: 50 when absent, at most 500.
    pub limit: Option<u32>,
}

/// Finds events by what their thumbnails show, best match first.
///
/// Answers 503 while search is off or one of its models is missing. A new
/// thumbnail is found shortly after its event ends; after search is turned
/// on, older ones follow, newest first.
#[kynos::get("/search")]
pub(crate) async fn search_events(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<Vec<SearchMatch>>, ApiError> {
    let caller = principal(caller.into_inner());
    let text = query.query.trim();
    if text.is_empty() || text.chars().count() > MAX_QUERY {
        return Err(ApiError::BadRequest(format!(
            "query must be 1 to {MAX_QUERY} characters"
        )));
    }
    let searcher = api.event_search.as_ref().ok_or_else(|| {
        ApiError::Unavailable(
            "searching events in words needs search.enabled and the CLIP models".into(),
        )
    })?;
    let mut cameras = camera_filter(&api, &caller, query.group_id).await?;
    if let Some(camera) = query.camera_id.map(Into::into) {
        let allowed = cameras.is_none_or(|cameras| cameras.contains(&camera));
        cameras = Some(if allowed { vec![camera] } else { Vec::new() });
    }
    let page = Page {
        limit: query.limit,
        offset: None,
    };
    let matches = searcher
        .search(&EventQuery {
            text: text.to_owned(),
            cameras,
            since: query.since,
            until: query.until,
            limit: page.limit(),
        })
        .await
        .map_err(|e| ApiError::internal("search events", &e))?;
    Ok(Json(matches.into_iter().map(Into::into).collect()))
}
