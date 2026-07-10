# GraphQL schema

**Owns:** `falcon-api/src/schema.rs`, `falcon-api/src/types.rs`, `falcon-api/src/scalars.rs`, `falcon-api/src/context.rs`
**Related:** [api/http](http.md), [api/auth](auth.md), [core/event-bus](../core/event-bus.md), [db/repositories](../db/repositories.md), [stream/hls](../stream/hls.md), [server/wiring](../server/wiring.md), [cv/pipeline](../cv/pipeline.md)

## Purpose

The GraphQL schema is Falcon's single client-facing API: queries over
cameras, recordings, segments, detections, faces, health, and audit;
mutations for camera and face-identity management; and realtime
subscriptions fed by the [event bus](../core/event-bus.md). This document
pins every field, its auth requirement, its pagination behaviour, and the
type inventory.

## Design

### Construction and context

`build()` (`falcon-api/src/schema.rs:29-31`) returns a
`SchemaBuilder<Query, Mutation, SubscriptionRoot>`; the composition root
attaches one `GraphQLContext` as schema data and finishes it
(`falcon-server/src/wiring.rs:229-235`). `GraphQLContext`
(`falcon-api/src/context.rs:19-26`) carries exactly four dependencies:
`repositories: Repositories`, `event_bus: Arc<dyn EventBus>`,
`hls_registry: HlsRegistry`, and `public_origin: Url`.

The authenticated `User` is per-request data injected by the HTTP layer
(see [api/http](http.md)). Resolvers gate on it with two helpers
(`falcon-api/src/context.rs:46-67`):

| Helper | Failure error | `code` extension |
|---|---|---|
| `require_user(ctx)` | `"authentication required"` | `UNAUTHENTICATED` (`context.rs:49-53`) |
| `require_role(ctx, "admin")` | ``"role `admin` required"`` | `FORBIDDEN` (`context.rs:64-66`) |

`"admin"` is the only role string checked anywhere in the schema. `me` is
the only field that tolerates an anonymous context (returns `null`,
`schema.rs:42-49`) — though over HTTP POST an unauthenticated request is
rejected before execution ([api/http](http.md)).

### Pagination policy

**This is the policy for every list-returning field:** `limit: Int`
(default **50**, hard cap **500** — a larger value clamps to 500, it is not
an error) and `offset: Int` (default **0**). `recordings` and
`detectionEvents` already take these args with default 50/0
(`schema.rs:80`, `schema.rs:135`); `segments`, `cameras`, and
`faceIdentities` gain them; `systemHealth` and `auditLog` replace their
hardcoded limits with them. See V3–V5 for today's gaps.

### Query

| Field | Args | Auth | Returns | Notes |
|---|---|---|---|---|
| `me` | — | none | `MeOut?` | current user or null (`schema.rs:42-49`) |
| `cameras` | limit, offset | user | `[Camera!]!` | today unpaginated (`schema.rs:52-57`, V3) |
| `camera` | `id: ID!` | user | `Camera?` | (`schema.rs:59-64`) |
| `recordings` | `cameraId: ID!`, limit, offset | user | `[Recording!]!` | default 50/0 (`schema.rs:66-83`) |
| `recording` | `id: ID!` | user | `Recording?` | (`schema.rs:85-95`) |
| `segments` | `recordingId: ID!`, limit, offset | user | `[Segment!]!` | today unpaginated (`schema.rs:97-103`, V3) |
| `detectionEvents` | `filter: DetectionFilterInput`, limit, offset | user | `[DetectionEventOut!]!` | default 50/0 (`schema.rs:105-138`); absent filter = match-all (`schema.rs:114-120`) |
| `faceIdentities` | limit, offset | user | `[FaceIdentity!]!` | today unpaginated (`schema.rs:140-145`, V3) |
| `liveStream` | `cameraId: ID!` | user | `LiveStream!` | URLs `{public_origin}/streams/{cameraId}/master.m3u8` and `…/playlist.m3u8` (`schema.rs:147-157`); no existence check on the camera |
| `systemHealth` | limit, offset | user | `[SystemHealth!]!` | today hardcoded limit 32 (`schema.rs:162`, V4) |
| `auditLog` | limit, offset | **admin** | `[AuditEntry!]!` | today hardcoded limit 50 (`schema.rs:169`, V4) |

### Mutation

| Field | Args | Auth | Audit action | Notes |
|---|---|---|---|---|
| `addCamera` | `input: AddCameraInput!` | admin | `camera.create` | transport defaults `"tcp"` (`schema.rs:197`), initial state `Disabled` (`schema.rs:198`) |
| `updateCamera` | `input: UpdateCameraInput!` | admin | `camera.update` | missing camera → error with `code: NOT_FOUND` (`schema.rs:225-228`) |
| `removeCamera` | `id: ID!` | admin | `camera.delete` | returns `true` (`schema.rs:241-249`) |
| `enrollFace` | `input: EnrollFaceInput!` | admin | `face.enroll` | `identityId` absent → creates a new identity; present-but-unknown → `NOT_FOUND` (`schema.rs:260-281`) |
| `deleteFaceIdentity` | `id: ID!` | admin | `face.delete` | (`schema.rs:307-322`) |
| `acknowledgeDetection` | `eventId: ID!` | user | — | sets `acknowledged_at = now` (`schema.rs:324-337`); no audit entry |

Audit recording (`record_audit`, `schema.rs:340-359`) writes an
`AuditLogEntry` with actor `user:{sub}` (`schema.rs:350`). A failed insert
is logged at `warn` and the mutation still succeeds
(`schema.rs:356-358`) — see D2.

### Subscription

Each subscription calls `require_user`, subscribes to the event bus, and
`filter_map`s the stream on one payload variant
(`falcon-api/src/schema.rs:368-455`). Non-matching payloads — including the
bus's synthetic `Lagged` marker — are silently dropped.

| Field | Args | Payload matched | Per-camera filter |
|---|---|---|---|
| `detectionEvents` | `cameraId: ID` | `EventPayload::DetectionEvent` | yes (`schema.rs:382-387`) |
| `faceMatches` | `cameraId: ID` | `EventPayload::FaceMatchEvent` | yes (`schema.rs:402-407`) |
| `cameraStateChanged` | — | `EventPayload::CameraStateChanged` | no (`schema.rs:417-420`) |
| `segmentsWritten` | `cameraId: ID` | `EventPayload::SegmentWritten` | yes (`schema.rs:435-440`) |
| `systemHealth` | — | `EventPayload::SystemHealth` | no (`schema.rs:450-453`) |

**Event identity.** Bus payload structs deliberately carry no id or
timestamp (`falcon-core/src/event_bus.rs:70-78`); those live on the
`Event` envelope — `Event { id: EventId, at: DateTime<Utc>, payload }`
(`falcon-core/src/event_bus.rs:52-56`). The target design: subscription
resolvers map from the **full envelope**, taking `id` from `evt.id` and
`occurred_at`/`at`/`recordedAt` from `evt.at`, so a subscription
`DetectionEventOut.id` is the same ID a client later passes to
`acknowledgeDetection`. This requires the producer contract that the
envelope is published with the persisted row's id and `occurred_at`
(owned by [cv/pipeline](../cv/pipeline.md)); today neither half holds —
see V1/V2.

### Types and enums (`falcon-api/src/types.rs`)

| GraphQL type | Source | Built from |
|---|---|---|
| `Camera` | `types.rs:53-63` | `falcon_db::Camera` (`types.rs:65-78`) |
| `Recording` | `types.rs:97-104` | `falcon_db::Recording` (`types.rs:106-116`) |
| `Segment` | `types.rs:118-129` | `falcon_db::Segment` (`types.rs:131-145`) |
| `DetectionEventOut` | `types.rs:147-158` | row (`types.rs:160-174`) **and** bus payload (`types.rs:176-190`, V1) |
| `FaceIdentity` | `types.rs:192-199` | `falcon_db::FaceIdentity` (`types.rs:201-211`) |
| `FaceMatch` | `types.rs:213-223` | bus payload (`types.rs:225-238`, V1); `from_row_with_name` (`types.rs:240-253`) |
| `SystemHealth` | `types.rs:272-278` | `from_event` (`types.rs:280-288`, V2) / `from_row` (`types.rs:290-302`, severity→status: Info→Up, Warn→Degraded, Error→Down) |
| `LiveStream` | `types.rs:304-309` | built inline by the resolver |
| `CameraStateChange` | `types.rs:311-317` | bus payload (`types.rs:319-328`, V2) |
| `SegmentWritten` | `types.rs:330-339` | bus payload (`types.rs:341-353`); carries no id/timestamp field |
| `MeOut` | `types.rs:355-361` | `User` |
| `AuditEntry` | `types.rs:363-371` | `AuditLogEntry` (`types.rs:373-384`); `details` is not exposed |

Enums: `CameraState` (`Disabled`/`Connecting`/`Healthy`/`Degraded`/
`Unhealthy`, `types.rs:20-27`, mapped from both the DB and bus enums),
`Status` (`Active`/`Completed`/`Failed`, `types.rs:80-85`), `HealthStatus`
(`Up`/`Degraded`/`Down`, `types.rs:255-260`).

Inputs: `AddCameraInput { name, url, transport? }` (`types.rs:390-395`),
`UpdateCameraInput { id, name?, url? }` (`types.rs:397-402`),
`DetectionFilterInput { cameraId?, label?, since?, until?,
onlyUnacknowledged? }` (`types.rs:404-411`), `EnrollFaceInput
{ identityId?, name, embedding: [Float!]! }` (`types.rs:413-418`).

### Scalars: opaque `ID` ↔ typed UUIDs

All identifiers cross the wire as the opaque `ID` scalar (UUID text).
Outbound, `IntoId::into_id()` is implemented for `CameraId`,
`RecordingId`, `SegmentId`, `EventId`, `FaceIdentityId`,
`FaceEnrollmentId` (`falcon-api/src/scalars.rs:13-32`). Inbound,
`parse_camera_id` / `parse_recording_id` / `parse_segment_id` /
`parse_event_id` / `parse_face_identity_id` / `parse_face_enrollment_id`
(`falcon-api/src/scalars.rs:34-52`) return
`ApiError::BadRequest("invalid <Type>: …")` on malformed input, which
surfaces as a GraphQL field error.

## Decisions

- **D1 — offset/limit pagination, not Relay cursors.** Every list field is
  paginated with `limit`/`offset` mapped directly onto SQL
  `LIMIT`/`OFFSET`. Result sets are small (units-to-low-tens of cameras,
  segments at ~0.5 Hz/camera) and SQLite `OFFSET` is cheap at this scale;
  cursor connections would add edge/node/PageInfo boilerplate for no
  stability gain we currently need. Revisit if event tables grow past what
  offset scans handle. Rejected: Relay connections, keyset pagination.
- **D2 — Audit recording is warn-only.** A failed audit insert logs a
  warning and never fails the mutation (`schema.rs:356-358`). The audit
  log is an operator forensics aid, not a compliance ledger; failing the
  user's mutation because the audit table hiccuped would convert a
  low-stakes observability loss into a user-facing outage. Rejected:
  transactional audit (fail closed) — wrong trade-off for this product.
- **D3 — Opaque `ID` scalar over typed custom scalars.** One scalar for
  all id types keeps the schema conventional for GraphQL tooling; type
  safety is restored at the resolver boundary by the `parse_*` helpers.
  Rejected: one custom scalar per ID type (client friction, no practical
  safety gain since parse failure is still a runtime error).
- **D4 — Subscriptions are pure bus consumers.** Subscription resolvers do
  no DB reads; each holds one bus subscription and filters in-process,
  including the per-camera filter args. Cheap fan-out, and lag isolation
  is delegated to the bus's bounded broadcast semantics.

## Assumptions

- **A1** — The HTTP layer ([api/http](http.md)) is the sole injector of
  `User` request data; resolvers never authenticate tokens themselves.
- **A2** — Bus delivery is best-effort: a lagging subscriber loses events
  (dropped `Lagged` markers, V. [core/event-bus](../core/event-bus.md)).
  Clients that need completeness re-query `detectionEvents` after a gap.
- **A3** — `public_origin` is a browsable absolute URL; `liveStream` does
  string concatenation on it, nothing more (`schema.rs:151-156`).

## Current deviations

- **V1** — Subscription payloads fabricate identity:
  `From<DetectionEvent> for DetectionEventOut` mints `EventId::new()` and
  `Utc::now()` (`falcon-api/src/types.rs:176-190`), as does
  `From<FaceMatchEvent> for FaceMatch` (`falcon-api/src/types.rs:225-238`).
  Consequence: an event received over a subscription can never be
  correlated with its DB row — its `id` is unusable with
  `acknowledgeDetection`. Discharge needs both halves: resolvers map
  `evt.id`/`evt.at` from the envelope, and the CV scheduler publishes the
  envelope with the persisted row's id/`occurred_at` (today it mints a
  second id via `Event::new`: `falcon-cv/src/scheduler.rs:198` vs `:210`,
  `:249` vs `:260` — [cv/pipeline](../cv/pipeline.md)).
- **V2** — Fabricated timestamps beyond V1: `CameraStateChange.at`
  (`falcon-api/src/types.rs:325`) and subscription
  `SystemHealth.recorded_at` (`falcon-api/src/types.rs:286`) are
  `Utc::now()` at mapping time instead of the envelope's `at`.
- **V3** — Unpaginated list fields: `segments`
  (`falcon-api/src/schema.rs:97-103`), `cameras` (`schema.rs:52-57`), and
  `faceIdentities` (`schema.rs:140-145`) return entire tables. Target:
  `limit`/`offset` per the pagination policy.
- **V4** — `systemHealth` hardcodes limit 32
  (`falcon-api/src/schema.rs:162`) and `auditLog` hardcodes limit 50
  (`schema.rs:169`) with no args. Target: standard `limit`/`offset`.
- **V5** — No hard cap: `recordings` and `detectionEvents` pass the
  client's `limit` straight through (`falcon-api/src/schema.rs:80`,
  `schema.rs:135`); `limit: 4000000000` is accepted. Target: clamp to 500.
