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
| `metrics` | `Option<MetricsHandle>` | Prometheus render handle; `None` ⇒ no `/metrics` route |
| `enable_playground` | `bool` | from `server.enable_playground` (default `true`) |
| `dev_noauth` | `bool` | runtime no-auth switch (= `!auth.enabled`, `falcon-server/src/wiring.rs:252`) |

### Route table

`api_router(state)` (`falcon-api/src/routes.rs:47-59`) mounts:

| Method + path | Handler | Auth | Response |
|---|---|---|---|
| `POST /graphql` | `graphql_handler` (`routes.rs:61-88`) | bearer, pre-execution | GraphQL JSON |
| `GET /graphql` | `graphql_ws_handler` (`routes.rs:90-115`) | bearer pre-upgrade (see [api/auth](auth.md) V1) | WS upgrade, subprotocols `graphql-transport-ws`, `graphql-ws` (`routes.rs:99`) |
| `GET /health/live` | `health_live` (`routes.rs:143-145`) | none | `200 ok` |
| `GET /health/ready` | `health_ready` (`routes.rs:147-151`) | none | dependency checks (target — V1) |
| `GET /playground` | `playground` (`routes.rs:137-141`) | none | HTML; route exists only when `enable_playground` (`routes.rs:52-54`); points at `/graphql` for both queries and subscriptions |
| `GET /metrics` | `metrics_handler` (`routes.rs:153-163`) | none | `Content-Type: text/plain; version=0.0.4` (`routes.rs:159`); route exists only when `metrics.is_some()` (`routes.rs:55-57`) |
| `GET /streams/…` | merged HLS router | none | owned by [stream/hls](../stream/hls.md); merged in `falcon-server/src/wiring.rs:260` |

Ungated routes return 404, not 403, when disabled (D3).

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
- **GET `/graphql` (WS)** (`routes.rs:100-114`): the resolved user (or
  dev-admin) is inserted into the connection's `Data`; on failure the
  upgrade still proceeds with no user and each operation fails with
  `UNAUTHENTICATED` ([api/auth](auth.md) V1 covers the target).

### Readiness (target)

`/health/live` answers process liveness only. `/health/ready` performs
real dependency checks: a database `SELECT 1` through the pool and a
storage `head` probe on a sentinel key; all healthy → `200` with a JSON
body naming each check, any failure → **503** with
`{"status":"degraded","checks":{…}}` detail. The composition root
provides the pool and storage handles to `ApiState` for this purpose.
Today it is a stub — V1.

### CORS policy

The policy (owned here; the layer is installed by
[server/wiring](../server/wiring.md)): a `tower_http::cors::CorsLayer`
built from `server.cors_allow_origins`
(`falcon-core/src/config.rs:97`) as an **exact-origin allowlist** — no
wildcards, no regex. An empty list (the default) means **no CORS headers
at all**: browsers enforce same-origin, non-browser clients are
unaffected. Today no layer exists anywhere — V2.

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
| `Internal(anyhow::Error)` | 500 |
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

- **V1** — `/health/ready` is an identical stub to `/health/live`: it
  ignores state and returns `200 ready` unconditionally
  (`falcon-api/src/routes.rs:147-151`). Target: real DB + storage checks
  with 503-on-degraded as designed above.
- **V2** — No CORS layer exists; `server.cors_allow_origins` is parsed
  but dead (`falcon-core/src/config.rs:97`,
  [configuration](../configuration.md) V1). Target: `CorsLayer` per the
  policy above, installed in [server/wiring](../server/wiring.md).
