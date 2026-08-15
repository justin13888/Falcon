//! GraphQL schema: Query / Mutation / Subscription roots.

use async_graphql::{
    Context, ErrorExtensions, FieldResult, ID, Object, Schema, SchemaBuilder, Subscription,
};
use chrono::Utc;
use falcon_core::{CameraId, CameraState, EventId, EventPayload, FaceEnrollmentId, FaceIdentityId};
use falcon_db::{
    AuditLogEntry, Camera as DbCamera, DetectionFilter as DbDetectionFilter,
    FaceEnrollment as DbFaceEnrollment, FaceIdentity as DbFaceIdentity,
};
use futures::Stream;
use tokio_stream::StreamExt as _;
use tracing::{info, instrument};

use crate::auth::User;
use crate::context::{GraphQLContext, require_role, require_user};
use crate::routes::ClientIp;
use crate::scalars::{
    IntoId, parse_camera_id, parse_event_id, parse_face_identity_id, parse_recording_id,
};
use crate::types::{
    AddCameraInput, AuditEntry, Camera, CameraStateChange, DetectionEventOut, DetectionFilterInput,
    EnrollFaceInput, FaceIdentity, FaceMatch, LiveStream, MeOut, Recording, Segment,
    SegmentWritten, SystemHealth, UpdateCameraInput,
};

pub type FalconSchema = Schema<Query, Mutation, SubscriptionRoot>;

pub fn build() -> SchemaBuilder<Query, Mutation, SubscriptionRoot> {
    Schema::build(Query, Mutation, SubscriptionRoot)
}

/// Pagination policy (api/graphql.md Design): every list field defaults to
/// [`DEFAULT_LIMIT`] rows and clamps a larger request down to [`MAX_LIMIT`].
const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 500;

/// Resolve a client-supplied `limit` under the pinned policy: absent → 50,
/// anything above the hard cap → 500 (a large value clamps, it is not an error).
fn clamp_limit(limit: Option<u32>) -> u32 {
    limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT)
}

/// Resolve a client-supplied `offset`: absent → 0.
fn resolve_offset(offset: Option<u32>) -> u32 {
    offset.unwrap_or(0)
}

/// Validate a camera URL before it is committed: it must parse and carry one
/// of the two schemes the ingest matrix implements (server/wiring.md). The
/// runtime lifecycle hook builds the ingest from this URL right after the DB
/// write, so an unsupported scheme must be refused here — as a `BAD_REQUEST`
/// field error, mirroring config validation's pinned message — rather than
/// poisoning a row the composition root would later fail to start.
fn validate_camera_url(url: &str) -> Result<(), async_graphql::Error> {
    let bad_request = |msg: String| {
        async_graphql::Error::new(msg).extend_with(|_, e| e.set("code", "BAD_REQUEST"))
    };
    let parsed =
        url::Url::parse(url).map_err(|e| bad_request(format!("invalid camera url: {e}")))?;
    match parsed.scheme() {
        "rtsp" | "synthetic" => Ok(()),
        _ => Err(bad_request(
            "camera.url scheme must be rtsp or synthetic".to_string(),
        )),
    }
}

// ---------------------------------------------------------------------------
// Query
// ---------------------------------------------------------------------------

#[derive(Default, Debug)]
pub struct Query;

#[Object]
impl Query {
    async fn me<'a>(&self, ctx: &Context<'a>) -> Option<MeOut> {
        GraphQLContext::current_user(ctx).map(|u| MeOut {
            sub: u.sub.clone(),
            email: u.email.clone(),
            name: u.name.clone(),
            roles: u.roles.clone(),
        })
    }

    #[instrument(skip(self, ctx))]
    async fn cameras<'a>(
        &self,
        ctx: &Context<'a>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<Camera>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let rows = gctx
            .repositories
            .cameras
            .list(clamp_limit(limit), resolve_offset(offset))
            .await?;
        Ok(rows.into_iter().map(Camera::from).collect())
    }

    async fn camera<'a>(&self, ctx: &Context<'a>, id: ID) -> FieldResult<Option<Camera>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&id)?;
        Ok(gctx.repositories.cameras.get(cid).await?.map(Camera::from))
    }

    #[instrument(skip(self, ctx))]
    async fn recordings<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: ID,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<Recording>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&camera_id)?;
        let rows = gctx
            .repositories
            .recordings
            .list_for_camera(cid, clamp_limit(limit), resolve_offset(offset))
            .await?;
        Ok(rows.into_iter().map(Recording::from).collect())
    }

    async fn recording<'a>(&self, ctx: &Context<'a>, id: ID) -> FieldResult<Option<Recording>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let rid = parse_recording_id(&id)?;
        Ok(gctx
            .repositories
            .recordings
            .get(rid)
            .await?
            .map(Recording::from))
    }

    async fn segments<'a>(
        &self,
        ctx: &Context<'a>,
        recording_id: ID,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<Segment>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let rid = parse_recording_id(&recording_id)?;
        let rows = gctx
            .repositories
            .segments
            .list_for_recording(rid, clamp_limit(limit), resolve_offset(offset))
            .await?;
        Ok(rows.into_iter().map(Segment::from).collect())
    }

    async fn detection_events<'a>(
        &self,
        ctx: &Context<'a>,
        filter: Option<DetectionFilterInput>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<DetectionEventOut>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let f = filter.unwrap_or(DetectionFilterInput {
            camera_id: None,
            label: None,
            since: None,
            until: None,
            only_unacknowledged: None,
        });
        let camera_id: Option<CameraId> = match f.camera_id {
            Some(id) => Some(parse_camera_id(&id)?),
            None => None,
        };
        let db_filter = DbDetectionFilter {
            camera_id,
            label: f.label,
            since: f.since,
            until: f.until,
            only_unacknowledged: f.only_unacknowledged.unwrap_or(false),
        };
        let rows = gctx
            .repositories
            .detections
            .list(&db_filter, clamp_limit(limit), resolve_offset(offset))
            .await?;
        Ok(rows.into_iter().map(DetectionEventOut::from).collect())
    }

    async fn face_identities<'a>(
        &self,
        ctx: &Context<'a>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<FaceIdentity>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let rows = gctx
            .repositories
            .faces
            .list_identities(clamp_limit(limit), resolve_offset(offset))
            .await?;
        Ok(rows.into_iter().map(FaceIdentity::from).collect())
    }

    async fn live_stream<'a>(&self, ctx: &Context<'a>, camera_id: ID) -> FieldResult<LiveStream> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&camera_id)?;
        let origin = gctx.public_origin.as_str().trim_end_matches('/');
        Ok(LiveStream {
            camera_id: cid.into_id(),
            master_url: format!("{origin}/streams/{cid}/master.m3u8"),
            playlist_url: format!("{origin}/streams/{cid}/playlist.m3u8"),
        })
    }

    async fn system_health<'a>(
        &self,
        ctx: &Context<'a>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<SystemHealth>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let rows = gctx
            .repositories
            .system_events
            .list(None, None, clamp_limit(limit), resolve_offset(offset))
            .await?;
        Ok(rows.into_iter().map(SystemHealth::from_row).collect())
    }

    async fn audit_log<'a>(
        &self,
        ctx: &Context<'a>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> FieldResult<Vec<AuditEntry>> {
        require_role(ctx, "admin")?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let rows = gctx
            .repositories
            .audit
            .list(None, None, clamp_limit(limit), resolve_offset(offset))
            .await?;
        Ok(rows.into_iter().map(AuditEntry::from).collect())
    }
}

// ---------------------------------------------------------------------------
// Mutation
// ---------------------------------------------------------------------------

#[derive(Default, Debug)]
pub struct Mutation;

#[Object]
impl Mutation {
    #[instrument(skip(self, ctx, input), fields(name = %input.name))]
    async fn add_camera<'a>(
        &self,
        ctx: &Context<'a>,
        input: AddCameraInput,
    ) -> FieldResult<Camera> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        validate_camera_url(&input.url)?;
        let now = Utc::now();
        let cam = DbCamera {
            id: CameraId::new(),
            name: input.name.clone(),
            url: input.url.clone(),
            transport: input.transport.unwrap_or_else(|| "tcp".to_string()),
            state: CameraState::Disabled,
            state_detail: None,
            created_at: now,
            updated_at: now,
        };
        gctx.repositories.cameras.create(&cam).await?;
        // Start the camera's supervised chain live (server/wiring.md runtime
        // lifecycle). A failure to start is a mutation error, not a process
        // failure: compensate by deleting the just-created row so a restart
        // cannot resurrect a camera that never ran.
        if let Err(e) = gctx.camera_lifecycle.camera_added(&cam).await {
            if let Err(del) = gctx.repositories.cameras.delete(cam.id).await {
                tracing::warn!(camera_id = %cam.id, error = %del,
                    "failed to roll back camera row after chain start failure");
            }
            return Err(async_graphql::Error::new(format!(
                "camera chain failed to start: {e}"
            )));
        }
        record_audit(
            ctx,
            user,
            "camera.create",
            "camera",
            Some(cam.id.to_string()),
        )
        .await;
        info!(camera_id = %cam.id, "camera added");
        Ok(cam.into())
    }

    async fn update_camera<'a>(
        &self,
        ctx: &Context<'a>,
        input: UpdateCameraInput,
    ) -> FieldResult<Camera> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&input.id)?;
        let mut cam = gctx.repositories.cameras.get(cid).await?.ok_or_else(|| {
            async_graphql::Error::new("camera not found")
                .extend_with(|_, e| e.set("code", "NOT_FOUND"))
        })?;
        if let Some(name) = input.name {
            cam.name = name;
        }
        if let Some(url) = input.url {
            validate_camera_url(&url)?;
            cam.url = url;
        }
        cam.updated_at = Utc::now();
        gctx.repositories.cameras.update(&cam).await?;
        // Teardown-then-rebuild of the running chain from the updated row
        // (server/wiring.md runtime lifecycle). The URL scheme was validated
        // above, so a rebuild failure is pathological; it surfaces as a field
        // error with the row already updated — the next restart (or a retried
        // mutation) rebuilds from the committed row.
        if let Err(e) = gctx.camera_lifecycle.camera_updated(&cam).await {
            return Err(async_graphql::Error::new(format!(
                "camera chain failed to rebuild: {e}"
            )));
        }
        record_audit(ctx, user, "camera.update", "camera", Some(cid.to_string())).await;
        Ok(cam.into())
    }

    async fn remove_camera<'a>(&self, ctx: &Context<'a>, id: ID) -> FieldResult<bool> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let cid = parse_camera_id(&id)?;
        gctx.repositories.cameras.delete(cid).await?;
        // Tear the chain down live: cancel, await, release resources
        // (server/wiring.md runtime lifecycle). Removing a camera with no
        // running chain is a no-op inside the hook.
        if let Err(e) = gctx.camera_lifecycle.camera_removed(cid).await {
            return Err(async_graphql::Error::new(format!(
                "camera chain failed to stop: {e}"
            )));
        }
        record_audit(ctx, user, "camera.delete", "camera", Some(cid.to_string())).await;
        Ok(true)
    }

    async fn enroll_face<'a>(
        &self,
        ctx: &Context<'a>,
        input: EnrollFaceInput,
    ) -> FieldResult<FaceIdentity> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let now = Utc::now();
        let identity_id = match input.identity_id {
            Some(id) => {
                let parsed = parse_face_identity_id(&id)?;
                let existing = gctx.repositories.faces.get_identity(parsed).await?;
                if existing.is_none() {
                    return Err(async_graphql::Error::new("identity not found")
                        .extend_with(|_, e| e.set("code", "NOT_FOUND")));
                }
                parsed
            }
            None => {
                let identity = DbFaceIdentity {
                    id: FaceIdentityId::new(),
                    name: input.name.clone(),
                    description: None,
                    created_at: now,
                    updated_at: now,
                };
                gctx.repositories.faces.create_identity(&identity).await?;
                identity.id
            }
        };
        let enrollment = DbFaceEnrollment {
            id: FaceEnrollmentId::new(),
            identity_id,
            embedding: input.embedding,
            source_storage_key: None,
            created_at: now,
        };
        gctx.repositories.faces.add_enrollment(&enrollment).await?;
        // Make the new enrollment visible to matching immediately, without
        // waiting for the periodic safety-net refresh (cv/face.md freshness
        // contract). A refresh failure is logged, not surfaced: the enrollment
        // is already committed and the periodic task will retry.
        refresh_matcher(gctx, "enroll_face").await;
        record_audit(
            ctx,
            user,
            "face.enroll",
            "face_identity",
            Some(identity_id.to_string()),
        )
        .await;
        let identity = gctx
            .repositories
            .faces
            .get_identity(identity_id)
            .await?
            .ok_or_else(|| async_graphql::Error::new("identity vanished after enroll"))?;
        Ok(identity.into())
    }

    async fn delete_face_identity<'a>(&self, ctx: &Context<'a>, id: ID) -> FieldResult<bool> {
        require_role(ctx, "admin")?;
        let user = require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let fid = parse_face_identity_id(&id)?;
        gctx.repositories.faces.delete_identity(fid).await?;
        // Drop the deleted identity's enrollments from the live index so it
        // stops matching immediately (cv/face.md freshness contract).
        refresh_matcher(gctx, "delete_face_identity").await;
        record_audit(
            ctx,
            user,
            "face.delete",
            "face_identity",
            Some(fid.to_string()),
        )
        .await;
        Ok(true)
    }

    async fn acknowledge_detection<'a>(
        &self,
        ctx: &Context<'a>,
        event_id: ID,
    ) -> FieldResult<bool> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let eid = parse_event_id(&event_id)?;
        gctx.repositories
            .detections
            .acknowledge(eid, Utc::now())
            .await?;
        Ok(true)
    }
}

/// Refresh the face-match index from the DB after an enrollment mutation.
/// Best-effort: a failure is logged and swallowed because the mutation's DB
/// write has already committed and the periodic safety-net refresh
/// (server/wiring.md) will reconcile within one interval.
async fn refresh_matcher(gctx: &GraphQLContext, trigger: &str) {
    if let Err(e) = gctx.matcher.refresh().await {
        tracing::warn!(error = %e, trigger, "face matcher refresh after mutation failed");
    }
}

/// Write one audit entry for an admin mutation. The request's resolved
/// client IP — when the HTTP layer established one via the trusted-proxy
/// allowlist ([api/http]) — is recorded in `details_json` as `"client_ip"`;
/// it is omitted for a subscription-borne mutation, a unit test, or an
/// unestablished IP (api/graphql.md). Warn-only: a failed insert never fails
/// the mutation (api/graphql.md D2).
async fn record_audit(
    ctx: &Context<'_>,
    user: &User,
    action: &str,
    resource: &str,
    resource_id: Option<String>,
) {
    let gctx = ctx.data_unchecked::<GraphQLContext>();
    let details = ctx
        .data_opt::<ClientIp>()
        .map(|ip| serde_json::json!({ "client_ip": ip.to_string() }));
    let entry = AuditLogEntry {
        id: EventId::new(),
        occurred_at: Utc::now(),
        actor: format!("user:{}", user.sub),
        action: action.into(),
        resource: resource.into(),
        resource_id,
        details,
    };
    if let Err(e) = gctx.repositories.audit.record(&entry).await {
        tracing::warn!(error = %e, "audit log insert failed");
    }
}

// ---------------------------------------------------------------------------
// Subscription
// ---------------------------------------------------------------------------

#[derive(Default, Debug)]
pub struct SubscriptionRoot;

#[Subscription]
impl SubscriptionRoot {
    async fn detection_events<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: Option<ID>,
    ) -> FieldResult<impl Stream<Item = DetectionEventOut>> {
        require_user(ctx)?;
        let camera_filter: Option<CameraId> = match camera_id {
            Some(id) => Some(parse_camera_id(&id)?),
            None => None,
        };
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let stream = gctx.event_bus.subscribe();
        Ok(stream.filter_map(move |evt| match evt.payload {
            EventPayload::DetectionEvent(d) if camera_filter.is_none_or(|c| c == d.camera_id) => {
                Some(DetectionEventOut::from_event(evt.id, evt.at, d))
            }
            _ => None,
        }))
    }

    async fn face_matches<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: Option<ID>,
    ) -> FieldResult<impl Stream<Item = FaceMatch>> {
        require_user(ctx)?;
        let camera_filter: Option<CameraId> = match camera_id {
            Some(id) => Some(parse_camera_id(&id)?),
            None => None,
        };
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let stream = gctx.event_bus.subscribe();
        Ok(stream.filter_map(move |evt| match evt.payload {
            EventPayload::FaceMatchEvent(m) if camera_filter.is_none_or(|c| c == m.camera_id) => {
                Some(FaceMatch::from_event(evt.id, evt.at, m))
            }
            _ => None,
        }))
    }

    async fn camera_state_changed<'a>(
        &self,
        ctx: &Context<'a>,
    ) -> FieldResult<impl Stream<Item = CameraStateChange>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let stream = gctx.event_bus.subscribe();
        Ok(stream.filter_map(|evt| match evt.payload {
            EventPayload::CameraStateChanged(c) => Some(CameraStateChange::from_event(evt.at, c)),
            _ => None,
        }))
    }

    async fn segments_written<'a>(
        &self,
        ctx: &Context<'a>,
        camera_id: Option<ID>,
    ) -> FieldResult<impl Stream<Item = SegmentWritten>> {
        require_user(ctx)?;
        let camera_filter: Option<CameraId> = match camera_id {
            Some(id) => Some(parse_camera_id(&id)?),
            None => None,
        };
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let stream = gctx.event_bus.subscribe();
        Ok(stream.filter_map(move |evt| match evt.payload {
            EventPayload::SegmentWritten(s) if camera_filter.is_none_or(|c| c == s.camera_id) => {
                Some(SegmentWritten::from(s))
            }
            _ => None,
        }))
    }

    async fn system_health<'a>(
        &self,
        ctx: &Context<'a>,
    ) -> FieldResult<impl Stream<Item = SystemHealth>> {
        require_user(ctx)?;
        let gctx = ctx.data_unchecked::<GraphQLContext>();
        let stream = gctx.event_bus.subscribe();
        Ok(stream.filter_map(|evt| match evt.payload {
            EventPayload::SystemHealth(s) => Some(SystemHealth::from_event(evt.at, s)),
            _ => None,
        }))
    }
}
