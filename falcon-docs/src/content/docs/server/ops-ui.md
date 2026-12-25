---
title: "Web app"
status: draft
---

**Owns:** `falcon-server/src/ui.rs`, `falcon-server/ui/**`, `deploy/e2e/**`
**Related:** [../api/http.md](../api/http.md), [../api/auth.md](../api/auth.md), [../stream/hls.md](../stream/hls.md), [alerts.md](alerts.md), [../configuration.md](../configuration.md) (`server.enable_ui`)

## Purpose

Falcon's own client: live view, review, search, playback, export, alerts and
administration, in a browser or installed as an app. It uses only the public
REST API, the event stream and the HLS routes, so another client can do all
it does. There are no native apps.

## Design

### Serving

`router()` (`falcon-server/src/ui.rs`) serves the app under `/ui` when
`server.enable_ui` is on (the default); off, the routes do not exist.

| Path | Answer | `Cache-Control` |
|---|---|---|
| `/ui/assets/*` | hashed files of the build | one year, `immutable` |
| `hls.min.js` | the file | one day |
| `sw.js`, `manifest.webmanifest`, `icons/*` | the file | `no-cache` |
| anything else under `/ui` | the app shell, `200` | `no-cache` |

- The shell for unknown paths is what lets every page, and
  `/ui/auth/callback`, be loaded directly. Routing is
  `src/lib/router.ts`; an unknown page shows Live.
- The shell carries its settings in `<meta name="falcon-config">`:
  `authEnabled`, `issuer`, `audience`, `clientId` and the build's version,
  revision and source. None of it is secret.
- `sw.js` is sent with `Service-Worker-Allowed: /ui`, as the app opens at
  `/ui`, above the worker's own directory.

**Content security policy** (`content_security_policy()`): everything from
`'self'`, with no inline style or script and no other host, and these
additions:

| Directive | Addition | For |
|---|---|---|
| `worker-src`, `media-src` | `blob:` | hls.js |
| `img-src` | `blob:`, `data:` | stills and snapshots, which are fetched with the caller's credentials |
| `connect-src`, `frame-src` | the issuer's origin, when one is set | OIDC sign-in and silent renewal |

No component uses `{@html}` or a `style` attribute.

### Build and embedding

| | |
|---|---|
| Tools | Vite, Svelte 5, TypeScript (`strict`), npm with exact versions, Node 22 |
| Output | `falcon-server/ui/dist`, not committed ([ADR 0022](/developer/decisions/0022-web-ui-build/)) |
| Embedding | the `embed-ui` feature of `falcon-server`, off by default |

- With `embed-ui`, the build is compiled into the binary. A missing build is
  a compile error: run `mise run ui:build` first.
- Without it, `/ui` serves a stub that says how to get the app and offers
  the source. Rust work needs no Node.
- The image builds the app in a stage of its own, and the release binaries
  include it.

From source:

```bash
mise run ui:build
cargo run --release --features falcon-server/embed-ui
```

For work on the app, `npm run dev` in `falcon-server/ui` serves it with
reloading.

### Vendored third-party assets (pinned)

`falcon-server/ui/vendor/hls.min.js` is **hls.js 1.6.16** (Apache-2.0), the
official minified build from
`https://cdn.jsdelivr.net/npm/hls.js@1.6.16/dist/hls.min.js`, SHA-256
`442f599c34f103c3355b375a23bdff560592d7117d09a8c847242ea3de2d40e0`.
The build copies it unchanged, and it is loaded as a classic script
(`window.Hls`). Nothing comes from a CDN at run time, as cameras are often on
a network without internet. An upgrade changes the file and this pin
together. Safari plays HLS by itself.

### Talking to the server

| Module | |
|---|---|
| `src/lib/api.ts` | the `openapi-fetch` client, typed by `src/api/schema.ts`, which `mise run ui:gen-api` generates from `falcon-api/openapi.json`; the credential and `X-Falcon-CSRF` on each request; a refusal's `detail` as the message shown |
| `src/lib/events.ts` | the page's one connection to `GET /api/events/stream`: listeners by event kind, reconnection after 1 s doubling to 30 s, at once when the page is shown again, resuming from the last event seen |
| `src/lib/live.ts` | the player: stream URLs, a new stream token at half the life of the old, and a restart where the player stopped |

What a caller may not do is not offered, by the `permissions` of
`GET /api/me`. The server refuses it all the same.

The stream's review items carry no marks, neither the household's nor the
caller's. One that is listed keeps the marks it has; one that is not is looked
up under the queue's filter before it is shown, as it may have been reviewed.

### Screens

| Path under `/ui` | Screen | Needs |
|---|---|---|
| `/` | Live: every camera's substream, by group; the chosen one larger on its main stream; the latest events | `view` |
| `/review` | review queue by severity and day: reviewed, bookmark, false positive | `view`; `operate` to mark items other than reviewed |
| `/search` | search of review items by object, zone, camera, person, time, certainty and mark | `view` |
| `/playback/{id}?at=<instant>` | timeline with scrubbing, and export of a part | `view` |
| `/exports` | export jobs and downloads | `view` |
| `/cameras`, `/cameras/{id}` | cameras and groups; one camera live with its health | `view` |
| `/cameras/new` | camera wizard | `admin` |
| `/cameras/{id}/settings` | connection, analysis, recording, removal | `admin` |
| `/cameras/{id}/zones` | zones and masks | `admin` |
| `/alerts` | arming, rules, channels | `view`; `operate` to arm; `admin` for webhooks |
| `/notifications` | notification centre | `view` |
| `/faces` | known people, unknown faces, matches | `view`; `admin` to change |
| `/users` | accounts, roles, cameras granted | `admin` |
| `/system` | readiness, camera health, storage, audit log | `view`; `admin` for storage and the log |
| `/settings` | detection, face, plates, search, descriptions, audio and ingest settings | `admin` |
| `/account` | password, sessions, API tokens | signed in |

### Playback timeline

- A window of at most 6 hours, the server's own limit on a VOD playlist.
- Footage is drawn as bars with holes between; a hole means no footage, not
  a fault. Above the bars is how much moved and what was seen; below are
  thumbnails of events. Pointing at a moment shows its preview frame.
- Click or arrow keys seek; dragging, or "Start here" and "End here",
  selects a part to export as MP4 or as a timelapse. A seek into a hole says
  so and plays the nearest footage.
- The media timeline has no holes, so instants are mapped to it by adding
  up segment lengths (`src/lib/timeline.ts`).
- Links name an instant, not a segment, so they stay good after the segment
  is evicted.

### Camera wizard

1. Find it: `POST /api/discovery` lists ONVIF devices, and one fills in the
   form.
2. Connect to it: addresses and credentials. Those in an RTSP URL are taken
   out of it.
3. Check it: `POST /api/camera-checks` runs the camera doctor
   ([ADR 0078](/developer/decisions/0078-check-a-camera-before-it-is-added/)),
   and the report says what each finding means. A camera that fails can
   still be added. Changing the form asks for a new check.

### Zones and masks

An SVG editor over the live picture, in the API's normalized coordinates.
Click to place points and the first point to close; drag a point, or move
it with the arrow keys. `src/lib/zones.ts` repeats the server's rules so a
mistake shows before saving.

### Notifications

Alerts are shown as they are raised, over the event stream, and counted
until the centre is opened; what was seen is kept per account in the
browser's storage. With the app closed they arrive by the alert channels
only ([alerts.md](alerts.md)).

### Installing

[ADR 0079](/developer/decisions/0079-make-the-web-app-an-installable-pwa/).
A browser offers to install the app over HTTPS or on `localhost`. The
service worker (`pwa/sw.js`) keeps the app's own files so that it opens
without the server, and says that it cannot reach it. It keeps nothing of
the cameras. `npm run icons` draws the icons from `pwa/icon.svg`.

### Source offer (AGPL-3.0 section 13)

The footer names the licence, the running version and revision, and links
the source, on every page and before sign-in; the stub does too. It is a
licence obligation:

- it names the running build, and says so when the revision is unknown;
- it never depends on being signed in. `GET /version` answers the same.

### Auth: local accounts, optional OIDC

At start `src/lib/auth.ts` asks, in order:

1. `GET /api/setup`: with no account yet, every page shows first-run setup,
   which takes the one-time token from the server's log.
2. `GET /api/me`: a valid `falcon_session` cookie resumes the session.
3. With OIDC set up, one silent renewal.

Otherwise every page shows the login form, in place of the page, so the
address opened is where the user lands. The cookie is HttpOnly and
SameSite=Strict, and every request that changes something carries
`X-Falcon-CSRF`. A 401 later returns to the form.

With `auth.issuer` and `auth.browser_client_id` set, the form also offers
OIDC: Authorization Code with PKCE in the browser, the token in memory only,
silent renewal in a hidden frame, and sign-out through the issuer. The
callback is the app shell; no server code sees the authorization code
([../api/auth.md](../api/auth.md)). The issuer must allow the app's origin.

With `auth.enabled = false` there is no sign-in.

## Tests

| | Runs | Proves |
|---|---|---|
| `mise run ui:test` | in `check` | the logic in `src/lib` |
| `mise run ui:e2e` | in the pull request tier | every screen in Chromium at a phone's and a desktop's width, over a typed fake of the API: what it shows and sends, no sideways scrolling, the WCAG 2.2 A and AA rules of axe-core; installing and opening offline |
| `mise run e2e:compose` | in the master tier | the compose stack with a camera: setup, a camera added through the doctor, live LL-HLS, a person detected, the alert in the app and at a webhook, an MP4 export |
| `mise run e2e:live` | in the release tier | live latency ([../operations/testing.md](../operations/testing.md)) |

## Assumptions

- A1: The browser reaches Falcon on one origin, directly or through a proxy
  ([../operations/reverse-proxy.md](../operations/reverse-proxy.md)).
- A2: Browsers are current ones, with MSE or native HLS.
