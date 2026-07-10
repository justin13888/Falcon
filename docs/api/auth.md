# Authentication

**Owns:** `falcon-api/src/auth.rs`
**Related:** [api/http](http.md), [api/graphql](graphql.md), [configuration](../configuration.md), [server/wiring](../server/wiring.md), [operations/deployment](../operations/deployment.md)

## Purpose

Falcon authenticates every API request by validating an OIDC-issued bearer
JWT against the issuer's published JWKS. This document pins the verifier
trait, the JWKS caching behaviour, the claim contract, and the precise —
two-layer — semantics of the `dev-noauth` escape hatch.

## Design

### Falcon is a pure OIDC resource server

Falcon **verifies** tokens; it never issues them and never runs an OAuth
flow. There is no `/oidc/callback`, no authorization-code exchange, no
session cookie. Clients (web app, CLI, scripts) obtain a JWT from the OIDC
provider out-of-band — device flow, an SPA's own redirect flow, a
service-account grant — and present it as `Authorization: Bearer <token>`
on every request (see D1). The only startup-time network interaction with
the provider is discovery + JWKS fetch.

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
stable `name()` for logs (`falcon-api/src/auth.rs:51-56`). Two impls:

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
build lacking the feature — dev or `--release` profile alike (see V2 for
the stale doc comment claiming otherwise).

### WebSocket authentication

For `GET /graphql` subscriptions, the `Authorization` header is read
**before the upgrade** (`falcon-api/src/routes.rs:90-115`, owned by
[api/http](http.md)). Browsers cannot set headers on a WebSocket handshake,
so the target design additionally accepts the token in the
`graphql-transport-ws` `connection_init` payload
(`{"payload": {"Authorization": "Bearer …"}}`), verified via the same
`TokenVerifier` during `on_connection_init`; the header path remains for
non-browser clients. See V1.

## Decisions

- **D1 — Pure resource server; token acquisition is out-of-band.** Falcon
  ships no OAuth flow, no callback route, no cookie session. Rationale: a
  headless surveillance server has many client shapes (SPA, CLI, Home
  Assistant, curl); baking one redirect flow into the server couples it to
  a UI it doesn't ship, while bearer-JWT verification serves all of them.
  Rejected: authorization-code flow in-server (needs state/session
  storage, and the `deploy/dex.yaml` redirect pointing at Falcon is
  exactly the confusion this decision forbids —
  [operations/deployment](../operations/deployment.md) V2).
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

## Current deviations

- **V1** — WebSocket auth is header-only: the token is read pre-upgrade
  from `Authorization` (`falcon-api/src/routes.rs:96`, `routes.rs:117-135`)
  and there is no `connection_init` payload path, so browser clients
  cannot authenticate subscriptions at all. Additionally, a failed header
  verification does not reject the upgrade — the connection proceeds with
  no user and every operation fails `UNAUTHENTICATED`
  (`routes.rs:102-109`). Target: accept the token via `connection_init`
  as designed above.
- **V2** — The module doc comment misstates the escape hatch: it claims
  the `dev-noauth` *feature* skips verification and that the refusal is
  `--release`-specific (`falcon-api/src/auth.rs:8-12`). In truth the
  runtime switch is `auth.enabled = false` and the refusal triggers in any
  featureless build (`falcon-server/src/wiring.rs:245-251`). Target:
  correct the comment to the two-layer table above.
