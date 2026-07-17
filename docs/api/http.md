# HTTP surface

**Owns:** `falcon-api/src/routes.rs`, `falcon-api/src/error.rs`
**Related:** [api/graphql](graphql.md), [api/auth](auth.md), [stream/hls](../stream/hls.md), [server/wiring](../server/wiring.md), [core/observability](../core/observability.md), [configuration](../configuration.md)

## Purpose

One axum router serves everything Falcon exposes over HTTP: the GraphQL
endpoint (POST + WebSocket), health probes, the Prometheus scrape target,
the optional playground, and — merged in by the composition root — the HLS
streaming routes. This document pins the route table, `ApiState`, the
request-auth flow, the error-to-status mapping, and the CORS policy.

## Design

### `ApiState`

The router state (`falcon-api/src/routes.rs:20-27`):

| Field | Type | Meaning |
|---|---|---|
| `schema` | `FalconSchema` | the built GraphQL schema |
| `verifier` | `Arc<dyn TokenVerifier>` | bearer-token verifier ([api/auth](auth.md)) |
| `metrics` | `Option<MetricsHandle>` | Prometheus render handle; `None` ⇒ no `/metrics` route. The composition root passes `None` whenever `observability.metrics_bind` is set, so the scrape target exists only on the ops listener |
| `enable_playground` | `bool` | from `server.enable_playground` (default `true`) |
| `dev_noauth` | `bool` | runtime no-auth switch (= `!auth.enabled`, `falcon-server/src/wiring.rs`) |
| `readiness` | `Option<ReadinessProbe>` | composition-root-provided dependency probe for `/health/ready`; `None` ⇒ readiness collapses to liveness (tests/embeddings with nothing to probe) |

### `OpsState` and the split ops listener

`OpsState { metrics: Option<MetricsHandle>, readiness: Option<ReadinessProbe> }`
(`falcon-api/src/routes.rs`) is the state of `ops_router` — the router the
composition root serves from `observability.metrics_bind` when that key is
set ([../configuration.md](../configuration.md),
[../server/wiring.md](../server/wiring.md)). It carries no schema and no
verifier: the ops surface is `/metrics`, `/health/live`, `/health/ready`
and nothing else, unauthenticated by design (A2) and scoped by firewalling
the ops port. Both listeners render through the same
`render_ready`/`render_metrics` helpers, so responses are byte-identical.

### Route table

`api_router(state)` (`falcon-api/src/routes.rs`) mounts the **main** bind
(`server.bind`); `ops_router(state)` mounts the **ops** bind
(`observability.metrics_bind`, when set):

| Method + path | Bind | Handler | Auth | Response |
|---|---|---|---|---|
| `POST /graphql` | main | `graphql_handler` | bearer, pre-execution | GraphQL JSON |
| `GET /graphql` | main | `graphql_ws_handler` | bearer pre-upgrade **or** `connection_init` payload (see [api/auth](auth.md)) | WS upgrade, subprotocols `graphql-transport-ws`, `graphql-ws` |
| `GET /health/live` | main **and** ops | `health_live` | none | `200 ok` (always on the main bind: orchestrator probes target the app port) |
| `GET /health/ready` | main **and** ops | `health_ready` / `render_ready` | none | dependency checks: `200 {"status":"ready",…}` healthy, `503 {"status":"degraded",…}` on any failure |
| `GET /playground` | main | `playground` | none | HTML; route exists only when `enable_playground`; points at `/graphql` for both queries and subscriptions |
| `GET /metrics` | ops when `metrics_bind` set, else main | `metrics_handler` / `render_metrics` | none | `Content-Type: text/plain; version=0.0.4`; route exists only where a metrics handle is passed — never on both binds |
| `GET /streams/…` | main | merged HLS router | none | owned by [stream/hls](../stream/hls.md); merged in `falcon-server/src/wiring.rs` |
| `GET /ui`, `GET /ui/*` | main | merged ops-UI router | none (page content; its GraphQL calls authenticate normally) | owned by [../server/ops-ui.md](../server/ops-ui.md); merged only when `server.enable_ui` |

Ungated routes return 404, not 403, when disabled (D3) — including
`/metrics` on the main bind when the split ops bind is configured.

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

### Readiness

`/health/live` answers process liveness only. `/health/ready` performs
real dependency checks through the composition-root-provided
`ReadinessProbe` closure (`readiness_probe(repos, storage, disk)`,
`falcon-api/src/routes.rs`): a lightweight database query through the pool
(the `database` check), a storage `head` on the sentinel key
`_falcon/readiness-probe` (the `storage` check — a missing object still
proves the backend reachable; only an error is a failure), and — when the
composition root wires a `DiskMonitor`
([../storage/interface.md](../storage/interface.md)) — the free-space
watermark (the `disk` check, failing below
`storage.disk_min_free_bytes`). The probe returns a `ReadinessReport`
mapping each check name to `Ok` or `Failed(detail)`.

The handler renders it as JSON: all healthy → **200**
`{"status":"ready","checks":{"database":"ok","storage":"ok"}}`; any check
failed → **503** `{"status":"degraded","checks":{…}}` where the failed
check's value is its error detail string. When `readiness` is `None` (no
dependencies to probe — tests, embeddings) readiness collapses to
liveness: `200 {"status":"ready","checks":{}}`.

The composition root builds the probe from the runtime `Repositories`
and `Arc<dyn Storage>` handles before they are moved into the GraphQL
context (`falcon-server/src/wiring.rs`).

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
(`error.rs:54-63`). Inside GraphQL execution, `ApiError` converts through
`async_graphql`'s blanket `From<E: std::error::Error>` (`error.rs:65-66`)
into a field error; auth guards attach string `code` extensions instead
(`UNAUTHENTICATED` / `FORBIDDEN` / `NOT_FOUND`,
[api/graphql](graphql.md)).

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
- **D3 — Conditional routes over guarded handlers.** `/playground` and
  `/metrics` are not mounted at all when disabled (`routes.rs:52-57`),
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
- **D5 — Readiness is the alert channel, not a kill switch.** A failing
  `disk` (or `storage`) check degrades `/health/ready` to 503 so monitors
  and orchestrators see the condition, while recording continues
  best-effort — a surveillance server must keep capturing whatever it still
  can rather than stop because a watermark tripped. Consequence for
  operators: do **not** configure the orchestrator to kill the process on
  readiness failure alone; liveness (`/health/live`) is the restart signal.
  Rejected: failing writes proactively below the watermark (turns a
  warning threshold into an outage).

## Assumptions

- **A1** — TLS is terminated upstream (reverse proxy / ingress); Falcon
  binds plain HTTP.
- **A2** — `/metrics` and `/streams/*` are network-trusted: neither is
  authenticated, so the operator scopes them via network policy (the
  compose stack's Prometheus relies on unauthenticated `/metrics`,
  [operations/deployment](../operations/deployment.md)).
- **A3** — Request bodies are small (GraphQL documents); no body-size or
  rate limiting is applied at this layer.

## Current deviations

None.
