---
title: "HTTP surface"
status: draft
---

**Owns:** `falcon-api/src/routes.rs`, `falcon-api/src/error.rs`, `falcon-core/src/build_info.rs` (the build identity behind `GET /version`; it lives in `falcon-core` so the UI shell can inject it too, but this document specifies it)
**Related:** [api/graphql](graphql.md), [api/auth](auth.md), [stream/hls](../stream/hls.md), [server/wiring](../server/wiring.md), [core/observability](../core/observability.md), [configuration](../configuration.md), [operations/reverse-proxy](../operations/reverse-proxy.md)

## Purpose

One axum router serves everything Falcon exposes over HTTP: the GraphQL
endpoint (POST + WebSocket), health probes, the Prometheus scrape target,
and — merged in by the composition root — the HLS
streaming routes. This document pins the route table, `ApiState`, the
request-auth flow, the error-to-status mapping, and the CORS policy.

## Design

### `ApiState`

The router state (`falcon-api/src/routes.rs:20-27`):

| Field | Type | Meaning |
|---|---|---|
| `auth` | `Authn` | credential resolver, login limiter and setup token ([api/auth](auth.md)) |
| `verifier` | `Arc<dyn TokenVerifier>` | bearer-token verifier ([api/auth](auth.md)) |
| `metrics` | `Option<MetricsHandle>` | Prometheus render handle; `None` ⇒ no `/metrics` route. The composition root passes it only to the ops listener (`server.ops_bind`), so the scrape target exists nowhere else |
| `dev_noauth` | `bool` | runtime no-auth switch (= `!auth.enabled`, `falcon-server/src/wiring.rs`) |

### `OpsState` and the ops listener

`OpsState { probes: Probes, metrics: Option<MetricsHandle> }`
(`falcon-api/src/host/probes.rs`) is the state of `ops_router` — the router
the composition root serves from `server.ops_bind`
([../configuration.md](../configuration.md),
[../server/wiring.md](../server/wiring.md)), and mounts without `metrics`
on the main bind. It carries no verifier: the ops surface is `/metrics`,
`/livez`, `/readyz`, `/startupz` and nothing else, unauthenticated by
design (A2) and scoped by firewalling the ops port. Both listeners share
one `Probes`, so their probe answers are identical.

### Route table

`api_router(state)` (`falcon-api/src/routes.rs`) mounts the **main** bind
(`server.bind`); `ops_router(state)` mounts the **ops** bind
(`server.ops_bind`):

| Method + path | Bind | Handler | Auth | Response |
|---|---|---|---|---|
| `POST /graphql` | main | `graphql_handler` | bearer, pre-execution | GraphQL JSON |
| `GET /graphql` | main | `graphql_ws_handler` | bearer pre-upgrade **or** `connection_init` payload (see [api/auth](auth.md)) | WS upgrade, subprotocols `graphql-transport-ws`, `graphql-ws` |
| `GET /livez` | main **and** ops | `render_live` | none | `200 ok` while the heartbeat is fresh; `503 stalled: …` once it is older than 10 s |
| `GET /readyz` | main **and** ops | `render_ready` | none | `200 {"status":"ready",…}` healthy, `503 {"status":"starting"}` before startup is done, `503 {"status":"degraded",…}` on any failed check |
| `GET /startupz` | main **and** ops | `render_startup` | none | `200 {"status":"started","steps":{…}}` once every step is done, else `503 {"status":"starting",…}` |
| `GET /version` | main | `version` | **none, deliberately** | `200` JSON `{version, revision, license, sourceUrl}`. Falcon is AGPL-3.0-only and is reached over a network, so licence section 13 owes every remote user the Corresponding Source of the version they are talking to; an offer that first demands credentials is not an offer. Carries a version, a build revision (`null` unless the build set `FALCON_GIT_SHA`), a licence identifier and a URL — no configuration, no camera, no deployment detail |
| `GET /api/system/camera-health` | main | `camera_health` | `view`; granted cameras only | per camera: bitrate, fps, gaps, decoder lag, inference latency, analysis rate; see [Health](#health-adr0067) |
| `GET /api/system/storage-health` | main | `storage_health` | `admin` | disk space, footage against each quota, and when either runs out |
| `/api/holds`, `POST /api/cameras/{camera_id}/holds`, `POST /api/review/{review_item_id}/holds` | main | `falcon-api/src/routes/holds.rs` | `view` to read, `operate` to create and delete; granted cameras only | retention holds; see [stream/retention](../stream/retention.md) |
| `GET /api/review/search`, `GET /api/review/summary`, `PUT`/`DELETE /api/review/{review_item_id}/reviewed` | main | `falcon-api/src/routes/review/search.rs` | `view`; granted cameras only | review items by what was in them; see [Review search](#review-search-adr0069) |
| `GET /api/faces/sightings` | main | `falcon-api/src/routes/faces.rs` | `view`; granted cameras only | every face seen, by label; see [cv/face](../cv/face.md) |
| `/api/faces/unassigned` | main | `falcon-api/src/routes/faces/unassigned.rs` | `admin` | faces kept to enroll people from; see [cv/face](../cv/face.md) |
| `GET /api/cameras/{id}/activity` | main | `camera_activity` | `view`; granted cameras only | how much moved and what was active over a range; see [Motion activity](#motion-activity-adr0070) |
| `GET /api/stills` | main | `list_stills` | `view`; granted cameras only | stored still frames, newest first; see [Still frames](#still-frames-adr0065) |
| `GET /api/search` | main | `search_events` | `view`; granted cameras only | event thumbnails that match a text, best first; see [Event search](#event-search-adr0081) |
| `GET /api/stills/{id}/image` | main | `still_image` | `view`; granted cameras only | `image/jpeg` |
| `GET /api/cameras/{id}/snapshot` | main | `camera_snapshot` | `view`; granted cameras only | `image/jpeg` of the main stream now |
| `POST /api/cameras/{id}/talk` | main | `talk_to_camera` | `operate`; granted cameras only | `204` once the camera was sent the audio; see [Talk-back](#talk-back-adr0082) |
| `GET /metrics` | ops only | `render_metrics` | none | `Content-Type: text/plain; version=0.0.4`; never on the main bind (adr/0076) |
| `GET /streams/{camera_id}/…` | main | merged HLS router | a [stream token](auth.md#stream-tokens) for the camera | owned by [stream/hls](../stream/hls.md); merged in `falcon-server/src/wiring.rs` |
| `GET /ui`, `GET /ui/*` | main | merged ops-UI router | none (page content; its GraphQL calls authenticate normally) | owned by [../server/ops-ui.md](../server/ops-ui.md); merged only when `server.enable_ui`. Unmatched `/ui/*` paths return the app shell (SPA fallback) — including `/ui/auth/callback`, which is a static route: **no handler here parses an authorization code** |

Ungated routes return 404, not 403, when disabled (D3) — including
`/metrics` on the main bind.

### Request authentication flow

`resolve_user` (`falcon-api/src/routes.rs:117-135`): when `dev_noauth` it
returns `Ok(None)` immediately (injection happens in the handler); else it
reads `Authorization`, requires the `Bearer ` prefix
(`routes.rs:130-132`), and verifies via `state.verifier`.

- **POST `/graphql`** (`routes.rs:67-85`): verified user → injected as
  request data; no header under `dev_noauth` → `dev_admin()` injected;
  no header otherwise → **401** `missing or invalid Authorization header`;
  verification error → **401** with the error text. Every POST therefore
  requires a valid token outside dev-noauth — execution is never reached
  anonymously.
- **GET `/graphql` (WS)**: the `Authorization` header is resolved before
  the upgrade; the outcome plus the `connection_init` payload are handed to
  `resolve_ws_user` inside `on_connection_init`, which decides the
  connection's principal ([api/auth](auth.md)). A valid header token or a
  valid `connection_init` token authenticates; a present-but-invalid token
  (from either source) **rejects the handshake** with a `connection_error`
  rather than opening an anonymous connection. Under `dev_noauth` the
  synthetic `dev_admin()` is injected.

### Client IP resolution and the trusted-proxy allowlist

Falcon runs behind a reverse proxy (A1), so the TCP peer address is
routinely the proxy's, not the client's. Auth-failure logs
([api/auth](auth.md)) and admin-mutation audit entries
([api/graphql](graphql.md)) are worthless if they all record the same
loopback address — but honoring `X-Forwarded-For` unconditionally is worse
than useless: **any client can set that header**, so an unconditional
implementation lets an attacker write arbitrary IPs into the security log
and forge the identity of every rate-limit and blocklist decision made
downstream of it. That spoofing vector is why the allowlist below is
mandatory and why it is **empty by default** — a Falcon that has not been
told which proxy fronts it must not believe anything a client says about
its own address.

`client_ip(peer_addr, headers, trusted)` (`falcon-api/src/routes.rs`)
resolves one `ClientIp` per request, injected as a request extension
alongside the `User`:

1. If `peer_addr` is **not** in the trusted set, the result is `peer_addr`.
   `X-Forwarded-For` and `X-Real-IP` are ignored entirely — not parsed, not
   logged as a hint.
2. If `peer_addr` **is** trusted, `X-Forwarded-For` is parsed as a
   comma-separated list, left (original client) to right (nearest proxy).
   Walking **right to left**, entries that are themselves in the trusted set
   are skipped; the first non-trusted entry is the client IP — the
   **rightmost untrusted hop**. This is the leftmost address the chain's
   own trusted proxies vouch for; everything further left was appended by
   something Falcon does not trust and is discarded.
3. If every entry is trusted, or the header is absent, malformed, or
   contains no parseable address, the result falls back to `peer_addr`.
   A malformed header is never a request error — client IP is telemetry,
   not authorization input (D7).

The trusted set is `server.trusted_proxies`: a list of CIDR strings
(IPv4 or IPv6, a bare address meaning a `/32` or `/128`), default **`[]`**.
Empty ⇒ step 1 always applies ⇒ `X-Forwarded-For` is never honored. An
entry that fails to parse as a CIDR is a **startup** validation error, not
a silently-dropped rule.

`ClientIp` is consumed by the auth-failure log and counter
([api/auth](auth.md)) and by the `client_ip` field of admin-mutation audit
entries ([api/graphql](graphql.md)). It is deliberately **not** a metric
label anywhere — client addresses are unbounded cardinality
([core/observability](../core/observability.md) A3).

### Several servers (adr/0075)

Servers sharing a PostgreSQL database all answer the whole API. Live view
and snapshots exist only where a camera is recorded, as does the newest
footage, still in the spool: `relay_to_owner`
(`falcon-server/src/cluster/relay.rs`) passes `/streams/{id}/live/*`,
`/api/cameras/{id}/snapshot`, and recorded media missing here on to that
server, at its `cluster.advertise_host`, as the caller sent them. The other
server authenticates and answers; `X-Falcon-Relayed` keeps it from passing
the request on again. While a camera changes hands these answer `503` with
`Retry-After`.

Each server's event streams carry every server's events: it reads those of
the others from the journal, woken by `NOTIFY`.

### Probes (adr/0076)

The ops listener binds first, before anything else is wired, so every
probe answers through a slow boot.

- **`/livez`** — the process loop is alive. A supervised `heartbeat` task
  beats every second; a beat older than `LIVENESS_STALL` (10 s) fails the
  probe. The only probe a restart can fix.
- **`/startupz`** — the boot steps are done: `migrations` (the pool is
  connected and, with `database.auto_migrate`, migrated), `models` (every
  configured model loaded or its fallback chosen) and `keys` (with
  encryption on, the master key read and decoded once at boot).
- **`/readyz`** — 503 `starting` until startup is done, then the
  composition root's `ReadinessProbe`
  (`readiness_probe(repos, storage, stores, ownership)`): a lightweight database
  query (`database`), a storage `head` on the sentinel key
  `_falcon/readiness-probe` (`storage`; a missing object still proves the
  backend reachable, only an error fails), the last identity check of every
  store (`stores`: fails with the cause while a store does not match the
  database, [storage/identity](../storage/identity.md)), and camera ownership
  (`cameras`: ready when the process runs at least one of the cameras it is
  to record, or there is none: those it leases when it shares its database
  (adr/0075), every stored one otherwise). A server that cannot renew its
  leases is not ready. **It never checks disk**: a full disk is the disk
  gauges' alert, not a reason to stop taking traffic.

`/readyz` renders the report as JSON: all healthy → **200**
`{"status":"ready","checks":{"cameras":"ok","database":"ok","storage":"ok","stores":"ok"}}`;
any check failed → **503** `{"status":"degraded","checks":{…}}` where the
failed check's value is its error detail string.

### Health (adr/0067)

Two reads in `falcon-api/src/routes/system.rs` feed the dashboard. The
probes above answer "should this process get traffic"; these answer "is
footage being recorded, and for how long can it be kept".

**`/api/system/camera-health`** reads the in-memory meter of each camera
this process runs ([core/observability](../core/observability.md)). A null
is not a zero: null means not measured (camera not run here, not
connected, not analysed, nothing decoded or inferred in the last minute),
0 means measured and silent. An `analysis_rate.shed_steps` above 0 means the
camera is analysed less often than configured
([cv/pipeline](../cv/pipeline.md#rate-shedding)).

**`/api/system/storage-health`** projects footage growth from the day that
ended an hour ago. Each retention tier grows at that rate until it holds
its day window's worth, then stays level, so a store in its steady state is
`stable` rather than about to fill.

| `outcome` | Meaning |
|---|---|
| `unknown` | under two hours of history, or the footage held does not reach back over the measured day, so some may have been deleted; for the disk, of any camera not already held by its quota |
| `stable` | the limit is not reached within a year |
| `fills` | it is reached at `fills_at` |
| `full` | it is reached: the oldest footage no hold keeps is being deleted, or, on a disk with `storage.disk_evict_enabled = false`, the disk goes on filling |

Footage under a retention hold (`held_bytes`) counts towards the quota and
never expires, so a camera settles that much higher (adr/0064). When it
alone exceeds the quota, the camera's `warnings` has `held_exceeds_quota`.

The disk's limit is `min_free_bytes`, where eviction starts, not zero:
`storage.evict_horizon` of recording at the current write rate, and never
less than `storage.disk_min_free_bytes`, which it is with eviction disabled
(adr/0066). Retention skips a camera whose recording settings
cannot be read, so all its footage is counted, as kept forever. The endpoint reads the whole footage index: poll it in minutes.

### Review search (adr/0069)

**`/api/review/search`** finds review items; a tracked object is found through
the item that grouped it. An item must pass every filter sent.

| Filter | Passes |
|---|---|
| `camera_id`, `group_id`, `label`, `zone`, `identity_id` | any value of the parameter, repeated for several: `label=person&label=car` |
| `face` | somebody whose face has this label was in view during the item, their face seen then or earlier: `known`, `unknown` or `cant_tell`; repeats |
| `min_score` | a label of the item scored at least this; with `label`, one of the labels named |
| `severity`, `since`, `until`, `bookmarked`, `false_positive` | as `GET /api/review` |
| `reviewed` | the caller's own mark, set with `PUT /api/review/{review_item_id}/reviewed` |

Filters describe the item, not one object: `label=person&zone=porch` passes an
item with a person in the yard and a dog on the porch. `next_cursor` leads to
the next page and is absent on the last. An open item's scores can trail by
less than 0.1 until it closes.

**`/api/review/summary`** takes the same filters and counts items per day and
severity, leaving out days without any. Days are UTC unless
`utc_offset_minutes` says otherwise.

**Reviewed** is each user's own; **acknowledged** is one mark every user
shares. Neither sets the other.

### Still frames (adr/0065)

**`/api/stills`** lists what [analysis stored](../cv/pipeline.md#still-frames):
filter by `review_item_id` for an item's snapshot and thumbnail, or by
`camera_id`, `kind=preview`, `since` and `until` for a timeline's sheets. An
image answers 404 once retention has deleted it.

**`/api/cameras/{id}/snapshot`** decodes the main stream's latest keyframe for
the request, at full size with the camera's privacy masks, and stores nothing.
It works without detection. `Falcon-Captured-At` says when the frame was
received.

| Status | Meaning |
|---|---|
| 422 | the main stream is H.265, which Falcon does not decode ([ADR 0013](/developer/decisions/0013-no-hardware-decode/)), or the keyframe is damaged. With an H.264 `substream_url` and detection on, `/api/stills` still has pictures |
| 503 | the camera is not running, has sent no keyframe for a minute, or ten seconds passed waiting for other snapshots: one is decoded at a time |

A keyframe is decoded once; requests before the next one share its JPEG.

### Event descriptions (adr/0083)

`description` on a review item is a sentence a model wrote about its thumbnail
([cv/descriptions](../cv/descriptions.md)), a guess that may be wrong. The
list, the search and every answer about one item carry it. It is `null` until
written, and always in the event stream: read the item again to get it.

### Event search (adr/0081)

**`/api/search?query=`** ranks events by how well their thumbnails match an
English text ([cv/search](../cv/search.md)), narrowed by `camera_id`,
`group_id`, `since` and `until`. Each match is a `score` and a `still`, whose
`review_item_id` names the event. The best matches come back however poor they
are: `score` ranks within one answer and has no threshold. It answers 503
while search is off or a model is missing.

### Talk-back (adr/0082)

**`POST /api/cameras/{id}/talk`** plays a recording through a camera's
speaker, over its [ONVIF backchannel](../stream/ingest.md#talk-back-adr0082).
**It has only been tried on a fake camera**: whether a real one plays it is
unknown.

It is off until `talkback_enabled` is set on the camera
([configuration](../configuration.md)). The body is one utterance, at most
30 seconds, as a WAV file of 16-bit mono PCM at 8 kHz:

```bash
ffmpeg -i hello.m4a -ac 1 -ar 8000 -c:a pcm_s16le hello.wav
curl -X POST -H "Authorization: Bearer $TOKEN" -H 'Content-Type: audio/wav' \
  --data-binary @hello.wav "$FALCON/api/cameras/$CAMERA/talk"
```

The answer comes when the audio has been played, so a proxy must wait at
least that long. Closing the request stops the audio. What was said is not
stored; who spoke, and when, is in the audit log as `camera.talk`.

| Status | Meaning |
|---|---|
| 400 | not a WAV file of that format, empty, or too long |
| 409 | somebody else is talking to the camera, or it is still ending their session. Nothing is queued |
| 422 | `talkback_enabled` is off, or the camera has no backchannel that takes G.711 |
| 500 | the server cannot use the camera as stored, for example because the master key does not open its credentials. The log says why |
| 503 | the camera did not answer or refused the session, or ended it before the audio did |

With several servers on one database each knows only its own talker; a
second one at another server is the camera's to refuse.

### Motion activity (adr/0070)

**`/api/cameras/{id}/activity?from=&to=&resolution=`** says where the
[activity](../cv/pipeline.md#motion-activity) is in a range, for a heat strip
along the timeline. `/timeline` stays the one for the footage itself.

- Each bucket holds the **largest** `motion_area` and every label of the 10 s
  buckets in it, so ten seconds of motion still shows in a year-long strip.
- `resolution` is seconds a bucket, rounded up to a multiple of 10;
  `bucket_seconds` says what was used. Without it, about 1000 buckets come
  back. More than 5000 is a 400.
- Buckets are aligned to the Unix epoch, not to `from`, so panning moves the
  strip without changing it. The first may start before `from`.
- A missing bucket was not analysed, or its footage is gone. A quiet one is
  there with area 0. A camera analysed only on its own detector's motion
  (`onvif`) has none while that is quiet.

### HTTP metrics middleware

`track_http_metrics` (`falcon-api/src/routes.rs`) is an
`axum::middleware::from_fn` layer installed by the composition root on the
**main** router only, emitting `falcon_http_requests_total{route, status}`
and `falcon_http_request_seconds{route}` with the `MatchedPath` route
template as the label (bounded cardinality; `unmatched` fallback) — catalog
and rationale in [core/observability](../core/observability.md).

### CORS policy

The policy is owned here — the builder `cors_layer(origins)`
(`falcon-api/src/routes.rs`) — and the layer is installed by
[server/wiring](../server/wiring.md). It is a `tower_http::cors::CorsLayer`
built from `server.cors_allow_origins`
(`falcon-core/src/config.rs`) as an **exact-origin allowlist** — no
wildcards, no regex. Origins are compared by their canonical ASCII
serialization (`Url::origin().ascii_serialization()`), so a listed origin
echoes back verbatim in `Access-Control-Allow-Origin` while any other
origin receives no such header. An empty list (the default) means **no
CORS headers at all** (`CorsLayer::new()`): browsers enforce same-origin,
non-browser clients are unaffected.

### Error taxonomy: `ApiError`

`ApiError` (`falcon-api/src/error.rs:8-38`) and its status mapping
(`error.rs:42-51`):

| Variant | Status |
|---|---|
| `Unauthorized(String)` | 401 |
| `Forbidden(String)` | 403 |
| `NotFound(String)` | 404 |
| `BadRequest(String)` | 400 |
| `Conflict(String)` | 409 |
| `Internal(Box<dyn Error + Send + Sync>)` | 500 |
| `Database(DbError)` | 500 |
| `Storage(StorageError)` | 500 |
| `Cv(CvError)` | 500 |
| `Stream(StreamError)` | 500 |

As an HTTP response the body is JSON
`{"error": "<Display>", "code": <numeric status>}`
(`error.rs:54-63`). Inside GraphQL execution, classifiable outcomes are
built by the coded-error helpers instead (`UNAUTHENTICATED` /
`FORBIDDEN` / `NOT_FOUND` / `BAD_REQUEST` / `CONFLICT` string `code`
extensions with pinned messages, and repository errors mapped opaquely
for internal-class failures — [api/graphql](graphql.md) error contract);
only 500-class leftovers like `ApiError::Internal` still convert through
`async_graphql`'s blanket `From<E: std::error::Error>` (`error.rs:65-66`).

## Decisions

- **D1 — Two error schemes, deliberately.** Transport-level failures
  (missing/invalid token, non-GraphQL routes) use HTTP status codes with
  the JSON `{error, code}` body; failures *inside* a GraphQL execution
  return HTTP 200 with spec-standard `errors[]` carrying string `code`
  extensions. This follows GraphQL convention — clients multiplex many
  fields per request, so one HTTP status cannot describe per-field
  outcomes. Rejected: mapping GraphQL errors onto HTTP statuses (breaks
  batched queries and most client libraries).
- **D2 — Authenticate before execution for HTTP POST.** Token
  verification happens in the handler, not in a resolver, so
  unauthenticated traffic is rejected with 401 before any schema work
  (`routes.rs:74-84`). The `me`-as-anonymous-probe pattern is given up on
  the POST path; `dev-noauth` and the WS path retain it.
- **D3 — Conditional routes over guarded handlers.** `/metrics` and `/ui`
  are not mounted at all when disabled (`routes.rs:52-57`),
  yielding 404. A surveillance server should not advertise the existence
  of disabled surfaces. Rejected: always-mounted handlers returning
  403/503.
- **D4 — axum, kept deliberately.** The public contract is GraphQL
  ([graphql.md](graphql.md) D5), which is self-describing via SDL and
  introspection, so a framework whose differentiator is OpenAPI generation
  buys nothing here — the non-GraphQL routes are a handful of
  protocol-mandated endpoints (health, metrics, HLS). axum's tower
  ecosystem (`tower-http` CORS/trace layers, `async-graphql-axum`) is
  exactly the middleware Falcon composes. Rejected: Salvo (its OpenAPI
  guarantees are moot for a GraphQL API; migration would be churn with
  zero feature gain) and actix-web (its own runtime conventions vs plain
  tokio/tower).
- **D5 — Readiness takes a replica out of rotation; it is not a kill
  switch.** A failing `storage` or `database` check degrades `/readyz` to
  503 while recording continues best-effort. Consequence for operators: do
  **not** restart the process on readiness failure; `/livez` is the
  restart signal. Disk is not a readiness input at all (adr/0076).
- **D6 — Rate limiting and flood protection belong to the reverse proxy,
  not to Falcon.** Falcon applies no request-rate limit, no connection cap,
  and no body-size limit of its own, and this is a boundary rather than a
  gap. Rationale, two parts. First, [philosophy](../philosophy.md) T1: a
  component does one thing, and traffic shaping is a solved job that edge
  proxies already do well — reimplementing token buckets inside the
  application would be a worse version of software the operator is already
  running. Second and decisively, **the proxy sees traffic Falcon never
  should**: L3/L4 floods, slowloris, TLS-handshake abuse, and volumetric L7
  attacks are absorbed before a request ever reaches a tokio task, whereas
  an in-process limiter can only respond after Falcon has spent the
  accept, the TLS-terminated read, and a task to decide it is being
  attacked. A limiter that runs downstream of the resource it protects
  does not protect it. The shipped edges (Caddy for compose, an Ingress
  on Kubernetes) carry no request-rate limiter (adr/0041): the sign-in
  throttle bounds credential guessing in-process (adr/0039), and
  [operations/reverse-proxy](../operations/reverse-proxy.md) owns the
  guidance for an operator who adds one at the edge.
  Consequence, stated plainly: **a Falcon exposed directly to the internet
  with no proxy in front of it is an unsupported deployment.** Rejected:
  `tower_governor` or a hand-rolled limiter layer (duplicates proxy
  functionality, adds a tuning knob per route against
  [philosophy](../philosophy.md) T4, and still cannot see the traffic that
  matters).
- **D7 — Client IP is telemetry, never an authorization input.** The
  resolved `ClientIp` feeds logs and audit rows only; no code path grants,
  denies, or rate-limits on it. This keeps the trusted-proxy allowlist's
  failure mode bounded — a misconfigured allowlist produces wrong log
  fields, never wrong access decisions — and it is why a malformed
  `X-Forwarded-For` degrades to `peer_addr` instead of rejecting the
  request. Authorization remains exactly one thing: a verified bearer JWT
  ([api/auth](auth.md)). Rejected: IP allowlisting as a second auth factor
  (belongs in the proxy or the firewall, per D6).

## Assumptions

- **A1** — TLS is terminated upstream (reverse proxy / ingress); Falcon
  binds plain HTTP.
- **A2** — `/metrics` is network-trusted: it is not
  authenticated, so the operator scopes it via network policy (the
  development stack's Prometheus relies on unauthenticated `/metrics`,
  [operations/deployment](../operations/deployment.md)).
- **A3** — Request bodies are small (GraphQL documents), and no body-size
  or rate limiting is applied at this layer **by design, not by omission**
  — both belong to the reverse proxy (D6,
  [operations/reverse-proxy](../operations/reverse-proxy.md)). What Falcon
  assumes is that such a proxy is deployed: an unfronted Falcon has no
  flood protection at all.
- **A4** — Exactly one reverse-proxy hop appends to `X-Forwarded-For` per
  trusted device, and the proxy is configured to append rather than replace
  it; the rightmost-untrusted-hop rule is correct only for append-style
  chains, which is what Caddy and ingress controllers produce by default.

## Current deviations

None.
