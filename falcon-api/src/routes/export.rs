//! Clip export (adr/0042): a camera's footage over a range as one
//! progressive MP4, inline for up to 10 minutes and through an export job
//! for up to 6 hours, which can also make a timelapse (adr/0071). Both downloads answer `Range` and `If-Range`.

use std::sync::Arc;

use bytes::Bytes;
use falcon_core::{
    CameraId, ClipBody, ClipRange, EXPORT_MAX_SPAN, ExportError, ExportId, ExportJob, ExportState,
    INLINE_CLIP_MAX_SPAN, PortError,
};
use jiff::{SignedDuration, Timestamp};
use kynos::http::etag::ETag;
use kynos::http::media::MediaType;
use kynos::prelude::*;
use kynos::response::range::served::{Conditions, Delivery, Served};
use kynos::response::range::source::ByteSource;
use uuid::Uuid;

use super::cameras::CameraPath;
use super::require_camera;
use crate::auth::{Permission, Principal};
use crate::context::ApiContext;
use crate::copies::{audit, audit_download};
use crate::error::ApiError;
use crate::security::{Caller, View, principal};
use crate::types::{CreateExport, Export, ExportManifest, ExportSigningKey};

/// `video/mp4`, the one type a clip is sent as.
#[derive(Debug)]
pub(crate) struct Mp4;

impl MediaType for Mp4 {
    const MEDIA_TYPE: &'static str = "video/mp4";
}

/// What `/exports/{export_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct ExportPath {
    pub export_id: Uuid,
}

/// The range of an inline clip.
#[derive(Debug, Schema, QueryParams)]
pub(crate) struct ClipQuery {
    /// Start of the range, inclusive.
    pub from: Timestamp,
    /// End of the range, exclusive; after `from`, and at most 10 minutes
    /// on.
    pub to: Timestamp,
}

/// A clip as the source a ranged delivery reads.
struct ClipSource(Arc<dyn ClipBody>);

impl ByteSource for ClipSource {
    type Error = PortError;

    async fn complete_length(&self) -> Result<u64, PortError> {
        Ok(self.0.len())
    }

    async fn read_span(&self, first: u64, last: u64) -> Result<Bytes, PortError> {
        self.0.read(first, last).await
    }
}

/// Refuse an inverted range, or one longer than `max`, naming `longer` as
/// what to do instead.
fn check_range(
    from: Timestamp,
    to: Timestamp,
    max: SignedDuration,
    longer: &str,
) -> Result<(), ApiError> {
    if from >= to {
        return Err(ApiError::BadRequest(
            "invalid range: from must be before to".into(),
        ));
    }
    if to.duration_since(from) > max {
        return Err(ApiError::BadRequest(format!(
            "range exceeds the {} s maximum{longer}",
            max.as_secs()
        )));
    }
    Ok(())
}

/// Serve `clip` for the request's conditions, as an attachment.
async fn deliver(
    clip: Arc<dyn ClipBody>,
    conditions: &Conditions,
) -> Result<Delivery<Mp4>, ApiError> {
    let etag = ETag::strong(clip.etag());
    let filename = clip.filename().to_owned();
    Served::<_, Mp4>::new(ClipSource(clip))
        .etag(etag)
        .attachment(filename)
        .deliver(conditions)
        .await
        .map_err(|e| ApiError::internal("clip delivery", &e))
}

/// Downloads a camera's footage over `[from, to)` as one MP4, cut at the
/// keyframes either side of the range: up to 10 minutes. Gaps are closed
/// up. Answers `Range`, so a download resumes; a longer range is an export
/// job. A repeated range reuses its recent scan; while the server scans as
/// many clips as it may, a new range answers 503.
#[kynos::get("/cameras/{camera_id}/clip")]
pub(crate) async fn camera_clip(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Query(query): Query<ClipQuery>,
    conditions: Conditions,
) -> Result<Delivery<Mp4>, ApiError> {
    let caller = principal(caller.into_inner());
    let camera_id = CameraId::from(path.camera_id);
    require_camera(&caller, camera_id)?;
    check_range(
        query.from,
        query.to,
        INLINE_CLIP_MAX_SPAN,
        &format!("; export a longer range with POST /api/cameras/{camera_id}/exports"),
    )?;
    let range = ClipRange {
        camera_id,
        from: query.from,
        to: query.to,
    };
    let clip = api.exports.clip(range).await.map_err(export_error)?;
    let camera = ("camera", camera_id.to_string());
    audit_download(&api, &caller, "clip.download", camera, range).await;
    deliver(clip, &conditions).await
}

fn export_error(e: ExportError) -> ApiError {
    match e {
        ExportError::NoFootage => ApiError::NotFound("no footage in the range".into()),
        ExportError::QueueFull => {
            ApiError::Unavailable("the export queue is full; try again later".into())
        }
        ExportError::Busy => {
            ApiError::Unavailable("too many clips are being prepared; try again later".into())
        }
        ExportError::Unavailable => {
            ApiError::Unavailable("this server takes no exports at the moment; try again".into())
        }
        // A server sharing its database asks the recorder instead on this
        // status (adr/0075).
        e @ ExportError::StillRecording => ApiError::Unavailable(e.to_string()),
        ExportError::OutOfReach(e) => jobs_error(&e),
        ExportError::Failed(e) => ApiError::internal("clip export", &e),
    }
}

/// The public origin, for download URLs.
fn origin(api: &ApiContext) -> &str {
    api.public_origin.as_str().trim_end_matches('/')
}

/// Queues an export of a camera's footage over `[from, to)`, up to 6
/// hours, or a timelapse of it. Poll the job until it is ready, then
/// download it. A full queue, or a database that does not answer, is a 503,
/// and no job is kept. The server asked runs the job; where several share a
/// database, any of them answers for it, and it fails when its server is
/// gone.
#[kynos::post("/cameras/{camera_id}/exports")]
pub(crate) async fn create_export(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Json(body): Json<CreateExport>,
) -> Result<Accepted<Json<Export>>, ApiError> {
    let caller = principal(caller.into_inner());
    let camera_id = CameraId::from(path.camera_id);
    require_camera(&caller, camera_id)?;
    check_range(body.from, body.to, EXPORT_MAX_SPAN, "")?;
    let range = ClipRange {
        camera_id,
        from: body.from,
        to: body.to,
    };
    let timelapse = body
        .timelapse
        .map(|t| t.checked(range.span()))
        .transpose()
        .map_err(ApiError::BadRequest)?;
    let job = api
        .exports
        .submit(caller.actor(), range, timelapse)
        .await
        .map_err(export_error)?;
    let export = ("export", job.id.to_string());
    audit(&api, &caller, "export.create", export, range).await;
    Ok(Accepted::new(Json(Export::from_job(job, origin(&api)))))
}

/// The jobs, or what is kept of one in the database, are out of reach
/// (adr/0088). The cause is logged and withheld.
fn jobs_error(e: &PortError) -> ApiError {
    tracing::error!(error = %e, "the export jobs are out of reach");
    ApiError::Unavailable("the export jobs are out of reach at the moment; try again".into())
}

/// Whether `caller` may see `job`: its creator or an admin, still granted
/// its camera.
fn visible(caller: &Principal, job: &ExportJob) -> bool {
    (job.owner == caller.actor() || caller.has(Permission::Admin))
        && caller.cameras.allows(job.range.camera_id)
}

/// `id`'s job, when `caller` may see it; otherwise a 404.
async fn visible_job(
    api: &ApiContext,
    caller: &Principal,
    id: Uuid,
) -> Result<ExportJob, ApiError> {
    let job = api.exports.job(ExportId::from(id)).await;
    job.map_err(|e| jobs_error(&e))?
        .filter(|job| visible(caller, job))
        .ok_or_else(|| ApiError::NotFound("export not found".into()))
}

/// Lists the caller's export jobs, oldest first; an admin sees everyone's.
/// Finished jobs are listed until they expire.
#[kynos::get("/exports")]
pub(crate) async fn list_exports(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<Vec<Export>>, ApiError> {
    let caller = principal(caller.into_inner());
    let origin = origin(&api);
    let jobs = api.exports.jobs().await.map_err(|e| jobs_error(&e))?;
    Ok(Json(
        jobs.into_iter()
            .filter(|job| visible(&caller, job))
            .map(|job| Export::from_job(job, origin))
            .collect(),
    ))
}

/// Reads one export job.
#[kynos::get("/exports/{export_id}")]
pub(crate) async fn get_export(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ExportPath>,
) -> Result<Json<Export>, ApiError> {
    let caller = principal(caller.into_inner());
    let job = visible_job(&api, &caller, path.export_id).await?;
    Ok(Json(Export::from_job(job, origin(&api))))
}

const NOT_KEPT: &str = "the export's file is no longer kept; ask for the export again";

/// Refuse a job without a file. The job decides, not the file: a server
/// taken for gone while it runs may still have the file of a job that has
/// failed.
fn ready(job: &ExportJob) -> Result<(), ApiError> {
    match &job.state {
        ExportState::Ready { .. } => Ok(()),
        ExportState::Failed { reason } => {
            Err(ApiError::Conflict(format!("the export failed: {reason}")))
        }
        ExportState::Queued | ExportState::Running { .. } => {
            Err(ApiError::Conflict("export is not ready".into()))
        }
    }
}

/// Reads a ready export job's signed manifest. A job not yet ready, or
/// failed, or whose server could not sign it, is a 409. It comes from the
/// server that ran the job, as the file does.
#[kynos::get("/exports/{export_id}/manifest")]
pub(crate) async fn export_manifest(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ExportPath>,
) -> Result<Json<ExportManifest>, ApiError> {
    let caller = principal(caller.into_inner());
    let job = visible_job(&api, &caller, path.export_id).await?;
    ready(&job)?;
    if api.exports.download(job.id).is_none() {
        return Err(ApiError::Conflict(NOT_KEPT.into()));
    }
    let signed = api.exports.manifest(job.id).ok_or_else(|| {
        ApiError::Conflict("the server could not sign this export; its log says why".into())
    })?;
    Ok(Json(signed.into()))
}

/// Reads the public key exports are signed with. Note it before you need it:
/// a manifest is only worth as much as the key it is checked with.
#[kynos::get("/export-signing-key")]
pub(crate) async fn export_signing_key(
    _caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<ExportSigningKey>, ApiError> {
    let key = api.exports.signing_key().await;
    let public_key = key.map_err(|e| ApiError::internal("export signing key", &e))?;
    Ok(Json(ExportSigningKey { public_key }))
}

/// Downloads a ready export job's MP4. Answers `Range`, so a download
/// resumes; a job not yet ready, or failed, is a 409. Where several servers
/// share a database the file comes from the one that ran the job, and is a
/// 503 while that one, or the database, does not answer.
#[kynos::get("/exports/{export_id}/download")]
pub(crate) async fn download_export(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ExportPath>,
    conditions: Conditions,
) -> Result<Delivery<Mp4>, ApiError> {
    let caller = principal(caller.into_inner());
    let job = visible_job(&api, &caller, path.export_id).await?;
    ready(&job)?;
    let clip = api
        .exports
        .download(job.id)
        .ok_or_else(|| ApiError::Conflict(NOT_KEPT.into()))?;
    let export = ("export", job.id.to_string());
    audit_download(&api, &caller, "export.download", export, job.range).await;
    deliver(clip, &conditions).await
}

/// Deletes an export job, cancelling it if it has not finished.
#[kynos::delete("/exports/{export_id}")]
pub(crate) async fn delete_export(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<ExportPath>,
) -> Result<NoContent, ApiError> {
    let caller = principal(caller.into_inner());
    let job = visible_job(&api, &caller, path.export_id).await?;
    let removed = api.exports.remove(job.id).await;
    removed.map_err(|e| jobs_error(&e))?;
    Ok(NoContent)
}
