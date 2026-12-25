---
title: "Authentication"
status: draft
---

**Owns:** `falcon-api/src/auth.rs`, `falcon-api/src/auth/`, `falcon-api/src/security.rs`, `falcon-api/src/stream_guard.rs`
**Decisions:** adr/0005 (local accounts, optional OIDC, scoped tokens, per-camera RBAC), adr/0039 (how they are carried, stored and checked)
**Related:** [api/http](http.md), [configuration](../configuration.md), [core/observability](../core/observability.md), [db/schema](../db/schema.md)

## Credentials

Every request under `/api` carries one of (`/streams` takes a
[stream token](#stream-tokens) instead):

| Credential | Carrier | Issued by |
|---|---|---|
| Session | `falcon_session` cookie, or `Authorization: Bearer falcon_s_…` | `POST /api/auth/login` |
| API token | `Authorization: Bearer falcon_t_…` | `POST /api/me/tokens` |
| OIDC access token | `Authorization: Bearer <JWT>` | the issuer at `auth.issuer`, when OIDC is configured |

The OpenAPI document names two schemes, `BearerAuth` and
`SessionCookie`; every guarded operation accepts either. Open
operations: `GET /version`, `POST /api/auth/login`, `GET` and
`POST /api/setup`.

A Falcon secret is its prefix plus 32 random bytes in hex. Only the
SHA-256 is stored, so a database leak yields no credential. Passwords are
argon2id (crate defaults), 8 to 1024 bytes.

## Sign-in

```
POST /api/auth/login {"username", "password", "transport": "cookie" | "bearer"}
```

- `cookie` (default): sets `falcon_session`, HttpOnly, SameSite=Strict,
  Path=/, Secure unless `server.public_origin` is `http:`. Body has no
  token.
- `bearer`: the body's `token` is the session secret.
- Any failure (unknown user, wrong password, disabled account) is the same
  401 after the same argon2 work.
- Failures count per username and per client address. Past
  `auth.login_max_failures` within `auth.login_window` the answer is 429
  with `Retry-After`, even for the right password. An attempt counts as
  a failure from the moment it is admitted until it succeeds, so guesses
  sent together cannot outnumber the limit. The limiter is in memory,
  per process.
- `POST /api/auth/logout` ends the presenting session and clears the
  cookie.

Sessions live `auth.session_ttl` (default 30 days). Expired rows are
pruned at each sign-in.

**CSRF.** A cookie-authenticated request with any method but GET, HEAD or
OPTIONS must carry `X-Falcon-CSRF` (any value). Without it: 403, reason
`missing_csrf`. Bearer requests need nothing.

## First run

With no account, the server logs a one-time setup token at WARN on
startup. `POST /api/setup {"setup_token", "username", "password"}` creates
the first admin; afterwards the endpoint answers 409 and
`GET /api/setup` reports `{"required": false}`. Wrong tokens count against
the client address only, so one client cannot lock setup for another;
with no known address they share one count.

`falcon admin create <username> [--role admin|operator|viewer]
[--password-env VAR] [--all-cameras]` creates an account directly in the
database (migrating first). Without `--password-env` the password is
asked for with echo off on a terminal, or is the first line of stdin. The
container image has no `stty` to turn echo off, so pipe it there.

## Roles and grants

| Role | Permissions (scopes) |
|---|---|
| viewer | `view`: cameras, footage, events, review items and their own reviewed marks, health |
| operator | `view`, `operate`: acknowledge, bookmark, mark, hold footage, [talk through cameras](http.md#talk-back-adr0082) |
| admin | `view`, `operate`, `admin`: cameras, faces, accounts, discovery, audit log |

- Each operation declares the permission it needs; lacking it is 403.
- An admin, or an account with `all_cameras`, sees every camera. Others
  see only their grants (`PUT /api/users/{id}/cameras`) and the members
  of the camera groups they are granted
  (`PUT /api/users/{id}/camera-groups`, adr/0049).
- A group grant is never copied into camera grants: it resolves to the
  group's members at each check, so editing the group under
  `/api/camera-groups` grants or withdraws cameras at once.
- Grants are read per request. An ungranted camera's resources are 404;
  lists and the event stream are filtered. Listing face matches by
  `identity_id` needs every camera (403 otherwise).
- A stream token is issued with `view` and a grant on its camera.

## Stream tokens

Every request under `/streams/{camera_id}` needs `?token=` and nothing else
admits there: native players send neither cookies nor headers (adr/0068).

- A token is `{expiry}.{mac}`: an HMAC-SHA256 over the expiry and the camera,
  valid 10 minutes for that camera's live view and recorded footage. No
  token, or a bad or expired one, is 401.
- `GET /api/cameras/{camera_id}/live` and the timeline's VOD URL carry one;
  `POST /api/cameras/{camera_id}/stream-token` renews it. Playlists repeat
  their request's token on every URI, so a player only has to put a newer
  one on its requests before the old one expires.
- Tokens are not stored and cannot be revoked. A caller who loses access can
  keep watching until its token expires.
- The key is derived from the master key, so replicas agree and restarts keep
  players going. Without a master key it is random per process.
- Falcon logs request paths without their query.

## API tokens

`POST /api/me/tokens {"name", "scopes": [...], "expires_at"?}` returns the
secret once. Scopes must be held by the caller's role; on every request a
token's permissions are its scopes intersected with the owner's current
role. Minting a token or changing a password needs a session: API and
OIDC tokens get 403.

## Accounts

Admins manage accounts under `/api/users`. The last active admin cannot be
demoted, disabled or deleted (409), even by two admins removing each
other at once: the check and the write are one step. Disabling an account or setting its
password ends its sessions; `DELETE /api/users/{id}/sessions` does so
explicitly. A caller manages its own sessions and tokens under `/api/me`.

## OIDC

Enabled when `auth.issuer` and `auth.audience` are both set (setting one
alone fails config load). `OidcVerifier` discovers the issuer at startup,
caches the JWKS for `auth.jwks_cache_ttl` (refresh races are allowed), and
validates RS*/ES* tokens with `kid`, `aud`, `iss` and `exp` (leeway
`auth.clock_skew`).

A first sign-in provisions an account keyed by (issuer, `sub`), named from
`preferred_username`, `email` or `sub`; a name a local account holds gets a
`-xxxxxxxx` suffix. The role follows the highest role named in the claim
`auth.roles_claim` (default `roles`) whenever it names one; otherwise it
stays as stored (viewer at first). The claim wins over the last-admin
rule: it can demote the only active admin, and `falcon admin create`
restores one. Provisioned accounts have no camera
until granted one.

The ops UI still signs in through browser PKCE against the issuer and
sends the access token as a bearer.

## Audit

Written to the audit log, actor `user:<id>` (or `anonymous` for a failed
sign-in with no such account): `auth.login`, `auth.login_failed` (with
the attempted username), `auth.logout`, `setup.complete`, `setup.failed`,
`user.create`, `user.update`, `user.delete`, `user.grants`,
`user.group_grants`, `camera_group.create`, `camera_group.update`,
`camera_group.delete`,
`user.sessions_revoke`, `session.delete`, `token.create`, `token.delete`,
`password.change`. No entry carries a password or a secret.

## Failure telemetry

Every rejected credential emits one WARN `rejected credential` and
increments `falcon_auth_failures_total{reason, transport}`. An absent
credential is neither. Fields: `client_ip`, `reason`, `kid` (JWT header
only), `transport` (`http` for a bearer, `cookie`,
`stream_token`), `route`. No token
material is logged.

| `reason` | Cause |
|---|---|
| `malformed` | unparseable JWT header, a cookie that is not a session secret, or a stream token of the wrong form |
| `missing_kid`, `unknown_kid`, `unsupported_key` | JWT key selection |
| `bad_signature`, `bad_audience`, `bad_issuer`, `missing_claim` | JWT validation |
| `expired` | JWT `exp`, or an expired session, API token or stream token |
| `jwks_unavailable` | the issuer's JWKS could not be fetched |
| `unknown_token` | no session or API token has this digest, or a non-Falcon token with OIDC off |
| `disabled_account` | the credential's account is disabled |
| `missing_csrf` | cookie on an unsafe method without `X-Falcon-CSRF` |

Clients get an opaque 401 (403 for `missing_csrf`); a store outage while
authenticating is 503.

## `dev-noauth`

`auth.enabled = false` makes every presented credential the synthetic
admin `dev`, and suppresses the setup token. A binary built without the
`dev-noauth` feature refuses to start with it.
