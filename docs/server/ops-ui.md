# Ops UI

**Owns:** `falcon-server/src/ui.rs`, `falcon-server/ui/index.html`, `falcon-server/ui/app.js`, `falcon-server/ui/style.css`, `falcon-server/ui/hls.min.js`
**Related:** [../architecture.md](../architecture.md) (D8 — client-surface scope), [../api/http.md](../api/http.md) (route gating D3, auth flow), [../api/auth.md](../api/auth.md) (resource-server model), [../stream/hls.md](../stream/hls.md) (the streams it plays), [wiring.md](wiring.md) (mount), [../configuration.md](../configuration.md) (`server.enable_ui`)

## Purpose

The minimal first-party client ([../architecture.md](../architecture.md)
D8): one page for the operator to confirm the system is alive — camera
health and live playback, readiness checks, and the detection feed —
during setup and troubleshooting. It is deliberately **not** an NVR
frontend: no playback timeline, no face management, no configuration
editing; those belong to Home Assistant and GraphQL clients.

## Design

### Serving

`ui_router()` (`falcon-server/src/ui.rs`) serves four compiled-in assets
(`include_str!`/`include_bytes!`, no build step, no runtime file reads):

| Route | Content-Type | Cache-Control |
|---|---|---|
| `GET /ui` | `text/html; charset=utf-8` | — |
| `GET /ui/app.js` | `text/javascript` | — |
| `GET /ui/style.css` | `text/css` | — |
| `GET /ui/hls.min.js` | `text/javascript` | `max-age=86400` |

The router is merged by the composition root only when `server.enable_ui`
(default `true`); disabled means the routes are not mounted at all — 404,
not 403 ([../api/http.md](../api/http.md) D3).

### Vendored player (pinned)

`falcon-server/ui/hls.min.js` is **hls.js 1.6.16**, the official minified
build from `https://cdn.jsdelivr.net/npm/hls.js@1.6.16/dist/hls.min.js`
(Apache-2.0), SHA-256
`442f599c34f103c3355b375a23bdff560592d7117d09a8c847242ea3de2d40e0`.
Upgrading it means replacing the file and updating this pin in the same
PR. Safari plays the streams natively
(`canPlayType("application/vnd.apple.mpegurl")`); every other browser goes
through hls.js.

### Page behavior (`app.js`)

- **Readiness panel**: polls `/health/ready` every 5 s and renders one
  chip per check (`database`, `storage`, `disk`), failure detail in the
  tooltip.
- **Camera grid**: GraphQL `{ cameras { id name state stateDetail } }`;
  one muted, autoplaying `<video>` per camera on
  `/streams/{id}/master.m3u8` (relative URLs — same origin through any
  reverse proxy).
- **Detection feed**: seeds with `{ detectionEvents(limit: 20) { … } }`,
  then a `graphql-transport-ws` subscription (`connection_init` → `ack` →
  `subscribe`), newest first, capped at 50 rows. On socket loss it
  reconnects with exponential backoff (1 s → 30 s cap); gaps are
  recoverable because events are DB rows first
  ([../api/graphql.md](../api/graphql.md) A2).

### Auth (v1)

Falcon stays a pure resource server ([../api/auth.md](../api/auth.md)):
the UI implements **no OIDC flow**. Under `dev-noauth` everything works
with no credentials. Under real auth, the operator pastes a bearer token
(obtained out-of-band) into the header field; it is kept in
`sessionStorage` only and rides the `Authorization` header on
`POST /graphql` and the `connection_init` payload on the subscription
socket — the browser WS path [../api/http.md](../api/http.md) already
defines. A 401 opens the token field. `/health/ready` and `/streams/*`
need no token by design (api/http.md A2). In-browser PKCE login is
tracked as [#4](https://github.com/justin13888/Falcon/issues/4).

## Decisions

- **D1 — Framework-free with one vendored, pinned asset.** ~300 lines of
  vanilla JS need no framework, bundler, or node toolchain in the build
  ([../philosophy.md](../philosophy.md) T2); the one genuinely hard
  dependency (MSE HLS playback) is vendored rather than CDN-loaded because
  surveillance servers are routinely LAN-only or air-gapped. Rejected: an
  SPA framework (a second toolchain for a diagnostics page) and CDN
  script tags (break offline; supply-chain surface).
- **D2 — Paste-token auth in v1.** An in-browser OIDC PKCE flow needs a
  registered client id, issuer CORS, and refresh handling — real scope
  that must not gate the diagnostics page ([#4](https://github.com/justin13888/Falcon/issues/4)).
  `sessionStorage` (not `localStorage`): the token dies with the tab.
- **D3 — In falcon-server, not a new crate.** Four static assets and one
  route module do not justify a workspace member; the UI has no logic
  worth testing in isolation from the server that mounts it.

## Assumptions

- **A1** — The operator's browser reaches the same origin that serves
  GraphQL and HLS (directly or via the reverse proxy,
  [../operations/reverse-proxy.md](../operations/reverse-proxy.md)); the
  page never needs CORS.
- **A2** — Live playback latency is plain-HLS latency
  ([../stream/hls.md](../stream/hls.md) D1) until LL-HLS lands; the page
  needs no change for it (hls.js negotiates LL-HLS from the playlist).

## Current deviations

None.
