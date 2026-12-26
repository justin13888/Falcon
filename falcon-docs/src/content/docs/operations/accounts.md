---
title: "Accounts and access"
status: draft
---

Falcon keeps its own accounts. Signing in through OIDC is optional.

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

## Sign-in

- Sessions last 30 days (`auth.session_ttl`), however much they are used.
- Five failures in 15 minutes lock a user name or an address out until the
  window has passed (`auth.login_max_failures`, `auth.login_window`).
- Disabling an account or changing its password ends its sessions.

**API tokens** (Account page, or `POST /api/me/tokens`) are for scripts. Each
has its own scopes, never more than its owner's role allows.

## OIDC

```toml
[auth]
issuer = "https://auth.example.com/realms/falcon"
audience = "falcon"
```

1. At your provider, register `falcon-web` (`auth.browser_client_id`) as a
   public client with PKCE.
2. Allow the redirect URI `<public origin>/ui/auth/callback`, and the web app's
   origin.
3. Put `viewer`, `operator` or `admin` in the token claim `roles`
   (`auth.roles_claim`).

The first sign-in creates an account, which sees no camera until granted one.
The claim sets the role at every sign-in, and can take it from the last admin.
The server does not start while the issuer cannot be reached.

## Audit

Sign-ins, talk-back, and changes to accounts, cameras, faces, settings and
arming are in the audit log (System page, or `GET /api/audit-log`). Rejected
credentials are logged with their reason and counted in
`falcon_auth_failures_total`.
