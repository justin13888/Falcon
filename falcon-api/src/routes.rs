//! The REST operations, grouped by resource.
//!
//! Every operation lives under `/api` and requires a credential
//! ([`Caller`](crate::security::Caller)) holding the permission it names:
//! `view` to read and to keep one's own reviewed marks, `operate` to mark
//! events, hold footage and talk through cameras, `admin` to configure. A
//! resource on a camera the caller is not granted answers 404. A few
//! operations take no credential: `/version`, because the AGPL source offer
//! must not demand one, and sign-in and first-run setup, which issue one.

mod alerts;
mod auth;
mod camera_groups;
mod camera_recording;
mod cameras;
mod events;
mod export;
mod faces;
mod holds;
mod me;
mod oidc;
mod recordings;
mod review;
mod search;
mod settings;
mod stills;
mod stream;
mod system;
mod talk;
mod users;

use falcon_core::EventId;
use jiff::Timestamp;
use kynos::middleware::catch_panic::Propagate;
use kynos::middleware::limits::body_size::BodySize;
use kynos::middleware::stack::Cons;
use kynos::prelude::*;

use falcon_core::CameraId;

use crate::auth::Principal;
use crate::context::{Api, ApiContext};
use crate::error::ApiError;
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

/// Refuse a camera the caller is not granted as a 404, so its existence
/// does not leak.
pub(crate) fn require_camera(caller: &Principal, camera: CameraId) -> Result<(), ApiError> {
    if caller.cameras.allows(camera) {
        Ok(())
    } else {
        Err(ApiError::NotFound("camera not found".into()))
    }
}

/// The router's type, which names the one interceptor on it: the body limit
/// of a face enrollment.
pub type ApiRouter = Router<Api, Propagate, (), Cons<BodySize, ()>>;

/// Every operation, under one router: the server, the OpenAPI document and
/// the tests all assemble the same thing.
#[must_use]
pub(crate) fn router() -> ApiRouter {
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
                    cameras::renew_stream_token,
                ])
                .mount(kynos::routes![
                    camera_recording::get_camera_recording,
                    camera_recording::set_camera_recording,
                    camera_recording::clear_camera_recording,
                ])
                .mount(kynos::routes![
                    recordings::list_recordings,
                    recordings::get_recording,
                    recordings::list_segments,
                    recordings::playback_timeline,
                ])
                .mount(kynos::routes![
                    export::camera_clip,
                    export::create_export,
                    export::list_exports,
                    export::get_export,
                    export::download_export,
                    export::export_manifest,
                    export::export_signing_key,
                    export::delete_export,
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
                    faces::enroll_face
                        .intercept(BodySize::new(crate::host::MAX_ENROLLMENT_BODY as u64)),
                    faces::rename_face_identity,
                    faces::delete_face_identity,
                    faces::delete_face_enrollment,
                    faces::list_face_matches,
                ])
                .mount(kynos::routes![
                    system::discover_cameras,
                    system::system_health,
                    system::audit_log,
                ])
                .mount(kynos::routes![
                    settings::get_settings,
                    settings::update_settings,
                ])
                .mount(kynos::routes![
                    auth::login,
                    auth::logout,
                    auth::setup_status,
                    auth::setup,
                ])
                .mount(kynos::routes![
                    me::me,
                    me::change_password,
                    me::list_my_sessions,
                    me::revoke_my_session,
                    me::list_my_tokens,
                    me::create_my_token,
                    me::revoke_my_token,
                ])
                .mount(kynos::routes![
                    users::list_users,
                    users::create_user,
                    users::get_user,
                    users::update_user,
                    users::delete_user,
                    users::get_user_cameras,
                    users::set_user_cameras,
                    users::revoke_user_sessions,
                ])
                .mount(kynos::routes![
                    alerts::list_alert_rules,
                    alerts::create_alert_rule,
                    alerts::get_alert_rule,
                    alerts::update_alert_rule,
                    alerts::delete_alert_rule,
                    alerts::list_alert_channels,
                    alerts::create_alert_channel,
                    alerts::delete_alert_channel,
                    alerts::list_alert_notifications,
                    alerts::get_alert_notification,
                    alerts::send_test_alert,
                    alerts::get_arming,
                    alerts::set_arming,
                ])
                // Mounted last so the committed document grows at its end.
                .mount(kynos::routes![
                    camera_groups::list_camera_groups,
                    camera_groups::create_camera_group,
                    camera_groups::get_camera_group,
                    camera_groups::update_camera_group,
                    camera_groups::delete_camera_group,
                    users::get_user_camera_groups,
                    users::set_user_camera_groups,
                ])
                .mount(kynos::routes![
                    system::camera_health,
                    system::storage_health
                ])
                .mount(kynos::routes![
                    holds::hold_camera_range,
                    holds::hold_review_item,
                    holds::list_holds,
                    holds::get_hold,
                    holds::delete_hold,
                    stills::list_stills,
                    stills::still_image,
                    stills::camera_snapshot,
                ])
                .mount(kynos::routes![
                    review::search::search_review_items,
                    review::search::summarize_review_items,
                    review::search::mark_review_item_reviewed,
                    review::search::clear_review_item_reviewed,
                ])
                .mount(kynos::routes![
                    recordings::camera_activity,
                    recordings::footage_deletions,
                ])
                .mount(kynos::routes![
                    faces::list_face_sightings,
                    faces::unassigned::list_unassigned_faces,
                    faces::unassigned::unassigned_face_image,
                    faces::unassigned::delete_unassigned_face,
                    faces::unassigned::assign_faces,
                ])
                .mount(kynos::routes![cameras::check_camera])
                .mount(kynos::routes![search::search_events])
                .mount(kynos::routes![talk::talk_to_camera])
                .mount(kynos::routes![alerts::get_push_key])
                .mount(kynos::routes![oidc::begin, oidc::callback]),
        )
        .mount(kynos::routes![system::version])
}

/// Write one audit entry for an administrative write that committed. The
/// request's client IP, when the host established one, is recorded in
/// `details_json` as `client_ip`. Warn-only: a failed insert never fails the
/// operation.
pub(crate) async fn record_audit(
    api: &ApiContext,
    caller: &Principal,
    action: &str,
    resource: &str,
    resource_id: Option<String>,
) {
    write_audit(api, caller.actor(), action, resource, resource_id, None).await;
}

/// [`record_audit`] for an actor that is not an authenticated caller, such
/// as a failed sign-in, with `extra` members merged into `details_json`.
pub(crate) async fn write_audit(
    api: &ApiContext,
    actor: String,
    action: &str,
    resource: &str,
    resource_id: Option<String>,
    extra: Option<serde_json::Map<String, serde_json::Value>>,
) {
    let mut details = extra.unwrap_or_default();
    if let Some(ip) = RequestMeta::current().client_ip {
        details.insert("client_ip".into(), ip.to_string().into());
    }
    let entry = falcon_db::AuditLogEntry {
        id: EventId::new(),
        occurred_at: Timestamp::now(),
        actor,
        action: action.into(),
        resource: resource.into(),
        resource_id,
        details: (!details.is_empty()).then_some(serde_json::Value::Object(details)),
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
