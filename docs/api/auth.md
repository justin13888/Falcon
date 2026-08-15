# Authentication

**Owns:** `falcon-api/src/auth.rs`
**Related:** [api/http](http.md), [api/graphql](graphql.md), [configuration](../configuration.md), [server/wiring](../server/wiring.md), [core/observability](../core/observability.md), [operations/deployment](../operations/deployment.md), [operations/reverse-proxy](../operations/reverse-proxy.md)

## Purpose

Falcon authenticates every API request by validating an OIDC-issued bearer
JWT against the issuer's published JWKS. This document pins the verifier
trait, the JWKS caching behaviour, the claim contract, how browser clients
obtain a token (Authorization Code + PKCE, against the issuer — never
against Falcon), how rejected tokens are logged and counted, and the
precise — two-layer — semantics of the `dev-noauth` escape hatch.

## Design

### Falcon is a pure OIDC resource server

Falcon **verifies** tokens; it never issues them and never runs an OAuth
flow. There is no `/oidc/callback` **on the server**, no authorization-code
exchange in Rust, no session cookie, no user table, no password, no refresh
endpoint. Clients (web app, CLI, scripts) obtain a JWT from the OIDC
provider out-of-band — device flow, the browser PKCE flow below, a
service-account grant — and present it as `Authorization: Bearer <token>`
on every request (see D1). The only network interaction Falcon itself has
with the provider is discovery + JWKS fetch. This boundary holds even now
that Falcon ships a browser frontend: the frontend is a static asset bundle
that talks to the issuer directly from the user's browser, and the server
behind it still only ever *verifies* what arrives in a header (D5).

### Principal

`User { sub, email: Option, name: Option, roles: Vec<String> }`
(`falcon-api/src/auth.rs:28-34`). Roles are flat strings taken verbatim
from the token's `roles` claim (absent claim → empty vec,
`auth.rs:207`); the only role the schema ever checks is `"admin"`
(`has_role`, `auth.rs:46-48`; callers in
[api/graphql](graphql.md)). `User::dev_admin()` is the synthetic dev
principal: `sub = "dev"`, `email = dev@falcon.local`, roles `["admin"]`
(`auth.rs:37-44`).

### `TokenVerifier` trait

`async fn verify(&self, token: &str) -> Result<User, ApiError>` plus a
stable `name()` for logs, and a provided
`verify_classified(&self, token) -> Result<User, AuthRejection>` whose
rejection carries the pinned `reason` + `kid` for the failure telemetry
below (the default classifies any rejection as `bad_signature`, the
taxonomy's unmapped fallback; `OidcVerifier` overrides it with the real
per-check classification and implements `verify` through it)
(`falcon-api/src/auth.rs`). Two impls:

| Impl | `name()` | Behaviour |
|---|---|---|
| `OidcVerifier` | `"oidc"` | full JWT validation below |
| `NoAuthVerifier` | `"noauth"` | ignores the token, returns `dev_admin()` (`auth.rs:59-70`) |

The composition root selects one by `auth.enabled`
(`falcon-server/src/wiring.rs:236-244`).

### `OidcVerifier`

**Construction** (`from_config`, `falcon-api/src/auth.rs:124-150`):
requires `auth.issuer` and `auth.audience` — either missing is a startup
error (`auth.rs:128`, `auth.rs:135`; with the default config
`auth.enabled = true` and both unset, this is where a from-defaults start
dies — [configuration](../configuration.md) V4). The issuer is
trailing-slash-trimmed (`auth.rs:130`), then discovery is fetched from
`{issuer}/.well-known/openid-configuration` (`auth.rs:136`) and only
`jwks_uri` is retained (`auth.rs:118-121`).

**JWKS cache:** an `ArcSwap<CacheEntry>` of keys + fetch instant,
deliberately **seeded already-expired** (`fetched_at = now − ttl − 1s`,
`auth.rs:144-147`), so the first `verify` triggers the first JWKS fetch.
TTL is `auth.jwks_cache_ttl`, default `600s`
(`falcon-core/src/config.rs:384`). `ensure_jwks`
(`auth.rs:152-174`) refreshes when the entry is expired **or empty**;
concurrent refreshes are allowed to race (see D2) — the `refresh_lock`
mutex only serializes the final store, never held across an `.await`
(`auth.rs:166-172`).

**Verification** (`verify`, `auth.rs:179-209`), in order:

1. `decode_header`; malformed → `Unauthorized`.
2. `kid` is **required** (`auth.rs:183-185`); the algorithm is taken from
   the token header (`auth.rs:186`).
3. Key lookup by `kid` in the cached JWKS; unknown kid → `Unauthorized`
   (`auth.rs:188-191`). There is no on-miss refetch within a cache window.
4. JWK → `DecodingKey` (`jwk_to_decoding_key`, `auth.rs:228-248`):
   `kty = "RSA"` uses `n`/`e`, `kty = "EC"` uses `x`/`y`, anything else is
   rejected — symmetric (HMAC) tokens are unsupported by construction.
5. `jsonwebtoken::decode` with `aud = auth.audience`, `iss = issuer`, and
   `leeway = auth.clock_skew` in seconds (default `30s`,
   `falcon-core/src/config.rs:385`) (`auth.rs:194-200`).

Claims consumed: `sub` (required), `email`, `name`, `roles`
(`JwtClaims`, `auth.rs:215-226`). All HTTP to the provider uses a
dedicated 5-second-timeout reqwest client (`auth.rs:250-268`).

### `dev-noauth`: two distinct layers

The escape hatch is frequently misread; the precise semantics:

| Layer | Mechanism | Effect |
|---|---|---|
| **Runtime** | config `auth.enabled = false` | wiring installs `NoAuthVerifier` (`falcon-server/src/wiring.rs:236-244`) and sets `dev_noauth = true` (`wiring.rs:252`), which makes the HTTP layer inject `User::dev_admin()` into every request (`falcon-api/src/routes.rs:71-72`, `routes.rs:106-108`) |
| **Compile-time** | cargo feature `dev-noauth` (`falcon-api/Cargo.toml`, forwarded by `falcon-server/Cargo.toml`) | gates **only** the safety refusal: a binary built *without* the feature bails at startup when `auth.enabled = false` (`falcon-server/src/wiring.rs:245-251`) |

That is: the feature changes no runtime code path in `falcon-api`; all
no-auth behaviour derives from configuration. The refusal applies to any
build lacking the feature — dev or `--release` profile alike.

### WebSocket authentication

For `GET /graphql` subscriptions, the `Authorization` header is read
**before the upgrade** (`graphql_ws_handler`, owned by
[api/http](http.md)). Browsers cannot set headers on a WebSocket handshake,
so the token is additionally accepted in the `graphql-transport-ws`
`connection_init` payload (`{"payload": {"Authorization": "Bearer …"}}`),
verified via the same `TokenVerifier` during `on_connection_init`; the
header path remains for non-browser clients.

`resolve_ws_user` (`falcon-api/src/routes.rs`) pins the precedence, run
inside `on_connection_init`:

1. A valid `Authorization` **header** wins (non-browser clients).
2. A header that was present but failed verification **rejects** the
   handshake — no silent fallthrough to an anonymous connection.
3. Under `dev_noauth`, `User::dev_admin()` is injected.
4. Otherwise the `connection_init` payload's `Authorization: Bearer …` is
   verified; success authenticates, absence or a bad token **rejects** the
   handshake with a `connection_error`.

Rejection returns `Err` from `on_connection_init`, so the connection never
opens — replacing the earlier behaviour where an unauthenticated upgrade
proceeded and every operation failed `UNAUTHENTICATED`.

### Browser login: Authorization Code + PKCE

Pasting a bearer token by hand is workable for the ops UI and untenable for
a real web NVR frontend. Browser clients therefore log in with
**Authorization Code + PKCE** (RFC 7636) run **entirely in the browser
against the configured OIDC issuer**. Falcon's role does not change: it
issues nothing, stores nothing, and proxies nothing. The frontend is the
public OAuth client; Falcon is the resource server that verifies the
resulting access token exactly as it verifies a `curl`-supplied one (D5).

Flow, pinned:

1. The frontend fetches `{auth.issuer}/.well-known/openid-configuration`
   itself — the same discovery document Falcon reads, from the browser —
   and takes `authorization_endpoint`, `token_endpoint`, and
   `end_session_endpoint`. It does **not** ask Falcon for issuer metadata;
   `auth.issuer`, `auth.audience`, and the public client id are served to
   it as static frontend configuration.
2. It generates a 32-byte random `code_verifier`, derives
   `code_challenge = BASE64URL(SHA256(verifier))` with
   `code_challenge_method=S256` (plain is not supported), and a random
   `state` and `nonce`. `code_verifier` and `state` are held in
   `sessionStorage` for the redirect round-trip only.
3. It navigates the top-level window to the issuer's
   `authorization_endpoint` with `response_type=code`, the challenge, the
   `state`, `scope=openid profile email` plus whatever scope the issuer
   requires to mint the configured `auth.audience`, and
   `redirect_uri = {public_origin}/ui/auth/callback`.
4. **The redirect lands on a static frontend route, not a server handler.**
   `/ui/auth/callback` is served by the same static-asset router as the
   rest of the frontend ([server/ops-ui](../server/ops-ui.md)); it returns
   the app shell, and the authorization code is consumed by JavaScript. No
   Rust code parses the `code` parameter, and no route named `callback`
   exists in the axum router table ([api/http](http.md)) — the SPA fallback
   serves it.
5. The frontend POSTs the code + `code_verifier` to the issuer's
   `token_endpoint` **directly** (cross-origin; the issuer must allow the
   frontend's origin via CORS — an operator-side IdP configuration, see A5).
   No client secret is involved: PKCE replaces it, which is what makes a
   public browser client safe.
6. `state` is compared before the exchange; a mismatch aborts without
   exchanging.

**Token holding.** The access token lives in **JavaScript memory only** —
a module-scoped variable in the frontend's auth store, attached as
`Authorization: Bearer …` to GraphQL POSTs and to the
`connection_init` payload for subscriptions (see above). It is never
written to `localStorage` or `sessionStorage`, where any XSS gains
persistent exfiltration, and never to a cookie, which would create CSRF
exposure on a `POST /graphql` that currently has none. The cost is that a
page reload loses the token; the mitigation is refresh, below.

**Refresh.** Falcon has no refresh endpoint and never sees a refresh token.
Two supported shapes, chosen by how the operator configures the IdP:

- **Silent renewal via prompt=none** (default): before expiry — at
  `exp − 60s`, and on a reload with no in-memory token — the frontend runs
  the same authorization request in a hidden iframe with `prompt=none`.
  A live IdP session returns a fresh code to the callback route, exchanged
  as in step 5. `login_required` from the issuer means the session is gone
  and the user is sent through the full redirect.
- **Refresh token with rotation**, when the issuer will grant one to a
  public PKCE client: held in memory under the same rules as the access
  token, exchanged at the issuer's `token_endpoint`, and rotated on every
  use. A reused (rotated-out) refresh token is an issuer-side detection,
  not Falcon's.

Logout clears the in-memory token and navigates to the issuer's
`end_session_endpoint`. There is nothing server-side to invalidate — Falcon
holds no session — so a token remains valid at Falcon until its `exp`; the
window is bounded by the issuer's token lifetime, which is the operator's
knob (A6).

### Auth-failure logging and metrics

Product intent is "no unauthorized access, detailed logs, resistant to
DDoS". The third belongs to the proxy ([api/http](http.md) D6); the second
is this section. **Every rejected token** — from `POST /graphql`, from the
WebSocket handshake, from either verifier — emits exactly one structured
`WARN` log and increments one counter, through the single emission point
`record_auth_failure` (`falcon-api/src/auth.rs`): `verify_classified`
produces the classified rejection, and the HTTP/WS callers — which know the
client IP, transport, and route — feed it to the recorder. An absent
credential is not a rejected token and is neither logged nor counted.

The log record carries, as structured fields:

| Field | Value |
|---|---|
| `client_ip` | the resolved `ClientIp` ([api/http](http.md)) — the rightmost untrusted hop when behind a trusted proxy, else the peer address |
| `reason` | one of the pinned strings below |
| `kid` | the token header's `kid` when one was present — a key identifier, not a secret; it is what makes a rotation incident diagnosable |
| `transport` | `http` or `websocket` |
| `route` | the matched route template |

It carries, deliberately, **no token material**: not the raw token, not a
prefix or suffix of it, not the signature, not decoded claim values, not
`sub`. A rejected token is by definition unverified input; copying any of
it into the log turns the log into a credential store and an injection
sink. `kid` is the one header field exempted, and only because it is a
public key name.

Pinned `reason` values (also the values of the metric's `reason` label):

| `reason` | Rejection point |
|---|---|
| `malformed` | `decode_header` failed, or the header lacked the `Bearer ` prefix |
| `missing_kid` | no `kid` in the token header (`auth.rs:183-185`) |
| `unknown_kid` | `kid` not in the cached JWKS (`auth.rs:188-191`) |
| `unsupported_key` | JWK `kty` neither RSA nor EC (`jwk_to_decoding_key`) |
| `bad_signature` | signature verification failed |
| `expired` | `exp` in the past beyond `auth.clock_skew` |
| `bad_audience` | `aud` ≠ `auth.audience` |
| `bad_issuer` | `iss` ≠ the configured issuer |
| `missing_claim` | decode succeeded but a required claim (`sub`) is absent |
| `jwks_unavailable` | the JWKS could not be fetched or refreshed — an availability failure, not an attack |

`jsonwebtoken`'s error kinds map onto `expired` / `bad_audience` /
`bad_issuer` / `bad_signature`; anything unmapped falls back to
`bad_signature` rather than inventing a reason. The failure classification
is internal only — the client still receives the same opaque
`ApiError::Unauthorized`, since telling an attacker *which* check failed is
free reconnaissance.

Metric, following the
[core/observability](../core/observability.md) conventions
(`falcon_<component>_<what>_total`, counters end in `_total`, labels
low-cardinality):

| Metric | Type | Labels | Emitted from |
|---|---|---|---|
| `falcon_auth_failures_total` | counter | `reason` (the ten values above), `transport` ∈ {`http`, `websocket`} | `falcon-api/src/auth.rs` (every `Unauthorized` return) |

Twenty series at most, all bounded. `client_ip` is a **log field only,
never a label** — client addresses are unbounded cardinality
([core/observability](../core/observability.md) A3). This is what makes
repeated failures alertable: a rate on `falcon_auth_failures_total` split
by `reason` distinguishes a credential-stuffing burst (`bad_signature`,
`expired`) from a key rotation Falcon has not picked up (`unknown_kid`)
from an issuer outage (`jwks_unavailable`), and the matching WARN lines
supply the addresses to hand to the proxy's blocklist.

Successful verifications are not logged (one line per request at WARN would
drown the signal) and not counted separately — `falcon_http_requests_total`
already carries request volume.

## Decisions

- **D1 — Pure resource server; token acquisition is out-of-band.** Falcon
  ships no OAuth flow, no callback route, no cookie session. Rationale: a
  headless surveillance server has many client shapes (SPA, CLI, Home
  Assistant, curl); baking one redirect flow into the server couples it to
  a UI it doesn't ship, while bearer-JWT verification serves all of them.
  Rejected: authorization-code flow in-server (needs state/session
  storage; the `deploy/dex.yaml` example is configured for the device flow
  and never redirects into Falcon —
  [operations/deployment](../operations/deployment.md)).
- **D2 — Stampede-allowed JWKS refresh.** On cache expiry, concurrent
  requests may each fetch the JWKS; the last store wins atomically
  (`falcon-api/src/auth.rs:157-172`). A refresh happens at most once per
  TTL (600s) under normal operation, so the worst case is a handful of
  redundant HTTP GETs — not worth an async single-flight primitive or
  holding a lock across `.await`. Rejected: `tokio::sync::Mutex`
  single-flight (adds latency to every expiry-window request for a
  non-problem).
- **D3 — Flat `roles` string claim, single `"admin"` gate.** Authorization
  is a two-tier model (any authenticated user / admin) expressed as a
  plain string array claim the operator maps in their IdP. Rejected:
  scope-based or resource-level RBAC — no requirement at this product
  scale, easy to add behind `has_role` later.
- **D4 — Fail fast on issuer at startup, lazy on JWKS.** Discovery runs in
  `from_config` so a misconfigured issuer kills boot with a clear error;
  the JWKS is fetched on first use (seeded-expired cache) so boot doesn't
  depend on a second round-trip and key rotation needs no restart.
- **D5 — PKCE runs in the browser, not in the server; D1 is preserved, not
  reversed.** The web frontend gets a real login flow, and Falcon gains
  zero token-issuing machinery to do it: no `/oidc/callback` handler, no
  code exchange, no client secret in the server's config, no session store,
  no user or credential table. The redirect target is a *static frontend
  route*, so the authorization code is handled by JavaScript that the
  server merely serves. This is the whole point of PKCE for public clients
  — it removes the reason a browser app ever needed a server-side
  confidential client. Rejected: a backend-for-frontend that exchanges the
  code and issues its own session cookie (turns Falcon into a token issuer
  with a session store to secure, invalidate, and scale, and grows exactly
  the user-facing auth surface D1 exists to refuse); and keeping
  paste-the-token as the only browser path (not viable for a product
  frontend).
- **D6 — Access token in memory only.** No `localStorage`, no
  `sessionStorage`, no cookie. `localStorage` makes any XSS a persistent
  credential theft; a cookie would introduce CSRF on `POST /graphql`, which
  today needs no CSRF defense precisely because authentication is a header
  a cross-site form cannot set. The accepted cost is that a reload requires
  a silent renewal round-trip. Rejected: `localStorage` (convenience for a
  materially worse XSS blast radius).
- **D7 — Auth failures are logged and counted; token material never is.**
  Detailed rejection telemetry is a stated product requirement, and the
  `reason` taxonomy is what makes it actionable rather than a wall of
  "401". The taxonomy is internal: clients keep receiving an opaque
  `Unauthorized`, because a discriminating error message is a probing
  oracle. Nothing derived from an unverified token beyond `kid` reaches the
  log. Rejected: logging a token prefix "for correlation" (a prefix of a
  JWT is its header — low value — and the habit leaks into logging more),
  and returning distinct 401 reasons to the client.

## Assumptions

- **A1** — The OIDC provider is reachable at startup (discovery) and
  intermittently thereafter (JWKS refresh ≤ once per TTL); a provider
  outage shorter than the cache TTL does not interrupt verification.
- **A2** — Tokens are asymmetrically signed (RSA or EC) and carry `kid`;
  providers that omit `kid` or use HMAC are out of scope.
- **A3** — Client/server clock disagreement stays within
  `auth.clock_skew` (default 30s).
- **A4** — Role assignment happens in the IdP; Falcon stores no user or
  role records of its own.
- **A5** — The operator registers the frontend with the IdP as a **public**
  client with PKCE required, `{public_origin}/ui/auth/callback` as an
  allowed redirect URI, and the frontend's origin allowed for CORS on the
  token endpoint. Falcon cannot verify any of this and fails only at login
  time if it is wrong.
- **A6** — Access-token lifetime is the operator's knob at the IdP. Falcon
  holds no session and cannot revoke; a stolen token is valid until `exp`,
  so short lifetimes plus silent renewal are the intended configuration.
- **A7** — A client IP is available to the auth layer via the `ClientIp`
  request extension ([api/http](http.md)); without a configured
  `server.trusted_proxies` the logged address is the proxy's, which is
  correct-but-useless rather than wrong.

## Current deviations

- **V3 — No PKCE login; the browser path is paste-the-token.** The ops UI
  has operators paste a bearer token by hand (issue #4); the flow, the
  `/ui/auth/callback` static route, the in-memory token store, and silent
  renewal are all target design. No server-side work is implied beyond
  serving the callback route from the SPA fallback.
