//! `/api/cameras`: the cameras Falcon records, their settings, zones and
//! live streams.
//!
//! A camera's whole configuration lives in the database (adr/0046). Every
//! write commits first and then asks the server's reconciler, through
//! [`CameraLifecycle`](crate::CameraLifecycle), to make the running camera
//! match, so a change takes effect without a restart. A camera whose chain
//! cannot start stays stored, marked unhealthy with the reason.

use std::sync::Arc;

use falcon_core::{
    CameraConfig, CameraId, CameraIdentity, CameraPassword, CameraState as CoreCameraState,
    MaskConfig, RtspTransport, ZoneConfig,
};
use falcon_db::{CameraRecord, DbError};
use falcon_storage::CameraCredentials;
use jiff::Timestamp;
use kynos::prelude::*;
use uuid::Uuid;

use super::{Page, record_audit};
use crate::auth::{CameraAccess, Principal};
use crate::camera_check::{CameraCheckError, CameraCheckTarget};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Admin, Caller, View, principal};
use crate::types::{
    AddCamera, Camera, CameraCheck, CameraCredentialsInput, CheckCamera, LiveStream, SetMasks,
    SetZones, StreamKind, StreamToken, UpdateCamera,
};

/// What `/cameras/{camera_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct CameraPath {
    pub camera_id: Uuid,
}

/// Refuse a URL that carries credentials: they belong in the sealed
/// `credentials`, never in a column read back in clear (adr/0046).
fn refuse_userinfo(field: &str, url: &url::Url) -> Result<(), ApiError> {
    if url.username().is_empty() && url.password().is_none() {
        Ok(())
    } else {
        Err(ApiError::BadRequest(format!(
            "{field} must not carry credentials; send them as `credentials`"
        )))
    }
}

/// Refuse a camera URL the ingest cannot run before anything is written.
fn validate_camera_url(url: &str) -> Result<url::Url, ApiError> {
    let parsed = url::Url::parse(url)
        .map_err(|e| ApiError::BadRequest(format!("invalid camera url: {e}")))?;
    match parsed.scheme() {
        "rtsp" | "synthetic" => {}
        _ => {
            return Err(ApiError::BadRequest(
                "camera.url scheme must be rtsp or synthetic".into(),
            ));
        }
    }
    refuse_userinfo("camera.url", &parsed)?;
    Ok(parsed)
}

fn parse_transport(transport: &str) -> Result<RtspTransport, ApiError> {
    match transport {
        "tcp" => Ok(RtspTransport::Tcp),
        "udp" => Ok(RtspTransport::Udp),
        _ => Err(ApiError::BadRequest(
            "camera.transport must be tcp or udp".into(),
        )),
    }
}

/// A zone or mask rule's failure as the 400 it answers, its message the
/// rule's.
macro_rules! rule_error {
    ($e:expr) => {
        ApiError::BadRequest(
            $e.message
                .as_ref()
                .map_or_else(|| $e.code.to_string(), ToString::to_string),
        )
    };
}

/// Run exactly the loader's zone validation, with its messages.
fn validate_zones(zones: &[ZoneConfig]) -> Result<(), ApiError> {
    falcon_core::validate_camera_zones(zones).map_err(|e| rule_error!(e))
}

/// The same validation for masks (adr/0038).
fn validate_masks(masks: &[MaskConfig]) -> Result<(), ApiError> {
    falcon_core::validate_camera_masks(masks).map_err(|e| rule_error!(e))
}

/// Check a record as the reconciler will run it: every range and
/// cross-field rule of the camera, and no credentials inside any URL.
fn validate_record(record: &CameraRecord) -> Result<(), ApiError> {
    let url = validate_camera_url(&record.camera.url)?;
    let transport = parse_transport(&record.camera.transport)?;
    for (field, url) in [
        ("settings.substream_url", &record.settings.substream_url),
        ("settings.onvif_url", &record.settings.onvif_url),
    ] {
        if let Some(url) = url {
            refuse_userinfo(field, url)?;
        }
    }
    let mut cfg = CameraConfig::from_parts(
        CameraIdentity {
            id: record.camera.id,
            name: record.camera.name.clone(),
            url,
            transport,
        },
        record.settings.clone(),
        record.zones.clone(),
        record.masks.clone(),
    );
    if record.credentials_sealed.is_some() {
        cfg.username = Some(String::new());
        cfg.password = Some(CameraPassword::new(String::new()));
    }
    cfg.check()
        .map_err(|e| ApiError::BadRequest(format!("camera settings: {e}")))
}

/// Seal `input` for `camera`, refusing the write when the master key
/// cannot be read.
async fn seal(
    api: &ApiContext,
    camera: CameraId,
    input: CameraCredentialsInput,
) -> Result<Vec<u8>, ApiError> {
    if input.username.is_empty() {
        return Err(ApiError::BadRequest(
            "credentials.username must not be empty".into(),
        ));
    }
    api.credentials.check_key().await.map_err(|e| {
        ApiError::Unavailable(format!(
            "camera credentials are sealed under the master key, which cannot be read: {e}. \
             Configure storage.encryption.key_vault"
        ))
    })?;
    let credentials = CameraCredentials {
        username: input.username,
        password: CameraPassword::new(input.password),
    };
    api.credentials
        .seal(camera, &credentials)
        .await
        .map_err(|e| ApiError::internal("seal camera credentials", &e))
}

async fn load(api: &ApiContext, id: CameraId) -> Result<CameraRecord, ApiError> {
    api.repositories
        .cameras
        .get_record(id)
        .await?
        .ok_or_else(|| ApiError::NotFound("camera not found".into()))
}

/// A camera the caller may see; any other is a 404, so a camera's existence
/// does not leak past its grants.
pub(crate) async fn load_visible(
    api: &ApiContext,
    caller: &Principal,
    id: CameraId,
) -> Result<falcon_db::Camera, ApiError> {
    if !caller.cameras.allows(id) {
        return Err(ApiError::NotFound("camera not found".into()));
    }
    Ok(load(api, id).await?.camera)
}

/// Apply the committed camera, then read it back with the state applying
/// left. A chain that could not start is not the request's failure: the
/// camera is stored, unhealthy, with the reason in `state_detail`.
async fn apply(api: &ApiContext, id: CameraId) -> Result<Camera, ApiError> {
    if let Err(e) = api.camera_lifecycle.camera_changed(id).await {
        tracing::warn!(camera_id = %id, error = %e, "camera stored but its chain did not start");
    }
    Ok(Camera::new(load(api, id).await?))
}

/// One page of the cameras the caller may see, ordered by name.
pub(super) async fn visible_page(
    api: &ApiContext,
    caller: &Principal,
    page: &Page,
) -> Result<Vec<falcon_db::Camera>, ApiError> {
    match &caller.cameras {
        CameraAccess::All => Ok(api
            .repositories
            .cameras
            .list(page.limit(), page.offset())
            .await?),
        // A grant set is a handful of cameras: read each and page in memory.
        CameraAccess::Only(granted) => {
            let mut rows = Vec::with_capacity(granted.len());
            for id in granted {
                if let Some(row) = api.repositories.cameras.get(*id).await? {
                    rows.push(row);
                }
            }
            rows.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(rows
                .into_iter()
                .skip(page.offset() as usize)
                .take(page.limit() as usize)
                .collect())
        }
    }
}

/// Lists the cameras the caller may see, ordered by name.
#[kynos::get("/cameras")]
pub(crate) async fn list_cameras(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<Camera>>, ApiError> {
    let caller = principal(caller.into_inner());
    let rows = visible_page(&api, &caller, &page).await?;
    let mut cameras = Vec::with_capacity(rows.len());
    for row in rows {
        // A camera deleted between the list and the read is skipped.
        if let Some(record) = api.repositories.cameras.get_record(row.id).await? {
            cameras.push(Camera::new(record));
        }
    }
    Ok(Json(cameras))
}

/// Adds a camera and starts recording it.
///
/// Absent settings take their defaults. A camera whose chain cannot start
/// is still added, unhealthy, and retried when it is next changed.
#[kynos::post("/cameras")]
pub(crate) async fn add_camera(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(input): Json<AddCamera>,
) -> Result<Created<Json<Camera>>, ApiError> {
    let user = principal(caller.into_inner());
    let AddCamera {
        name,
        url,
        transport,
        settings,
        credentials,
    } = input;
    let now = Timestamp::now();
    let id = CameraId::new();
    let settings = settings
        .unwrap_or_default()
        .apply(falcon_core::CameraSettings::default())
        .map_err(ApiError::BadRequest)?;
    let mut record = CameraRecord {
        camera: falcon_db::Camera {
            id,
            name,
            url,
            transport: transport.unwrap_or_else(|| "tcp".to_owned()),
            state: CoreCameraState::Disabled,
            state_detail: None,
            created_at: now,
            updated_at: now,
        },
        settings,
        zones: Vec::new(),
        masks: Vec::new(),
        credentials_sealed: None,
        config_revision: 0,
    };
    if credentials.is_some() {
        // Validated as it will run before the key is touched.
        record.credentials_sealed = Some(Vec::new());
    }
    validate_record(&record)?;
    if let Some(credentials) = credentials {
        record.credentials_sealed = Some(seal(&api, id, credentials).await?);
    }
    api.repositories.cameras.create_record(&record).await?;
    record_audit(&api, &user, "camera.create", "camera", Some(id.to_string())).await;
    tracing::info!(camera_id = %id, "camera added");
    let camera = apply(&api, id).await?;
    // `relative_uri` is relative to the group, so the prefix is added here.
    let location = format!(
        "{}{}",
        super::PREFIX,
        get_camera::relative_uri(CameraPath {
            camera_id: id.as_uuid(),
        })
    )
    .parse::<http::Uri>()
    .map_err(|e| ApiError::internal("camera location", &e))?;
    Ok(Created::at(location, Json(camera)))
}

/// Checks a camera without adding it: the stages and checks of `falcon
/// camera doctor`, inference excepted.
///
/// It answers once the check is done, which takes up to 90 seconds; ending
/// the request ends the check. A camera that fails its checks is a 200 whose
/// `verdict` is `fail`. One camera is checked at a time, and a second request
/// is a 409. Admin-only, because it makes the server connect to any address.
#[kynos::post("/camera-checks")]
pub(crate) async fn check_camera(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Json(input): Json<CheckCamera>,
) -> Result<Json<CameraCheck>, ApiError> {
    let user = principal(caller.into_inner());
    let target = check_target(input)?;
    record_audit(&api, &user, "camera.check", "camera", None).await;
    match api.camera_checker.check(target).await {
        Ok(check) => Ok(Json(check)),
        Err(e @ CameraCheckError::Busy) => Err(ApiError::Conflict(e.to_string())),
        Err(e @ (CameraCheckError::Unavailable | CameraCheckError::TimedOut)) => {
            Err(ApiError::Unavailable(e.to_string()))
        }
        Err(CameraCheckError::Failed(why)) => Err(ApiError::internal("check a camera", &why)),
    }
}

/// `input` as the checker takes it, refusing what adding the camera would.
fn check_target(input: CheckCamera) -> Result<CameraCheckTarget, ApiError> {
    let CheckCamera {
        url,
        substream_url,
        onvif_url,
        transport,
        credentials,
    } = input;
    let url = validate_camera_url(&url)?;
    let optional = |field: &str, value: Option<String>, schemes: &[&str]| -> Result<_, ApiError> {
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            return Ok(None);
        };
        let url = url::Url::parse(&value)
            .map_err(|e| ApiError::BadRequest(format!("{field}: invalid url: {e}")))?;
        refuse_scheme(field, &url, schemes)?;
        refuse_userinfo(field, &url)?;
        Ok(Some(url))
    };
    refuse_scheme("url", &url, &["rtsp"])?;
    Ok(CameraCheckTarget {
        substream_url: optional("substream_url", substream_url, &["rtsp"])?,
        onvif_url: optional("onvif_url", onvif_url, &["http", "https"])?,
        url,
        transport: parse_transport(transport.as_deref().unwrap_or("tcp"))?,
        credentials: credentials.map(|c| (c.username, CameraPassword::new(c.password))),
    })
}

/// Refuse a URL the check cannot open.
fn refuse_scheme(field: &str, url: &url::Url, schemes: &[&str]) -> Result<(), ApiError> {
    if schemes.contains(&url.scheme()) {
        return Ok(());
    }
    Err(ApiError::BadRequest(format!(
        "{field}: only {} URLs can be checked",
        schemes.join(" and ")
    )))
}

/// Reads one camera.
#[kynos::get("/cameras/{camera_id}")]
pub(crate) async fn get_camera(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<Camera>, ApiError> {
    let caller = principal(caller.into_inner());
    let id = CameraId::from(path.camera_id);
    if !caller.cameras.allows(id) {
        return Err(ApiError::NotFound("camera not found".into()));
    }
    Ok(Json(Camera::new(load(&api, id).await?)))
}

/// Changes a camera, and rebuilds its running chain on the result.
///
/// Absent fields keep their value. The change is committed and audited even
/// when the rebuild fails; the camera is then unhealthy with the reason.
#[kynos::patch("/cameras/{camera_id}")]
pub(crate) async fn update_camera(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Json(input): Json<UpdateCamera>,
) -> Result<Json<Camera>, ApiError> {
    let user = principal(caller.into_inner());
    let id = CameraId::from(path.camera_id);
    let UpdateCamera {
        name,
        url,
        transport,
        settings,
        credentials,
        clear_credentials,
    } = input;
    let clear_credentials = clear_credentials.unwrap_or(false);
    if clear_credentials && credentials.is_some() {
        return Err(ApiError::BadRequest(
            "send either credentials or clear_credentials, not both".into(),
        ));
    }
    let mut sealed = None;
    let mut attempt = 1;
    loop {
        let mut record = load(&api, id).await?;
        if let Some(name) = &name {
            record.camera.name.clone_from(name);
        }
        if let Some(url) = &url {
            record.camera.url.clone_from(url);
        }
        if let Some(transport) = &transport {
            record.camera.transport.clone_from(transport);
        }
        if let Some(patch) = &settings {
            record.settings = patch
                .clone()
                .apply(record.settings)
                .map_err(ApiError::BadRequest)?;
        }
        if clear_credentials {
            record.credentials_sealed = None;
        } else if credentials.is_some() && record.credentials_sealed.is_none() {
            record.credentials_sealed = Some(Vec::new());
        }
        validate_record(&record)?;
        if let Some(credentials) = &credentials {
            if sealed.is_none() {
                sealed = Some(seal(&api, id, credentials.clone()).await?);
            }
            record.credentials_sealed.clone_from(&sealed);
        }
        // The write names the revision the record was read at, so a zones,
        // masks, credentials or import write in between is never undone:
        // the patch is applied again to what that write left.
        match api.repositories.cameras.update_record(&record).await {
            Ok(_) => break,
            Err(DbError::Conflict { .. }) if attempt < PATCH_ATTEMPTS => attempt += 1,
            Err(e) => return Err(e.into()),
        }
    }
    record_audit(&api, &user, "camera.update", "camera", Some(id.to_string())).await;
    Ok(Json(apply(&api, id).await?))
}

/// How many times `PATCH /cameras/{id}` re-reads and re-applies itself when
/// another configuration write lands between its read and its write, before
/// it answers 409.
const PATCH_ATTEMPTS: u32 = 3;

/// Removes a camera and stops its chain. Its recorded footage is deleted
/// with it, so a camera with footage under a hold, or being exported, is a
/// 409.
#[kynos::delete("/cameras/{camera_id}")]
pub(crate) async fn remove_camera(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<NoContent, ApiError> {
    let user = principal(caller.into_inner());
    let id = CameraId::from(path.camera_id);
    api.repositories.cameras.delete(id).await?;
    record_audit(&api, &user, "camera.delete", "camera", Some(id.to_string())).await;
    if let Err(e) = api.camera_lifecycle.camera_removed(id).await {
        tracing::warn!(camera_id = %id, error = %e, "camera deleted but its chain did not stop");
    }
    Ok(NoContent)
}

/// Replaces a camera's motion zones and applies them to the running camera
/// (a recording boundary).
///
/// Validation is the loader's: the same rules and messages, including the
/// empty-mask rasterization error at the 320x180 analysis resolution.
#[kynos::put("/cameras/{camera_id}/zones")]
pub(crate) async fn set_camera_zones(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Json(input): Json<SetZones>,
) -> Result<Json<Camera>, ApiError> {
    let zones: Vec<ZoneConfig> = input.zones.into_iter().map(ZoneConfig::from).collect();
    write_zones(&api, caller, path.camera_id.into(), zones).await
}

/// Removes a camera's zones: motion anywhere in the frame counts.
#[kynos::delete("/cameras/{camera_id}/zones")]
pub(crate) async fn clear_camera_zones(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<Camera>, ApiError> {
    write_zones(&api, caller, path.camera_id.into(), Vec::new()).await
}

/// Persist the zones, audit, apply. The audit entry is written before the
/// camera is applied: the write committed, and its record must survive.
async fn write_zones(
    api: &ApiContext,
    caller: Scoped<Caller, Admin>,
    id: CameraId,
    zones: Vec<ZoneConfig>,
) -> Result<Json<Camera>, ApiError> {
    let user = principal(caller.into_inner());
    load(api, id).await?;
    validate_zones(&zones)?;
    let zones = (!zones.is_empty()).then_some(zones);
    api.repositories.cameras.set_zones(id, zones).await?;
    record_audit(api, &user, "camera.zones", "camera", Some(id.to_string())).await;
    Ok(Json(apply(api, id).await?))
}

/// Replaces a camera's analysis masks and applies them to the running
/// camera (a recording boundary). Masked pixels never reach motion
/// detection or inference; recorded footage is not masked (adr/0038).
#[kynos::put("/cameras/{camera_id}/masks")]
pub(crate) async fn set_camera_masks(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Json(input): Json<SetMasks>,
) -> Result<Json<Camera>, ApiError> {
    let masks: Vec<MaskConfig> = input.masks.into_iter().map(MaskConfig::from).collect();
    write_masks(&api, caller, path.camera_id.into(), masks).await
}

/// Removes a camera's masks: analysis sees the whole frame.
#[kynos::delete("/cameras/{camera_id}/masks")]
pub(crate) async fn clear_camera_masks(
    caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
) -> Result<Json<Camera>, ApiError> {
    write_masks(&api, caller, path.camera_id.into(), Vec::new()).await
}

/// [`write_zones`] for masks.
async fn write_masks(
    api: &ApiContext,
    caller: Scoped<Caller, Admin>,
    id: CameraId,
    masks: Vec<MaskConfig>,
) -> Result<Json<Camera>, ApiError> {
    let user = principal(caller.into_inner());
    load(api, id).await?;
    validate_masks(&masks)?;
    let masks = (!masks.is_empty()).then_some(masks);
    api.repositories.cameras.set_masks(id, masks).await?;
    record_audit(api, &user, "camera.masks", "camera", Some(id.to_string())).await;
    Ok(Json(apply(api, id).await?))
}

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
pub(super) fn issue_stream_token(api: &ApiContext, id: CameraId) -> (String, Timestamp) {
    api.auth.settings().stream_key.issue(id, Timestamp::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_url_schemes_are_restricted() {
        assert!(validate_camera_url("rtsp://cam/stream").is_ok());
        assert!(validate_camera_url("synthetic://x/y").is_ok());
        assert!(matches!(
            validate_camera_url("http://cam/stream"),
            Err(ApiError::BadRequest(m)) if m == "camera.url scheme must be rtsp or synthetic"
        ));
        assert!(matches!(
            validate_camera_url("not a url"),
            Err(ApiError::BadRequest(m)) if m.starts_with("invalid camera url")
        ));
    }

    /// Credentials inside a URL would be stored in clear (adr/0046).
    #[test]
    fn a_url_carrying_credentials_is_refused() {
        for url in [
            "rtsp://admin:secret@cam/s",
            "rtsp://admin@cam/s",
            "rtsp://:pw@cam/s",
        ] {
            assert!(
                matches!(validate_camera_url(url), Err(ApiError::BadRequest(m)) if m.contains("credentials")),
                "{url}"
            );
        }
    }

    #[test]
    fn transports_are_tcp_or_udp() {
        assert_eq!(parse_transport("tcp").unwrap(), RtspTransport::Tcp);
        assert_eq!(parse_transport("udp").unwrap(), RtspTransport::Udp);
        assert!(parse_transport("http").is_err());
    }
}
