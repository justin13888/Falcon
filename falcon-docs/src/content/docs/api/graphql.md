---
title: "GraphQL schema"
status: draft
---

**Owns:** `falcon-api/src/schema.rs`, `falcon-api/src/types.rs`, `falcon-api/src/scalars.rs`, `falcon-api/src/context.rs`, `falcon-api/src/ptz.rs`
**Related:** [api/http](http.md), [api/auth](auth.md), [core/event-bus](../core/event-bus.md), [db/repositories](../db/repositories.md), [stream/hls](../stream/hls.md), [stream/recording](../stream/recording.md), [server/wiring](../server/wiring.md), [cv/pipeline](../cv/pipeline.md), [cv/audio](../cv/audio.md)

## Purpose

The GraphQL schema is Falcon's single client-facing API: queries over
cameras, recordings, segments, detections, [audio](../cv/audio.md) events,
faces, playback timelines, health, and audit; mutations for camera,
motion-zone, face-identity, and PTZ control; and realtime
subscriptions fed by the [event bus](../core/event-bus.md). This document
pins every field, its auth requirement, its pagination behaviour, and the
type inventory.

## Design

### Construction and context

`build()` (`falcon-api/src/schema.rs:29-31`) returns a
`SchemaBuilder<Query, Mutation, SubscriptionRoot>`; the composition root
attaches one `GraphQLContext` as schema data and finishes it
(`falcon-server/src/wiring.rs`). `GraphQLContext`
(`falcon-api/src/context.rs`) carries exactly eight dependencies:
`repositories: Repositories`, `event_bus: Arc<dyn EventBus>`,
`hls_registry: HlsRegistry`, `public_origin: Url`,
`matcher: Arc<dyn FaceMatcher>` (the enroll/delete freshness contract —
see [cv/face](../cv/face.md)),
`camera_lifecycle: Arc<dyn CameraLifecycle>` — the camera mutations'
bridge to the server's runtime camera registry, called after each
mutation's DB write commits so cameras start, rebuild, and stop live
([server/wiring](../server/wiring.md) runtime lifecycle; tests use
`NoopCameraLifecycle`) — `ptz: Arc<dyn PtzBackend>`
(`falcon-api/src/ptz.rs`) — the PTZ surface's bridge to the ONVIF client,
implemented by the server's `OnvifPtzBackend`
(`falcon-server/src/ptz.rs`; tests use `NoPtzBackend` or a stub) — and
`config_zones: Arc<HashMap<CameraId, Vec<ZoneConfig>>>` — the config
file's per-camera zone lists, snapshotted at boot (configuration is
process-immutable), the fallback `Camera.zones` reports when no
`zones_json` override exists (zone surface below).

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

### Error contract

Every classifiable field error carries a string `code` extension and its
**pinned message verbatim** — no `ApiError` Display prefix (`bad
request: …` never appears on the wire). The shared helpers in
`falcon-api/src/error.rs` are the only way these errors are built:

| `code` | Built by | Used for |
|---|---|---|
| `UNAUTHENTICATED` / `FORBIDDEN` | auth guards (above) | missing user / missing role |
| `BAD_REQUEST` | `bad_request(msg)` | every refused input: zone validation, PTZ ranges, `playbackTimeline`'s span check, camera-URL schemes, and the `parse_*_id` scalar helpers |
| `NOT_FOUND` | `not_found(msg)` | every missing-entity path, including repo `DbError::NotFound` |
| `CONFLICT` | repo mapping | `DbError::Conflict` (duplicate entity) |

**Internal detail is opaque.** Repository errors cross into GraphQL only
through `graphql_db_error` (`falcon-api/src/error.rs`): `NotFound` and
`Conflict` keep their specific messages (they describe the caller's
entity), but every internal-class variant (`Sqlx`, `Connect`,
`IntegrityCheck`, …) surfaces as the bare message `internal error` with
no extensions — raw sqlx text (SQL fragments, database file paths) must
never reach an authenticated client. The full detail is logged
server-side at `error` level instead. Lifecycle-hook failures
(`camera chain failed to …`) and PTZ device rejections
(`ApiError::Internal`) remain uncoded 500-class field errors.

### Pagination policy

**This is the policy for every list-returning field:** `limit: Int`
(default **50**, hard cap **500** — a larger value clamps to 500, it is not
an error) and `offset: Int` (default **0**). It is enforced uniformly by two
shared helpers in the schema — `clamp_limit(limit)` (absent → 50, above cap
→ 500) and `resolve_offset(offset)` (absent → 0) — applied by every list
resolver before the repo call. `cameras`, `recordings`, `segments`,
`detectionEvents`, `audioEvents`, `faceIdentities`, `playbackTimeline`,
`systemHealth`, and `auditLog` all take
`limit`/`offset` and clamp through these helpers; the repo layer takes the
resolved `limit`/`offset` as `LIMIT ? OFFSET ?`. **No field introduces a
second pagination shape** — `playbackTimeline` returns a composite object
rather than a bare list, but its `limit`/`offset` still page the underlying
segment rows through the same two helpers (see below).

### Query

| Field | Args | Auth | Returns | Notes |
|---|---|---|---|---|
| `me` | — | none | `MeOut?` | current user or null (`schema.rs:42-49`) |
| `cameras` | limit, offset | user | `[Camera!]!` | default 50/0, clamped to 500 |
| `camera` | `id: ID!` | user | `Camera?` | (`schema.rs:59-64`) |
| `recordings` | `cameraId: ID!`, limit, offset | user | `[Recording!]!` | default 50/0, clamped to 500 |
| `recording` | `id: ID!` | user | `Recording?` | (`schema.rs:85-95`) |
| `segments` | `recordingId: ID!`, limit, offset | user | `[Segment!]!` | default 50/0, clamped to 500 |
| `detectionEvents` | `filter: DetectionFilterInput`, limit, offset | user | `[DetectionEventOut!]!` | default 50/0, clamped to 500; absent filter = match-all |
| `audioEvents` | `filter: AudioFilterInput`, limit, offset | user | `[AudioEventOut!]!` | default 50/0, clamped to 500; absent filter = match-all; reads `audio_events` ([db/schema](../db/schema.md) migration 0005, [cv/audio](../cv/audio.md)) |
| `faceIdentities` | limit, offset | user | `[FaceIdentity!]!` | default 50/0, clamped to 500 |
| `faceMatches` | `cameraId: ID` **xor** `identityId: ID`, limit, offset | user | `[FaceMatch!]!` | default 50/0, clamped to 500; newest first. **Exactly one filter is required** — neither, or both, is a `BAD_REQUEST`, because an unfiltered scan of every match ever recorded is not a query this schema offers. The identity name comes from a SQL join, not a per-row lookup |
| `liveStream` | `cameraId: ID!` | user | `LiveStream!` | URLs `{public_origin}/streams/{cameraId}/master.m3u8` and `…/playlist.m3u8` (`schema.rs:147-157`); no existence check on the camera |
| `playbackTimeline` | `cameraId: ID!`, `from: DateTime!`, `to: DateTime!`, limit, offset | user | `PlaybackTimeline!` | default 50/0, clamped to 500 over the window's segment rows; historical playback, below |
| `discoverCameras` | `timeoutSeconds: Int` | **admin** | `[DiscoveredCamera!]!` | WS-Discovery multicast probe ([../stream/onvif.md](../stream/onvif.md)). Admin-gated because it makes the server emit traffic on the operator's network on request — a query any authenticated user could fire is a multicast amplifier aimed at the camera VLAN. `timeoutSeconds` defaults to 4 and is clamped to 30: the probe holds the request open for its whole duration. Results are **unenriched** — no identity, no stream URI — because that needs ONVIF credentials this path has no safe way to hold; `falcon discover --toml` resolves them locally ([../server/runtime.md](../server/runtime.md)) |
| `ptzPresets` | `cameraId: ID!` | user | `[PtzPreset!]!` | presets read from the camera over ONVIF; not paginated (the device returns a fixed small set) |
| `systemHealth` | limit, offset | user | `[SystemHealth!]!` | default 50/0, clamped to 500; reads `system_events`, populated by the server's `health-recorder` task from `SystemHealth` bus events ([server/wiring](../server/wiring.md)) |
| `auditLog` | limit, offset | **admin** | `[AuditEntry!]!` | default 50/0, clamped to 500 |

### Event footage linkage

`DetectionEventOut`, `AudioEventOut` and `FaceMatch` each expose
`recordingId` and `segmentId`: the footage being written when the event was
produced.

These fields existed before the linkage did, and were **always null** — the
analysis path had no way to learn where recording had reached
([core/recording-cursor](../core/recording-cursor.md) is the seam that
closed that). Clients written against the old behaviour are unaffected; the
fields simply started carrying values.

Two properties clients must honour:

- **Null is ordinary, not an error.** A camera that was not recording — the
  common case under a motion gate — produces events with both fields null.
  Linkage is an enrichment, never a guarantee.
- **A non-null id is a hint to resolve, not a promise the row exists.** The
  id is allocated when a segment *starts accumulating*, so an event can name
  a segment whose row has not landed yet, and retention deletes segments
  while the events naming them remain
  ([db/schema](../db/schema.md) migration 0007). Resolve it and handle
  absence; never assume a lookup succeeds.

`recordingId` is the more durable of the two — a recording row outlives its
individual segments — so a client that wants "jump to roughly here" should
prefer it and fall back to the event's `occurredAt` against
`playbackTimeline`.

### Historical playback: `playbackTimeline`

`playbackTimeline(cameraId, from, to, limit, offset)` is the one query a
playback UI needs to draw a scrub bar. It answers: *what footage exists for
this camera between these two instants, where are the recording boundaries,
and where are the holes?*

Resolution, pinned:

1. `parse_camera_id(cameraId)`; `from >= to` is the `BAD_REQUEST` field
   error `invalid range: from must be before to`.
2. Segment rows are read via
   `SegmentRepo::list_for_camera_in_window(camera_id, window, limit, offset)`
   ([db/repositories](../db/repositories.md)) — `started_at ∈ [from, to)`,
   `ORDER BY started_at ASC LIMIT ? OFFSET ?` — paged with the shared
   `clamp_limit` / `resolve_offset` helpers. Ascending order, unlike every
   event list, because a timeline is read left-to-right. `hasMore` is
   simply "the page came back full" (`rows.len() == limit`).
3. The returned page is grouped by `recording_id` into `PlaybackRecording`
   entries in first-appearance (chronological) order, each carrying that
   recording's row (`startedAt`, `endedAt`, `status`) and its segments in
   `sequence` order. A recording row deleted between the segment read and
   the recording read (a retention race — its segments vanish with it via
   the FK cascade) has its group omitted rather than fabricated.
4. **Gaps** are computed over the returned page only: between consecutive
   segments, wherever
   `next.startedAt − (prev.startedAt + prev.durationSeconds) > gapToleranceSeconds`
   (**1.0 s**, absorbing muxer rounding), one `PlaybackGap` is emitted.
   Leading and trailing gaps are emitted too — under the **same
   tolerance** — when the first segment starts after `from` or the last
   ends before `to`. An **empty first page** (`offset = 0`, zero rows) is
   one gap spanning the whole `[from, to)` window — "nothing recorded
   then" is an answer, not an error; an empty **later** page (offset past
   the data) proves nothing about the window and carries **no** gaps. A
   gap is not typed by cause:
   retention deletion ([stream/retention](../stream/retention.md)), a camera
   outage, and a never-recorded window are indistinguishable in the metadata
   plane and the query does not pretend otherwise (D6).

Returned shape:

| Type | Fields |
|---|---|
| `PlaybackTimeline` | `cameraId: ID!`, `from: DateTime!`, `to: DateTime!` (echoed verbatim), `recordings: [PlaybackRecording!]!`, `gaps: [PlaybackGap!]!`, `segmentCount: Int!` (rows in this page), `hasMore: Boolean!` (a full page was returned — the client pages by advancing `offset`), `vodPlaylistUrl: String!` |
| `PlaybackRecording` | `recordingId: ID!`, `startedAt: DateTime!`, `endedAt: DateTime?`, `status: Status!`, `segments: [PlaybackSegment!]!` |
| `PlaybackSegment` | `segmentId: ID!`, `sequence: Int!`, `startedAt: DateTime!`, `durationSeconds: Float!`, `sizeBytes: Int!`, `isKeyframeAligned: Boolean!` |
| `PlaybackGap` | `from: DateTime!`, `to: DateTime!`, `durationSeconds: Float!` |

`vodPlaylistUrl` points at the time-range VOD playlist for the *requested*
window (not the returned page), built by the same string concatenation on
`public_origin` that `liveStream` uses (A3) — this schema does string
assembly and nothing else. The embedded `start`/`end` values are
**`Z`-suffixed RFC 3339** (millisecond precision), never `+00:00` — a `+`
in a query string percent-decodes to a space and would corrupt the
timestamp. **The playlist route's path and query grammar are
owned by [stream/hls](../stream/hls.md)**, which is where the VOD playlist
generator is designed; this query pins only that the field exists, is
absolute, and describes the `[from, to)` window the caller asked for.
Recording boundaries within the window become discontinuities in that
playlist, which is why `PlaybackRecording` exposes them explicitly rather
than flattening every segment into one list.

### Mutation

| Field | Args | Auth | Audit action | Notes |
|---|---|---|---|---|
| `addCamera` | `input: AddCameraInput!` | admin | `camera.create` | transport defaults `"tcp"`, initial state `Disabled`; the URL must parse with scheme `rtsp`/`synthetic` (else `BAD_REQUEST`, the pinned config-validation message); after the row commits the runtime chain starts live — a chain-start failure deletes the row again and errors the mutation ([server/wiring](../server/wiring.md) runtime lifecycle) |
| `updateCamera` | `input: UpdateCameraInput!` | admin | `camera.update` | missing camera → error with `code: NOT_FOUND`; a supplied `url` is scheme-validated like `addCamera`; after the row commits the running chain is torn down and rebuilt from it (a recording boundary) |
| `removeCamera` | `id: ID!` | admin | `camera.delete` | returns `true`; after the delete commits the chain is cancelled, awaited, and its resources released (HLS assembler, broadcaster, CV feed); already-written segments stay — retention owns byte deletion |
| `enrollFace` | `input: EnrollFaceInput!` | admin | `face.enroll` | `identityId` absent → creates a new identity; present-but-unknown → `NOT_FOUND` (`schema.rs:260-281`) |
| `deleteFaceIdentity` | `id: ID!` | admin | `face.delete` | (`schema.rs:307-322`) |
| `renameFaceIdentity` | `id: ID!`, `name: String!`, `description: String` | admin | `face.rename` | Embeddings untouched, so the matcher index needs no refresh — only the label a match reports changes. `description` is a **full replacement**, not a patch: `null` clears it, matching `FaceRepo::rename_identity` rather than inventing a leave-unchanged sentinel the storage layer does not have. A blank or whitespace-only `name` is `BAD_REQUEST` |
| `deleteFaceEnrollment` | `id: ID!` | admin | `face.enrollment.delete` | The narrower counterpart to `deleteFaceIdentity`: one bad enrollment poisoning an identity's matches should not force deleting the person and re-enrolling them. Refreshes the matcher index — a removed embedding must stop matching immediately ([../cv/face.md](../cv/face.md) freshness contract) |
| `acknowledgeDetection` | `eventId: ID!` | user | — | sets `acknowledged_at = now` (`schema.rs:324-337`); no audit entry; may transiently return `NOT_FOUND` for an event whose row is deferred during a DB outage ([cv/pipeline](../cv/pipeline.md) deferred writes) |
| `acknowledgeAudioEvent` | `eventId: ID!` | user | — | the `audio_events` twin of `acknowledgeDetection`: sets `acknowledged_at = now`, no audit entry, same deferred-write `NOT_FOUND` caveat |
| `ptzContinuousMove` | `input: PtzContinuousMoveInput!` | **admin** | `ptz.move` | starts motion; see PTZ below |
| `ptzStop` | `input: PtzStopInput!` | **admin** | `ptz.stop` | halts pan/tilt and/or zoom |
| `ptzAbsoluteMove` | `input: PtzAbsoluteMoveInput!` | **admin** | `ptz.move` | moves to a position in the normalized space |
| `ptzRelativeMove` | `input: PtzRelativeMoveInput!` | **admin** | `ptz.move` | moves by a translation from the current position |
| `ptzGotoPreset` | `cameraId: ID!`, `presetToken: String!` | **admin** | `ptz.preset` | recalls a preset enumerated by `ptzPresets` |
| `setCameraZones` | `input: SetCameraZonesInput!` | **admin** | `camera.zones` | replaces the camera's motion zones (the `zones_json` override); validation = the config loader's pinned zone rules; missing camera → `NOT_FOUND`; after the write commits the running chain is rebuilt via `camera_zones_changed` (a recording boundary) — see "Zone administration" below |
| `clearCameraZones` | `cameraId: ID!` | **admin** | `camera.zones` | clears the override: zones return to config-managed; same rebuild hook |

Audit recording (`record_audit`, `schema.rs:340-359`) writes an
`AuditLogEntry` with actor `user:{sub}` (`schema.rs:350`). A failed insert
is logged at `warn` and the mutation still succeeds
(`schema.rs:356-358`) — see D2.

**Audit survives a post-commit hook failure.** For the mutations whose
lifecycle hook runs *after* the DB write commits (`updateCamera`,
`removeCamera`, `setCameraZones`, `clearCameraZones`), the audit entry is
recorded whenever the write committed — a failing hook still surfaces its
field error, but only after the audit row is written, so the forensic
record of the committed change is never lost. `addCamera` is the one
exception by design: a chain-start failure compensates by deleting the
just-created row, and an unwound mutation records no audit entry.

**Client IP in audit entries.** Every admin mutation's audit entry carries
the request's client IP in `details_json` as `"client_ip"`, taken from the
`ClientIp` request extension the HTTP layer resolves through the
trusted-proxy allowlist ([api/http](http.md)). The IP is recorded as the
resolved string, or omitted when no client IP could be established (a
subscription-borne mutation, a unit test, an empty allowlist behind a
proxy). This does **not** change D2: the audit log stays warn-only and is
still a forensics aid, not a compliance ledger — the IP makes the aid
usable when correlating an admin action with the auth-failure log
([api/auth](auth.md)), nothing more.

### PTZ

PTZ is the GraphQL contract the ONVIF Profile S backend satisfies
([architecture](../architecture.md) D7; the resolvers translate onto
`GraphQLContext.ptz`). The schema is written against
ONVIF's coordinate model so the backend is a translation layer, not an
adapter with its own semantics:

- **Velocity and position space is normalized.** `pan` and `tilt` are
  `Float` in `[-1.0, 1.0]`, `zoom` is `Float` in `[-1.0, 1.0]` for velocity
  and `[0.0, 1.0]` for absolute position. Out-of-range values are the
  `BAD_REQUEST` field error `ptz: <field> out of range`, not clamped —
  silently reinterpreting a camera-control command is worse than refusing
  it.
- **Every mutation returns `Boolean!`** (`true` on the device accepting the
  command). PTZ commands are fire-and-forget against the device; the schema
  does not model motion completion.
- **Every mutation is admin-gated** via `require_role(ctx, "admin")`.
  Moving a camera changes what the system can see, so it sits with camera
  configuration, not with viewing.
- An unknown `cameraId`, a camera with no ONVIF endpoint configured, or a
  device that reports no PTZ service is `NOT_FOUND`; a device that rejects
  the command surfaces as `ApiError::Internal` (500-class field error).
- **Pan and tilt travel together** — ONVIF's `PanTilt` is one element — so
  supplying exactly one of them is the `BAD_REQUEST` error
  `ptz: pan and tilt must be supplied together`,
  and a move with no axis at all is
  `ptz: at least one of pan, tilt, zoom must be set`. `speed` must be in
  `(0.0, 1.0]` and is spread over exactly the
  axes the move touches; `timeoutSeconds` must be in `(0.0, 3600.0]`. Both
  refuse out-of-range values with the same `BAD_REQUEST`
  `ptz: <field> out of range` shape as the axes.
- **The ONVIF endpoint comes from configuration**:
  `cameras.<label>.onvif_url` ([configuration](../configuration.md)),
  mapped camera→endpoint by the server's `OnvifPtzBackend`
  (`falcon-server/src/ptz.rs`), which resolves the device's capabilities
  and its **first PTZ-capable media profile** once per camera and caches
  the outcome for the process — definitive no-PTZ refusals included;
  transient transport failures retry on the next command
  ([stream/onvif](../stream/onvif.md) D7). Cameras without the key —
  every runtime-`addCamera` camera included — refuse PTZ **without any
  network I/O**, so a non-ONVIF camera fails typed, never by timeout.
- **`Camera.ptzSupported: Boolean!`** reports the capability: `true` iff an
  ONVIF endpoint is configured for the camera. Deliberately config-derived,
  not a live device probe — listing cameras must never fan out SOAP calls;
  a configured device that turns out to have no PTZ service still refuses
  the mutations with `NOT_FOUND`.

Inputs:

| Input | Fields |
|---|---|
| `PtzContinuousMoveInput` | `cameraId: ID!`, `pan: Float`, `tilt: Float`, `zoom: Float`, `timeoutSeconds: Float` (device-enforced deadman; absent = the device default) |
| `PtzStopInput` | `cameraId: ID!`, `panTilt: Boolean` (default `true`), `zoom: Boolean` (default `true`) |
| `PtzAbsoluteMoveInput` | `cameraId: ID!`, `pan: Float`, `tilt: Float`, `zoom: Float`, `speed: Float` |
| `PtzRelativeMoveInput` | `cameraId: ID!`, `pan: Float`, `tilt: Float`, `zoom: Float`, `speed: Float` |

`PtzPreset { token: String!, name: String? }` — `token` is the device's
opaque preset handle, passed back verbatim to `ptzGotoPreset`; Falcon
stores no preset state of its own.

### Zone administration

Per-camera motion zones are specified in
[stream/recording](../stream/recording.md); the mutation surface landed
with the S77 backend (D8 records why it waited). The shape, pinned:

- **Read**: `Camera.zones: [CameraZone!]!` — the camera's **effective**
  zones (`CameraZone { name: String!, polygon: [[Float!]!]!, sensitivity:
  Float }`; `sensitivity: null` = inherits the camera's
  `motion_sensitivity`) — and `Camera.zonesSource: ZoneSource!`
  (`CONFIG` | `MUTATION`), the honesty signal a zone editor needs before
  overwriting config-managed zones.
- **Write**: `setCameraZones(input: { cameraId: ID!, zones: [ZoneInput!]!
  })` — `ZoneInput` is field-for-field a config `[[cameras.X.zones]]`
  entry, so the editor writes the same values a human hand-edits in the
  TOML. The write **replaces** the zone list (no merge). An empty list is a
  legal override meaning "no zones" (the implicit whole-frame zone),
  distinct from `clearCameraZones(cameraId)`, which deletes the override
  and returns the camera to config-managed zones. Both return the fresh
  `Camera`.
- **Validation is the config loader's, verbatim**: the mutation runs
  `falcon_core::validate_camera_zones` — same rules, same pinned messages
  (non-empty unique names, ≥ 3 vertices, coordinates in `[0.0, 1.0]`,
  sensitivity in `(0.0, 1.0]`, and the empty-mask rasterization error at
  the 320x180 analysis resolution) — surfaced as a `BAD_REQUEST` field
  error. One wire-only rule is added: a polygon vertex that is not exactly
  an `[x, y]` pair is
  ``zone "<name>": polygon vertices must be [x, y] pairs`` (the GraphQL
  list type cannot pin pair length).
- **Persistence and precedence** ([db/schema](../db/schema.md) migration
  0006, [stream/recording](../stream/recording.md)): the override lives in
  `cameras.zones_json`. **Non-NULL beats the config file** — at runtime and
  across restarts — because the mutation is the later operator intent;
  NULL means config-managed (the config file's zones, or none). Boot
  reconciliation never touches the column.
- **Live effect**: after the write commits, the resolver calls
  `CameraLifecycle::camera_zones_changed`, which rebuilds the running
  chain from its base config so the motion gate re-rasterizes with the new
  zones — a **recording boundary**, exactly like `updateCamera`
  ([server/wiring](../server/wiring.md) runtime lifecycle). A camera with
  no running chain is a no-op; the persisted zones apply at its next
  start. Zones gate recording only where `cameras.<label>.motion_gating`
  is `true` — the flag stays config-owned, and a zone write on an ungated
  camera persists but is inert until gating is enabled.

Camera administration through GraphQL remains what the mutation table
lists: `addCamera`, `updateCamera`, `removeCamera`, the zone mutations,
plus the PTZ surface above.

### Subscription

Each subscription calls `require_user`, subscribes to the event bus, and
`filter_map`s the stream on one payload variant
(`falcon-api/src/schema.rs:368-455`). Non-matching payloads — including the
bus's synthetic `Lagged` marker — are silently dropped.

| Field | Args | Payload matched | Per-camera filter |
|---|---|---|---|
| `detectionEvents` | `cameraId: ID` | `EventPayload::DetectionEvent` | yes (`schema.rs:382-387`) |
| `audioEvents` | `cameraId: ID` | `EventPayload::AudioEvent` | yes — same convention: absent arg = all cameras, present = equality on the payload's `camera_id` |
| `faceMatches` | `cameraId: ID` | `EventPayload::FaceMatchEvent` | yes (`schema.rs:402-407`) |
| `cameraStateChanged` | — | `EventPayload::CameraStateChanged` | no (`schema.rs:417-420`) |
| `segmentsWritten` | `cameraId: ID` | `EventPayload::SegmentWritten` | yes (`schema.rs:435-440`) |
| `systemHealth` | — | `EventPayload::SystemHealth` | no (`schema.rs:450-453`) |

**Event identity.** Bus payload structs deliberately carry no id or
timestamp (`falcon-core/src/event_bus.rs`); those live on the `Event`
envelope — `Event { id: EventId, at: DateTime<Utc>, payload }`
(`falcon-core/src/event_bus.rs:44-49`). Subscription resolvers map from the
**full envelope**, taking `id` from `evt.id` and
`occurred_at`/`at`/`recordedAt` from `evt.at`
(`falcon-api/src/schema.rs:382-453`), so a subscription
`DetectionEventOut.id` is the same ID a client later passes to
`acknowledgeDetection`. This holds because producers publish the envelope
with the persisted row's id and `occurred_at` via `Event::with_identity`
(`falcon-core/src/event_bus.rs`) — the CV scheduler does so for detection
and face-match events, each *after* inserting the row
(`falcon-cv/src/scheduler.rs`, owned by [cv/pipeline](../cv/pipeline.md)),
and the audio analyzer does the same for `AudioEvent`
([cv/audio](../cv/audio.md)), so a subscription `AudioEventOut.id` is the
id `acknowledgeAudioEvent` accepts.
Events with no persisted row (camera-state, system-health) keep
`Event::new`'s minted id and creation time; their resolvers still read
`evt.at` rather than fabricating a second timestamp at mapping time.

### Types and enums (`falcon-api/src/types.rs`)

| GraphQL type | Source | Built from |
|---|---|---|
| `Camera` | `types.rs` | `falcon_db::Camera`; complex fields `ptzSupported` (through `GraphQLContext.ptz`, PTZ section above) and `zones`/`zonesSource` (the effective-zone resolution, "Zone administration" above) |
| `CameraZone`, `ZoneSource` | `types.rs` | `From<&falcon_core::ZoneConfig>`; see "Zone administration" |
| `Recording` | `types.rs:97-104` | `falcon_db::Recording` (`types.rs:106-116`) |
| `Segment` | `types.rs:118-129` | `falcon_db::Segment` (`types.rs:131-145`) |
| `DetectionEventOut` | `types.rs:147-158` | `From<DetectionEventRow>` (`types.rs:160-174`) **and** `from_event(id, occurred_at, payload)` off the bus envelope (`types.rs:176-193`) |
| `AudioEventOut` | `types.rs` | `From<AudioEventRow>` **and** `from_event(id, occurred_at, payload)` off the bus envelope — fields `id`, `cameraId`, `recordingId?`, `segmentId?`, `occurredAt`, `label`, `confidence`, `acknowledgedAt?` (the row's columns 1:1, [db/schema](../db/schema.md)); the envelope-built form has `acknowledgedAt = null` |
| `PlaybackTimeline`, `PlaybackRecording`, `PlaybackSegment`, `PlaybackGap` | `types.rs` | assembled by the `playbackTimeline` resolver from `Segment`/`Recording` rows (`PlaybackSegment: From<&DbSegment>`) |
| `PtzPreset` | `types.rs` (`PtzPresetOut`) | `From<falcon_stream::PtzPreset>` — the ONVIF preset list, passed through |
| `FaceIdentity` | `types.rs:192-199` | `falcon_db::FaceIdentity` (`types.rs:201-211`) |
| `FaceMatch` | `types.rs` | `from_event(id, occurred_at, payload)` off the bus envelope (the subscription path) **and** `From<FaceMatchWithIdentity>` off a joined row (the `faceMatches` query path). Carries `recordingId`/`segmentId`, matching `DetectionEventOut` and `AudioEventOut` |
| `SystemHealth` | `types.rs:272-278` | `from_event(recorded_at, payload)` off the envelope (`types.rs:280-288`) / `from_row` (`types.rs:290-302`, severity→status: Info→Up, Warn→Degraded, Error→Down) |
| `LiveStream` | `types.rs:304-309` | built inline by the resolver |
| `CameraStateChange` | `types.rs:311-317` | `from_event(at, payload)` off the envelope (`types.rs:319-328`) |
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
{ identityId?, name, embedding: [Float!]! }` (`types.rs:413-418`),
`AudioFilterInput { cameraId?, label?, since?, until?, onlyUnacknowledged? }`
(field-for-field the same shape as `DetectionFilterInput`, mapped onto
`AudioFilter` in the repo layer), the four `Ptz*Input` types above, and
`SetCameraZonesInput { cameraId, zones: [ZoneInput!]! }` with
`ZoneInput { name, polygon: [[Float!]!]!, sensitivity? }` ("Zone
administration" above).

### Scalars: opaque `ID` ↔ typed UUIDs

All identifiers cross the wire as the opaque `ID` scalar (UUID text).
Outbound, `IntoId::into_id()` is implemented for `CameraId`,
`RecordingId`, `SegmentId`, `EventId`, `FaceIdentityId`,
`FaceEnrollmentId` (`falcon-api/src/scalars.rs:13-32`). Inbound,
`parse_camera_id` / `parse_recording_id` / `parse_segment_id` /
`parse_event_id` / `parse_face_identity_id` / `parse_face_enrollment_id`
(`falcon-api/src/scalars.rs:34-52`) return the `BAD_REQUEST`-coded field
error `invalid <Type>: …` on malformed input.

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
- **D5 — GraphQL is the sole public API.** One self-describing contract
  (SDL + introspection) covers queries, mutations, and real-time
  subscriptions over a single endpoint; clients from web UIs to Home
  Assistant integrations script against the same schema. The only non-GraphQL
  HTTP surfaces are the protocol-mandated ones: health, metrics, and HLS
  ([http.md](http.md)). Rejected: a parallel REST+OpenAPI surface (two
  contracts to version and document for zero capability gain) and
  gRPC (no browser story without a proxy).
- **D6 — Playback gaps are untyped absences.** `PlaybackGap` says *when*
  footage is missing, never *why*. Retention deletion, a camera outage, and
  a window that was never recorded all leave the same evidence in the
  metadata plane — no segment rows — and the schema does not manufacture a
  cause it cannot know. Operators correlate with `systemHealth` and
  `auditLog`. Rejected: a `reason` enum on the gap (would be a guess
  rendered as fact in a surveillance timeline).
- **D7 — Playback is one composite query, not a segment list plus client
  assembly.** Grouping into recordings and deriving gaps happens
  server-side because both need the recording rows and the duration
  arithmetic that the client would otherwise reimplement per frontend. The
  pagination policy (D1) is preserved unchanged underneath: `limit`/`offset`
  page the segment rows, `hasMore` tells the client to advance. Rejected: a
  Relay connection over segments (breaks the uniform policy for one field),
  and a client-side timeline built from `segments` (duplicated logic, and
  the gap tolerance would drift per client).
- **D8 — Zone mutations waited for the web frontend, then landed as the
  config shape on the wire (S77).** GraphQL exposed no zone surface until
  a client could draw one — an input shape for polygons pinned before the
  drawing UI existed would have been a guess frozen into a public
  contract. When they landed, `ZoneInput` was pinned as field-for-field
  the config file's zone entry (normalized coordinates and all), the
  validation as the config loader's own, and persistence as a per-camera
  **override** (`zones_json`, non-NULL beats config) rather than a
  migration of zones out of the config file — the config file remains a
  first-class zone source for declarative deployments, and
  `zonesSource`/`clearCameraZones` keep the override state visible and
  reversible. Rejected: shipping speculative `setCameraZones` early; a
  separate zones table (a one-column override needs no joins); writing
  zones back into the config file (the process would need write access to
  its own config, and A1 pins config as immutable per process).
- **D9 — PTZ is admin-gated, normalized, and stateless in Falcon.** The
  mutation surface mirrors ONVIF Profile S coordinates so the backend
  translates rather than reinterprets, presets stay device-side as opaque
  tokens, and out-of-range inputs are refused rather than clamped. Camera
  motion is a physical change to coverage, so it requires `"admin"` like
  camera configuration does. Rejected: storing presets in Falcon's database
  (a second source of truth that drifts from the device), and modelling
  move completion (ONVIF gives no reliable completion signal for Profile S).

## Assumptions

- **A1** — The HTTP layer ([api/http](http.md)) is the sole injector of
  `User` request data; resolvers never authenticate tokens themselves.
- **A2** — Bus delivery is best-effort: a lagging subscriber loses events
  (dropped `Lagged` markers, V. [core/event-bus](../core/event-bus.md)).
  Clients that need completeness re-query `detectionEvents` after a gap.
- **A3** — `public_origin` is a browsable absolute URL; `liveStream` does
  string concatenation on it, nothing more (`schema.rs:151-156`); the same
  holds for `playbackTimeline.vodPlaylistUrl`.
- **A4** — A playback client requests windows whose segment count fits a
  handful of pages; `playbackTimeline` is not a bulk-export interface and
  applies the same 500-row cap as every other list field.
- **A5** — Cameras that expose PTZ do so over ONVIF Profile S; devices with
  vendor-proprietary PTZ-only control are out of scope
  ([architecture](../architecture.md) D7).

## Current deviations

None.

