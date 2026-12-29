---
title: "Accounts and access"
status: draft
---

Falcon keeps its own accounts. Signing in through OIDC is optional, and can be
the only way in.

## Roles

| Role | May |
| --- | --- |
| `viewer` | see granted cameras, their footage and events; keep their own alert rules |
| `operator` | also acknowledge, bookmark, hold footage, arm, and talk through cameras |
| `admin` | everything, on every camera |

A viewer or operator sees no camera until an admin grants it: one by one, by
[camera group](../reference/http.md), or all of them. A camera they were not
granted looks as if it did not exist.

## The first admin

`falcon admin create <name>` on the server, or the one-time setup token the
server logs while there is no account. Of several servers sharing a database,
any one's token works on all. When nobody can sign in any more, the same command
makes another admin.

With [OIDC](#oidc), somebody who signs in with the role `admin` is one too. Any
first account closes setup: if it is no admin, use the command.

## Sign-in

- Sessions last 30 days (`auth.session_ttl`), however much they are used, and
  24 hours (`auth.oidc_session_ttl`) when signed in through OIDC.
- Five failures in 15 minutes lock a user name or an address out until the
  window has passed (`auth.login_max_failures`, `auth.login_window`).
- Disabling an account or changing its password ends its sessions.

**API tokens** (Account page, or `POST /api/me/tokens`) are for scripts. Each
has its own scopes, never more than its owner's role allows.

## OIDC

The server is a confidential client of your provider: it signs people in and
gives them its own session.

```toml
[auth]
issuer = "https://auth.example.com/realms/falcon"
client_id = "falcon"
client_key = { source = "file", path = "/secrets/oidc-key" }
roles_claim = "groups"
```

1. Make a key with `openssl genpkey -algorithm ed25519`. Only Falcon needs to
   read it, and [several servers](../concepts/high-availability.md) share one.
2. Start Falcon. It logs the public key and the redirect URI,
   `<public origin>/api/auth/oidc/callback`. Register both at your provider for
   the client `falcon`.
3. Put `viewer`, `operator` or `admin` in the claim `roles_claim` names of the
   ID token.

With a key Falcon follows FAPI 2.0: the provider has to support pushed
authorization requests, `private_key_jwt` and DPoP, with EdDSA. If yours does
not, set `client_secret` in place of `client_key`:

```toml
client_secret = { source = "env", var = "OIDC_CLIENT_SECRET" }
```

The first sign-in creates an account, which sees no camera until granted one.
The claim sets the role at every sign-in, and can take it from the last admin.
A claim that names none of the three leaves the role as it was, so to take
`admin` away, put `viewer` there.

- **Removing somebody** at the provider ends their access when their session
  does, within `auth.oidc_session_ttl`. Disable their account to end it now, and
  with it their API tokens.
- **Signing out** ends Falcon's session, not the provider's.
- **While the provider is down** Falcon starts and records, and sessions go on.
  Only new sign-ins fail, until it is back.
- **A private CA** that signed the provider's certificate goes in the PEM file
  that the environment variable `SSL_CERT_FILE` names. It takes the place of the
  system's, so add those Falcon still needs.
- **Command line**: sign in to the web app, make an API token on the Account
  page, and give it to `falcon` with `--server URL --token-env VAR`.

### Without local accounts

`auth.local_accounts = false` leaves the provider as the only way in. Passwords
and first-run setup are off, and sessions and API tokens of local accounts stop
working. First sign in through the provider as an admin.

If the provider is lost, set it to `true`, restart, and make an admin with
`falcon admin create`.

## Audit

Sign-ins, talk-back, and changes to accounts, cameras, faces, settings and
arming are in the audit log (System page, or `GET /api/audit-log`). Rejected
credentials are logged with their reason and counted in
`falcon_auth_failures_total`.
