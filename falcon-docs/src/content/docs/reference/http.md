---
title: "HTTP API"
status: draft
---

What holds for every operation. The operations themselves are in the
[API reference](/reference/api/), generated from `falcon-api/openapi.json`
(OpenAPI 3.2). `falcon-client` is the Rust client generated from it.

## Authentication

| Credential | Send |
| --- | --- |
| [API token](../operations/accounts.md#sign-in), session or OIDC token | `Authorization: Bearer …` |
| Session cookie, in browsers | the cookie, and `X-Falcon-CSRF` on anything but reads |
| Stream token, for `/streams/` | in the URL the API gives you |

`POST /api/auth/login` answers a session. A browser gets one through OIDC at
`GET /api/auth/oidc/login`. Each operation needs one of the scopes
`view`, `operate` and `admin`; a camera you may not see is a 404.

## Errors

Errors are `application/problem+json` (RFC 9457). Act on the status and `type`;
`detail` is written for people.

| Status | |
| --- | --- |
| 401, 403 | not signed in; not allowed |
| 409 | somebody else changed it first: read it again. Or the name is in use: choose another |
| 413 | the body is over 1 MiB (16 MiB for face photos) |
| 422 | understood, but not possible |
| 429 | too many failed sign-ins |

## Lists

`limit` defaults to 50 and is capped at 500. Go on with `offset`, or, in
`GET /api/review/search`, with the `cursor` of the answer.

Times are RFC 3339 in UTC, and durations are in seconds.

## Events

`GET /api/events/stream` sends what happens on your cameras as Server-Sent
Events.

- Reconnect with `Last-Event-ID` to get what you missed, up to 24 hours back.
- A comment every 15 s keeps the connection open.

## Outside the description

| Path | |
| --- | --- |
| `/streams/{camera}/…` | HLS playlists and segments; get their URLs from the API |
| `/ui` | the web app |
| `/livez`, `/readyz`, `/startupz` | [probes](../operations/monitoring.md#probes) |
| `/metrics` | [metrics](metrics.md), on the ops port only |

`GET /version` needs no credentials: it says which source code runs, as the
AGPL requires.
