---
title: "HTTP surface"
status: draft
---

**Owns:** `falcon-api/src/routes.rs`, `falcon-api/src/request_origin.rs`, `falcon-api/src/error.rs`, `falcon-core/src/build_info.rs` (the build identity behind `GET /version`; it lives in `falcon-core` so the UI shell can inject it too, but this document specifies it)
**Related:** [api/graphql](graphql.md), [api/auth](auth.md), [stream/hls](../stream/hls.md), [server/wiring](../server/wiring.md), [core/observability](../core/observability.md), [configuration](../configuration.md), [operations/reverse-proxy](../operations/reverse-proxy.md)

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
| `GET /version` | main | `version` | **none, deliberately** | `200` JSON `{version, revision, license, sourceUrl}`. Falcon is AGPL-3.0-only and is reached over a network, so licence section 13 owes every remote user the Corresponding Source of the version they are talking to; an offer that first demands credentials is not an offer. Carries a version, a build revision (`null` unless the build set `FALCON_GIT_SHA`), a licence identifier and a URL — no configuration, no camera, no deployment detail |
| `GET /playground` | main | `playground` | none | HTML; route exists only when `enable_playground`; points at `/graphql` for both queries and subscriptions |
| `GET /metrics` | ops when `metrics_bind` set, else main | `metrics_handler` / `render_metrics` | none | `Content-Type: text/plain; version=0.0.4`; route exists only where a metrics handle is passed — never on both binds |
| `GET /streams/…` | main | merged HLS router | none | owned by [stream/hls](../stream/hls.md); merged in `falcon-server/src/wiring.rs` |
| `GET /ui`, `GET /ui/*` | main | merged ops-UI router | none (page content; its GraphQL calls authenticate normally) | owned by [../server/ops-ui.md](../server/ops-ui.md); merged only when `server.enable_ui`. Unmatched `/ui/*` paths return the app shell (SPA fallback) — including `/ui/auth/callback`, which is a static route: **no handler here parses an authorization code** |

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

### Host and Origin checks

`refuse_foreign_requests` (`falcon-api/src/request_origin.rs`, [ADR 0033](/developer/decisions/0033-loopback-by-default-with-host-and-origin-checks/))
wraps every main-listener route — GraphQL POST and the WebSocket upgrade,
streams, health, the UI, CORS preflights — and answers `403` with one
fixed `ApiError::Forbidden` body (`{"error": "forbidden: foreign Host or
Origin", "code": 403}`, D1) that never echoes the offending value (logged
at `debug` instead). The Host rule runs first:

- **Host** (the URI authority when there is none, as in HTTP/2): allowed
  when absent, an IP literal, `localhost` or `*.localhost`, or a
  `server.allowed_hosts` entry — case-insensitive, port and one trailing
  `.` ignored, exact names only. This is the DNS-rebinding defence: a
  page on an attacker's name that resolves to Falcon's address still
  sends that name.
- **Origin**: allowed when absent, when it is `server.public_origin` or in
  `server.cors_allow_origins`, or when its host and port equal the
  `Host`'s, a port-less `Host` standing for the Origin scheme's default
  port (the scheme is not compared). `Origin: null` and other opaque
  origins are refused. This keeps another site's page from posting to the
  API or opening a subscription socket from a browser. Clients that send
  no `Origin` (CLI, `curl`, bearer-token apps) are unaffected.

The operations listener is not checked.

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
and rationale in [core/observability](../core/observability.md). It wraps
the Host and Origin checks and the CORS layer, so refusals
(`status="403"`) and CORS-answered preflights are counted too.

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
non-browser clients are unaffected. On the main listener the
[Host and Origin checks](#host-and-origin-checks) run first: an `Origin`
that is not the request's own, `server.public_origin`, or listed here gets
`403` before this layer sees it, preflights included.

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
- **D6 — Rate limiting and flood protection belong to the reverse proxy,
  not to Falcon.** Falcon applies no request-rate limit, no connection cap,
  and no body-size limit of its own, and this is a boundary rather than a
  gap. Rationale, two parts. First, [philosophy](../philosophy.md) T1: a
  component does one thing, and traffic shaping is a solved job that nginx
  and Traefik already do well — reimplementing token buckets inside the
  application would be a worse version of software the operator is already
  running. Second and decisively, **the proxy sees traffic Falcon never
  should**: L3/L4 floods, slowloris, TLS-handshake abuse, and volumetric L7
  attacks are absorbed before a request ever reaches a tokio task, whereas
  an in-process limiter can only respond after Falcon has spent the
  accept, the TLS-terminated read, and a task to decide it is being
  attacked. A limiter that runs downstream of the resource it protects
  does not protect it. Worked nginx and Traefik configurations —
  `limit_req`/`limit_conn` and the Traefik `rateLimit`/`inFlightReq`
  middlewares — are owned by
  [operations/reverse-proxy](../operations/reverse-proxy.md), which is the
  normative deployment guidance this decision points operators to.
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
- **A2** — `/metrics` and `/streams/*` are network-trusted: neither is
  authenticated, so the operator scopes them via network policy (the
  compose stack's Prometheus relies on unauthenticated `/metrics`,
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
  chains, which is what nginx `proxy_set_header X-Forwarded-For
  $proxy_add_x_forwarded_for` and Traefik's default both produce.

## Current deviations

None.
