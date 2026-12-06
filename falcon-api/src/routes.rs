//! The REST operations, grouped by resource.
//!
//! Every operation lives under `/api` and requires a bearer token
//! ([`FalconToken`](crate::security::FalconToken)); writes that configure the
//! system also require the `admin` role. `/version` is the one exception:
//! the AGPL source offer must not demand credentials.

mod cameras;
mod events;
mod faces;
mod recordings;
mod review;
mod stream;
mod system;

use falcon_core::EventId;
use jiff::Timestamp;
use kynos::prelude::*;

use crate::auth::User;
use crate::context::{Api, ApiContext};
use crate::request::RequestMeta;

/// Rows a list returns when the request names no `limit`.
pub const DEFAULT_LIMIT: u32 = 50;
/// The most rows one page holds. A larger `limit` is clamped, not refused.
pub const MAX_LIMIT: u32 = 500;

/// Where the API is mounted. Every operation but `/version` is under it.
pub(crate) const PREFIX: &str = "/api";

/// Which page of a list to return.
#[derive(Debug, Default, Schema, QueryParams)]
pub(crate) struct Page {
    /// Rows to return: 50 when absent, at most 500.
    pub limit: Option<u32>,
    /// Rows to skip: 0 when absent.
    pub offset: Option<u32>,
}

impl Page {
    /// The limit under the pinned policy: absent is 50, above 500 clamps.
    #[must_use]
    pub(crate) fn limit(&self) -> u32 {
        self.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT)
    }

    #[must_use]
    pub(crate) fn offset(&self) -> u32 {
        self.offset.unwrap_or(0)
    }
}

/// Every operation, under one router: the server, the OpenAPI document and
/// the tests all assemble the same thing.
#[must_use]
pub(crate) fn router() -> Router<Api> {
    Router::<Api>::new()
        .group(
            Group::new(PREFIX)
                .mount(kynos::routes![
                    cameras::list_cameras,
                    cameras::add_camera,
                    cameras::get_camera,
                    cameras::update_camera,
                    cameras::remove_camera,
                    cameras::set_camera_zones,
                    cameras::clear_camera_zones,
                    cameras::set_camera_masks,
                    cameras::clear_camera_masks,
                    cameras::live_stream,
                ])
                .mount(kynos::routes![
                    recordings::list_recordings,
                    recordings::get_recording,
                    recordings::list_segments,
                    recordings::playback_timeline,
                ])
                .mount(kynos::routes![
                    events::list_detections,
                    events::acknowledge_detection,
                    events::list_audio_events,
                    events::acknowledge_audio_event,
                    stream::event_stream,
                ])
                .mount(kynos::routes![
                    review::list_review_items,
                    review::get_review_item,
                    review::list_review_item_detections,
                    review::acknowledge_review_item,
                    review::unacknowledge_review_item,
                    review::bookmark_review_item,
                    review::unbookmark_review_item,
                    review::mark_review_item_false_positive,
                    review::clear_review_item_false_positive,
                ])
                .mount(kynos::routes![
                    faces::list_face_identities,
                    faces::enroll_face,
                    faces::rename_face_identity,
                    faces::delete_face_identity,
                    faces::delete_face_enrollment,
                    faces::list_face_matches,
                ])
                .mount(kynos::routes![
                    system::me,
                    system::discover_cameras,
                    system::system_health,
                    system::audit_log,
                ]),
        )
        .mount(kynos::routes![system::version])
}

/// Write one audit entry for an administrative write that committed. The
/// request's client IP, when the host established one, is recorded in
/// `details_json` as `client_ip`. Warn-only: a failed insert never fails the
/// operation (api/graphql.md D2).
pub(crate) async fn record_audit(
    api: &ApiContext,
    user: &User,
    action: &str,
    resource: &str,
    resource_id: Option<String>,
) {
    let details = RequestMeta::current()
        .client_ip
        .map(|ip| serde_json::json!({ "client_ip": ip.to_string() }));
    let entry = falcon_db::AuditLogEntry {
        id: EventId::new(),
        occurred_at: Timestamp::now(),
        actor: format!("user:{}", user.sub),
        action: action.into(),
        resource: resource.into(),
        resource_id,
        details,
    };
    if let Err(e) = api.repositories.audit.record(&entry).await {
        tracing::warn!(error = %e, "audit log insert failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_defaults_and_clamps() {
        let page = Page::default();
        assert_eq!((page.limit(), page.offset()), (50, 0));
        let page = Page {
            limit: Some(10_000),
            offset: Some(7),
        };
        assert_eq!((page.limit(), page.offset()), (500, 7));
        let page = Page {
            limit: Some(3),
            offset: None,
        };
        assert_eq!(page.limit(), 3);
    }
}
