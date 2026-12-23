---
title: "Web frontend"
status: draft
---

**Owns:** `falcon-server/src/ui.rs`, `falcon-server/ui/**` (the Vite + Svelte + TypeScript source tree: `package.json`, `package-lock.json`, `vite.config.ts`, `svelte.config.js`, `tsconfig.json`, `index.html`, `src/**`), `falcon-server/ui/vendor/hls.min.js`, `falcon-server/ui/dist/**` (build output, **committed** and embedded)
**Related:** [../architecture.md](../architecture.md) (D8 — client-surface scope), [../api/http.md](../api/http.md) (route gating D3, auth flow), [../api/auth.md](../api/auth.md) (resource-server model, browser PKCE), [../api/graphql.md](../api/graphql.md) (`playbackTimeline`, camera/face mutations, D8 on zones), [../stream/hls.md](../stream/hls.md) (live and VOD playlists), [wiring.md](wiring.md) (mount), [../configuration.md](../configuration.md) (`server.enable_ui`)

## Purpose

Falcon ships a **first-party web NVR frontend**: the operator surface for
live view, historical playback, camera administration, face management,
and motion-zone editing, served by the same binary that
records the video. It is not a diagnostics page — it is the daily-driver
client for an operator who does not want to write a GraphQL client to use
their own NVR.

What it is *not* is a second API. The frontend consumes exactly the public
surfaces every third-party client consumes — GraphQL
([../api/graphql.md](../api/graphql.md)) plus the HLS routes
([../stream/hls.md](../stream/hls.md)) — so anything the first-party UI can
do, an external client can do. Custom GraphQL clients remain first-class,
not fallbacks.

## Design

### Serving

`ui_router()` (`falcon-server/src/ui.rs`) serves the compiled frontend
bundle: the Vite build output is embedded into the binary at compile time
(`include_dir!` over `falcon-server/ui/dist`), so there are no runtime file
reads, no asset directory to mount, and no external web server. Assets are
served from `/ui/assets/*` with hashed filenames and
`Cache-Control: max-age=31536000, immutable`; the app shell (`index.html`)
is served with `Cache-Control: no-cache`.

The router installs an **SPA fallback**: any unmatched `GET /ui/*` returns
the app shell with `200`, so client-side routes (`/ui/cameras`,
`/ui/cameras/{id}`, `/ui/playback/{id}`, `/ui/faces`, and critically
`/ui/auth/callback`) resolve on a hard reload. Client-side routing is the
hand-rolled history-API router in `src/lib/router.ts` — a five-entry route
table needs no dependency; unknown paths under `/ui` render the dashboard
rather than a blank page. The fallback covers `/ui`
and below only — it never shadows `/graphql`, `/streams/*`, or the probes
(`/livez`, `/readyz`, `/startupz`).

The router is merged by the composition root only when `server.enable_ui`
(default `true`); disabled means the routes are not mounted at all — 404,
not 403 ([../api/http.md](../api/http.md) D3).

**Static frontend configuration** rides the shell: `index.html` carries a
`<meta name="falcon-config" content="__FALCON_UI_CONFIG__">` placeholder
that `ui_router()` substitutes once at construction with HTML-escaped JSON —
`authEnabled` (= `auth.enabled`), `issuer`, `audience`, and `clientId`
(= `auth.browser_client_id`). That is everything the browser needs to
choose its sign-in (the OIDC button appears only with an issuer and a
client id) and none of it is secret. An unsubstituted placeholder (the `vite dev`
server) makes the app assume dev-noauth rather than crash.

**Content-Security-Policy.** Every shell response carries a CSP header
built by `content_security_policy()` (`falcon-server/src/ui.rs`): self-only
baseline — no CDN, no external host, no `unsafe-inline`, matching the
vendored-asset discipline — plus exactly three load-bearing additions:
`worker-src`/`media-src blob:` (hls.js spawns its demuxer worker from a
blob URL and attaches MediaSource as a blob: media URL), `connect-src ws:
wss:` (the same-origin GraphQL WebSocket; older UAs do not cover ws under
`'self'`), and — only when auth is enabled with an issuer configured — the
issuer's origin in `connect-src` (discovery + token exchange run from the
browser) and `frame-src` (the `prompt=none` silent-renew iframe). Svelte's
compiled styles land in the hashed `.css` asset, so nothing needs inline
style allowances; Svelte's default text escaping (and a no-`{@html}` rule
in this tree) is the XSS posture the CSP backstops — the pre-Svelte page
interpolated `stateDetail` into `innerHTML`, which this port removed.

### Build and embedding

| Layer | Choice |
|---|---|
| Bundler | **Vite** (`base: '/ui/'`, `publicDir: 'vendor'`) |
| Framework | **Svelte** |
| Language | **TypeScript** (`strict`) |
| Package manager | npm (Node 22), exact-pinned versions, `package-lock.json` committed |
| Output | static ES modules + CSS in `falcon-server/ui/dist`, **committed**, embedded via `include_dir!` (+ `include_str!` for the shell, so a missing `dist/index.html` is a compile error) |

Build commands, from `falcon-server/ui/`: `npm ci` (locked install),
`npm run check` (svelte-check, warnings fail), `npm test` (vitest unit
tests for the pure logic: the PKCE helpers, the sign-in, setup and
admin-gating flows against a stubbed `fetch`, the timeline math in
`src/lib/timeline.ts`, the zone-editor geometry/validation in
`src/lib/zones.ts`, and the route table), `npm run build` (production
`dist/`).

The production `dist/` is **committed to the repository**, so `cargo build`
— locally, in CI, and in the Dockerfile — needs no node toolchain at all;
the Dockerfile deliberately has **no node stage**. The published artifact is
still one binary with no external services: embedding, not serving from
disk, is what preserves that property
([../philosophy.md](../philosophy.md) T2). The hazard of committed build
output — dist silently drifting from source — is closed by CI: the `ui` job
(`.github/workflows/ci.yml`) reinstalls from the lockfile, rebuilds, and
fails on any diff under `dist/` (including untracked additions, via
`git add -N`). That drift guard is the enforcement mechanism for this
design; touching `src/**` without recommitting `dist/` cannot merge.

**Svelte is chosen on output size.** Falcon runs on modest hardware and
serves its own frontend over the operator's LAN — often the same box that
is decoding a dozen H.264 streams. Svelte compiles components to imperative
DOM updates with no runtime framework shipped to the browser, which keeps
the bundle in the tens of kilobytes rather than the hundreds a virtual-DOM
runtime costs before a single line of application code. That is bytes off
the wire, memory off the browser, and nothing off the NVR's decode budget.
Rejected: React/Vue (larger baseline runtime for no capability this UI
needs), and a server-rendered framework (would put a node process in the
deployment, breaking single-binary).

### Vendored third-party assets (pinned)

`falcon-server/ui/vendor/hls.min.js` is **hls.js 1.6.16**, the official
minified build from
`https://cdn.jsdelivr.net/npm/hls.js@1.6.16/dist/hls.min.js` (Apache-2.0),
SHA-256
`442f599c34f103c3355b375a23bdff560592d7117d09a8c847242ea3de2d40e0`.
It is vendored into the repo and copied **byte-identical** into `dist/` by
the build (Vite `publicDir`), loaded as a classic script exposing
`window.Hls` — so the shipped file still hashes to the pin above. It is
never fetched from a registry at build time and never from a CDN at
runtime, because surveillance servers are routinely LAN-only or air-gapped.
Upgrading it means replacing the file and updating this pin in the same PR.
**Every** vendored third-party asset added later carries the same
discipline: file in-tree, SHA-256 pinned in this document, upgraded in one
PR. Safari plays the streams natively
(`canPlayType("application/vnd.apple.mpegurl")`); every other browser goes
through hls.js.

### Live camera grid

GraphQL `{ cameras { id name state stateDetail } }` drives a responsive
grid; one muted, autoplaying `<video>` per camera on
the substream's live URL, the detail view on the main stream's
(relative URLs — same origin through any reverse proxy, A1). `src/lib/live.ts`
asks for the URL, puts the current stream token on every media request and
renews it at half its life ([../api/auth.md](../api/auth.md)). Cameras in a non-`streaming` state render their
`stateDetail` in place of a player rather than an endlessly retrying
element; each tile links to the camera's detail and playback views. A
readiness strip polls every 5 s and renders one chip per check —
`cameras`, `database`, `storage`, `stores` from `/readyz` — failure detail in the
tooltip.

A live **event feed** seeds with `{ detectionEvents(limit: 20) { … } }` and
`{ audioEvents(limit: 20) { … } }`, then follows the
`graphql-transport-ws` subscriptions (`connection_init` → `ack` →
`subscribe`), newest first, capped at 50 rows per stream. On socket loss it
reconnects with exponential backoff (1 s → 30 s cap); gaps are recoverable
because events are DB rows first ([../api/graphql.md](../api/graphql.md)
A2). Audio rows appear only when the audio subsystem is enabled
([../cv/audio.md](../cv/audio.md)); an empty stream is not an error.

### Playback timeline

A per-camera playback view is the frontend's second pillar. The scrub bar
is drawn from the `playbackTimeline(cameraId, from, to)` GraphQL query
([../api/graphql.md](../api/graphql.md)), which returns the window's
recordings, their segments, and computed gaps:

- **Recording boundaries** render as separators on the bar — the timeline
  is not one continuous ribbon, because it is not one continuous
  recording.
- **Retention gaps and outages** render as holes. The API does not type a
  gap by cause and neither does the UI: a hole means *no footage*, not *a
  fault*.
- **Seeking to an instant** loads the enclosing window as a time-range VOD
  playlist — `playbackTimeline`'s `vodPlaylistUrl`, which resolves to
  `GET /streams/{camera_id}/vod.m3u8?start=<RFC3339>&end=<RFC3339>`
  ([../stream/hls.md](../stream/hls.md)) — and hands it to the same hls.js
  player the live grid uses. The VOD media timeline is contiguous (gaps are
  simply absent from the playlist), so the UI maps wall-clock instants to
  media offsets by summing segment durations (`src/lib/timeline.ts`); a
  seek into a hole shows a **gap indicator** and jumps to the next footage
  — never an error.
- **Range export** is a drag-selection on the bar that yields the VOD
  playlist URL for the selected sub-range, to **open or copy** with a stream
  token issued at that moment, so the link works for 10 minutes — the `start`/`end` parameters rewritten as Z-suffixed
  RFC 3339 (`src/lib/timeline.ts`). The UI enforces the route's
  `VOD_MAX_SPAN` (**6 hours**) client-side — on the window picker and the
  selection alike — by refusing a longer range, so the operator never
  discovers the limit as a server error mid-export; a longer export is
  performed as consecutive in-bound windows.

- **A player that fails** starts again where it stopped, with a new token.
  After 5 restarts in a row at about the same place it gives up and says so,
  as footage retention deleted never loads; a seek tries again.

The visible window is client-side view state (picker plus presets); every
window change re-queries `playbackTimeline` rather than fetching all of
retention up front, paging with the shared `limit`/`offset` policy until
`hasMore` clears. Gaps are recomputed over the merged pages with the
server's own 1.0 s tolerance (`src/lib/timeline.ts`) — per-page server
gaps would double-count page seams once more than one page is merged.

### Camera administration

Add, edit, and remove cameras through the existing `addCamera` /
`updateCamera` / `removeCamera` mutations — no new API surface. The forms
mirror the GraphQL input types exactly (`AddCameraInput`: name, URL,
transport; `UpdateCameraInput`: name, URL — per-camera
detection/face/motion/retention settings stay config-owned,
[../configuration.md](../configuration.md)) and surface mutation errors by
`code` (`NOT_FOUND`, `BAD_REQUEST`) rather than a generic failure toast.
The camera table also shows each camera's state and `zonesSource`. These mutations are **admin**-gated; a credential without the
`admin` permission gets the views without the forms, driven off the
`permissions` of `GET /api/me` (not the account's role, so a narrowed
token is not shown controls it cannot use) — the UI hides what the server
would refuse, and the server still refuses it.

A camera created here takes effect **live**, without a restart; the
supervisor/assembler/CV lifecycle that makes this true is designed in
[wiring.md](wiring.md).

### Face management

Enrollment (`enrollFace`), identity deletion (`deleteFaceIdentity`), and
match review over the `faceIdentities` / `faceMatches` surfaces
([../cv/face.md](../cv/face.md)). `EnrollFaceInput` takes a raw embedding
vector ([../api/graphql.md](../api/graphql.md)) — there is no image-upload
route and the UI invents none — so enrollment is a **validated JSON-paste**
of that vector (a non-empty array of finite numbers; for the ArcFace
pipeline, 512 floats) with an explanatory note that the operator's
enrollment tooling produces it, plus a name and an optional existing
identity to attach to. Match review follows the `faceMatches`
subscription live, newest first with similarity scores, so an operator can
spot a mis-enrolled reference; the schema exposes no historical face-match
query, and the view says so rather than pretending the feed is complete.
Both mutations are admin-gated and audited server-side.

### Finding cameras

Camera administration gains a **Find cameras** panel over the
`discoverCameras` query: probe the network, get the devices that answered,
and seed the add-camera form from one.

The seeding is honest about what it knows. The API returns only what devices
broadcast, so the form gets the host and a `rtsp://<host>:554/` starting
point — **not** a working URL. The panel says so, and points at
`falcon discover --toml`, which resolves real stream URIs because it runs
where an ONVIF password can live in an environment variable
([../stream/onvif.md](../stream/onvif.md)). Pre-filling a URL that looks
complete and is not would be worse than pre-filling an obvious stub.

The panel is admin-only, matching the query.

### Match history and the footage jump

The Faces view's live feed starts empty on every page load, which was the
whole of face review until the `faceMatches` query existed: a match five
minutes old was unreachable unless a client had happened to be subscribed
when it fired. The view now carries a **Match history** section — pick an
identity, get its recent matches newest-first — alongside the live feed.

Every match row, live and historical, links to the footage:

```
/ui/playback/{cameraId}?at=<ISO instant>
```

The timeline opens on a window centred on that instant with the playhead
dropped on it. **Addressed by instant, not by segment id**, deliberately:
the event's `segmentId` says footage existed, but retention deletes
segments while their events remain, and an instant stays resolvable against
whatever is still stored. An unparseable `at` falls back to the default
window rather than refusing to open. A match with a null `recordingId` — the
camera was not recording — is labelled as such, so the link's likely
emptiness is predicted rather than discovered.

Identity administration gains **rename**, over the mutation of the same
name; enrollment deletion is exposed by the schema
([../api/graphql.md](../api/graphql.md)) and not yet surfaced here.

### Motion zone editing

A hand-rolled SVG polygon editor overlaid on the camera's **live frame**
(the camera-detail player — the live stream is the always-available frame
source, no capture route needed): the operator draws the regions the
motion gate ([../stream/recording.md](../stream/recording.md),
`LumaDeltaGate`) evaluates, per camera. Vertices are placed by clicking,
a polygon closes near its first vertex, existing vertices drag, and each
zone carries a name and optional per-zone sensitivity. State is held in
**normalized [0, 1] coordinates, origin top-left** — exactly the config
file's representation — so what `setCameraZones` submits is
field-for-field a `[[cameras.X.zones]]` entry
([../api/graphql.md](../api/graphql.md) zone administration). The editor
mirrors the pinned validation rules client-side (`src/lib/zones.ts`, same
messages) as a first line, and surfaces the server's `BAD_REQUEST`
messages — including the empty-mask rasterization error only the server
can compute — inline. It draws the effective zones, shows
`Camera.zonesSource`, warns before a save overwrites config-managed
zones, and offers "return to config" through `clearCameraZones`.

### Source offer (AGPL-3.0 section 13)

The app shell renders a footer carrying the licence and a link to the
Corresponding Source, on every view. This is a licence obligation rather
than a courtesy: Falcon is AGPL-3.0-only and its whole product surface is
reached over a network, which is exactly the condition section 13 attaches
to.

Two properties are load-bearing and must not be optimized away:

- **It names the running build.** `version` and `revision` come from
  `falcon_core::BuildInfo`, injected into the shell config beside the auth
  fields (`render_shell`). A bare repository link would not identify which
  source corresponds to the running program. `revision` is `null` unless
  the build set `FALCON_GIT_SHA`, and the footer then says so explicitly
  rather than substituting a branch or a version — an inaccurate revision
  is worse than an absent one, because it sends someone to source that is
  not what they are running.
- **It is never gated on auth.** The footer renders before login and
  regardless of auth phase, and the same information is available
  unauthenticated at `GET /version` ([api/http](../api/http.md)) for
  clients that are not this frontend. The offer is owed to every network
  user, including one who never authenticates.

Injected rather than fetched, so it survives first paint and any API
failure.

### Auth: local accounts, optional OIDC

Sign-in follows adr/0005 and adr/0039. At boot `src/lib/auth.ts` asks, in
order:

1. `GET /api/setup` — `required: true` means no account exists, and every
   route shows the **first-run setup** screen: the one-time setup token the
   server logged at startup, the first admin's username, and the password
   twice. `POST /api/setup` creates the admin and the UI signs straight in
   as it. A 409 (another browser or `falcon admin create` closed setup) or
   a failed sign-in afterwards lands on the login form with the reason.
2. `GET /api/me` — a valid `falcon_session` cookie resumes the session.
3. With OIDC configured, one silent renewal (below).

Failing all three, every route shows the **login form**, which posts to
`POST /api/auth/login` with `transport: "cookie"`. The server sets the
HttpOnly, SameSite=Strict `falcon_session` cookie, so no session secret is
ever readable from JavaScript; every request but GET/HEAD/OPTIONS carries
`X-Falcon-CSRF` (`apiHeaders`). The form shows the server's uniform
failure message and a 429's `Retry-After` wait, and clears the typed
password after each attempt. Setup and login replace the routed view
rather than being routes, so the URL opened while signed out is where the
user lands once signed in. **Sign out** in the header posts
`POST /api/auth/logout` and forgets the session locally even when the
server is unreachable. A 401 mid-session returns a cookie session to the
login form — sessions are not extended by use.

**OIDC** is offered beside the form only when `auth.issuer` and
`auth.browser_client_id` are set. The frontend is then the public OAuth
client and runs **Authorization Code + PKCE** in the browser against the
issuer, as pinned in [../api/auth.md](../api/auth.md) — S256 challenge,
`state`/`nonce`, in-memory-only bearer token, silent renewal via
`prompt=none`, logout through the issuer's `end_session_endpoint`.

The boundary that matters here: **the redirect route is served by the SPA
fallback and no Rust handler ever sees the authorization code.**
`redirect_uri = {public_origin}/ui/auth/callback` resolves through the
static-asset fallback above; the app shell loads and JavaScript consumes
the `code` query parameter. There is no `callback` route in the axum router
table ([../api/http.md](../api/http.md)) and no code-for-token exchange in
the server.

The OIDC path needs three pieces of static configuration —
`auth.issuer`, `auth.audience`, and the public browser client id
(`auth.browser_client_id`, default `"falcon-web"`) — served as part of the
app shell via the `falcon-config` meta tag (Serving, above). It does not
ask Falcon for issuer metadata; it fetches
`{auth.issuer}/.well-known/openid-configuration` itself.

Silent renewal runs the `prompt=none` authorization request in a hidden
iframe whose callback load posts `code`/`state` back to the opener via
same-origin `postMessage`; the renewal's verifier and state never leave
JavaScript memory. Interactive login is the only path that stages
`code_verifier`/`state`/`nonce` in `sessionStorage`, for the redirect
round-trip only, removed on completion ([../api/auth.md](../api/auth.md)).
The bearer sent to Falcon is the access token when the issuer mints JWT
access tokens (dex does), else the ID token — whichever JWT carries the
configured audience. A renewal in flight is shared: a second renewal
request joins it, and a 401 that lands meanwhile is left to its outcome.

Admin gating reads `GET /api/me`'s `permissions` once the auth state
settles, and the user is forgotten whenever it is not signed in.

Under `dev-noauth` (`auth.enabled = false`) the login flow is skipped
entirely and every request goes out unauthenticated. `/readyz`
needs no token by design.

## Decisions

- **D1 — Framework-free with one vendored, pinned asset.** *(Superseded by
  D4.)* The original diagnostics page was ~300 lines of vanilla JS with no
  bundler or node toolchain; the one genuinely hard dependency (MSE HLS
  playback) was vendored rather than CDN-loaded. The vendoring discipline
  survives verbatim in D4; the framework-free constraint does not, because
  the page it was sized for no longer describes the product.
- **D2 — Paste-token auth in v1.** *(Superseded by D5.)* The diagnostics
  page took a hand-pasted bearer token in `sessionStorage` because an OIDC
  PKCE flow was real scope that must not gate a status page. A full
  operator frontend is not a status page, and hand-pasting a token into it
  is untenable.
- **D3 — In falcon-server, not a new crate.** The frontend is a static
  asset tree plus one route module; it is compiled by Vite, not by cargo,
  so a workspace member would wrap a build output in a crate for no
  isolation benefit. The Rust side has no logic worth testing apart from
  the server that mounts it.
- **D4 — Vite + Svelte + TypeScript, with the production `dist/` committed
  and embedded.** A real operator UI — timeline scrubbing, polygon editing,
  live subscriptions, admin forms — is beyond what hand-written DOM code
  maintains well, so the framework-free constraint is retired
  deliberately, not drifted past. Svelte is selected on **shipped bytes**:
  no framework runtime reaches the browser, which matters when the NVR
  serving the bundle is the same modest box decoding the streams. The
  build is embedded rather than served from a volume so the single-binary,
  zero-external-services property survives ([../philosophy.md](../philosophy.md)
  T2), and the built `dist/` is **committed** so `cargo build` — and the
  Dockerfile, which gains no node stage — never needs a node toolchain;
  the CI drift guard (Build and embedding, above) is what keeps a
  committed build output honest. Rejected: React/Vue (heavier baseline for
  no needed capability); SSR frameworks (a node process in the
  deployment); serving `dist/` from disk (a second artifact to ship and
  version-match); a node stage in the Dockerfile rebuilding `dist/` per
  image (couples every Rust-only build to a node toolchain and makes the
  shipped bundle unreviewable — the committed output is exactly what CI
  verified).
- **D5 — Browser PKCE, with the callback served by the SPA fallback.**
  *(Superseded by adr/0005 and adr/0039: local accounts with an HttpOnly
  cookie session and `X-Falcon-CSRF` are the default sign-in, and PKCE is
  the optional OIDC path; the callback is still served by the SPA
  fallback.)* The
  frontend is a public OAuth client; Falcon gains no OAuth machinery — no
  callback handler, no token endpoint, no session store, no user table.
  The redirect target is a *static route*, which is what keeps
  [../api/auth.md](../api/auth.md) D1 intact while giving the browser a
  real login. Rejected: a server-side code exchange with a cookie session
  (turns a resource server into an authorization-flow participant and adds
  CSRF exposure to a `POST /graphql` that currently has none).
- **D6 — No native apps; the web frontend plus GraphQL is the whole client
  story.** Falcon ships one first-party client, and it runs in a browser.
  There are no first-party iOS, Android, or desktop applications: each
  would be a separate release train, store-review pipeline, and push
  infrastructure, for a surface the browser already covers on every device
  an operator owns. Everything else is a GraphQL client — custom
  dashboards, scripts — and the first-party
  frontend deliberately uses no private API, so third-party clients stay
  first-class rather than second-tier ([../philosophy.md](../philosophy.md)
  T1). Rejected: native mobile apps, an Electron desktop shell, and any
  UI-only endpoint on the server.

## Assumptions

- **A1** — The operator's browser reaches the same origin that serves
  GraphQL and HLS (directly or via the reverse proxy,
  [../operations/reverse-proxy.md](../operations/reverse-proxy.md)); the
  frontend never needs CORS against Falcon. It *does* need CORS against the
  **IdP** for the PKCE token exchange — an operator-side IdP configuration
  ([../api/auth.md](../api/auth.md) A5), not a Falcon concern.
- **A2** — Live view plays as LL-HLS, which hls.js negotiates from the
  playlist; `mise run e2e:live` measures it with this player
  ([../operations/testing.md](../operations/testing.md) "Live latency").
- **A3** — Target browsers are current evergreen desktop and mobile
  browsers with MSE (or native HLS on Safari/iOS). No IE, no polyfill
  budget; the build targets baseline-modern ES.
- **A4** — A node toolchain (Node 22 + npm) is needed only to *regenerate*
  `dist/` after frontend changes; every `cargo build` — developer, CI, and
  Dockerfile alike — consumes the committed `dist/` and needs no node at
  all.

## Current deviations

None. The frontend views this document designs — live grid, playback
timeline with export, event feeds, camera administration, face
management, and the motion zone editor — all exist as
described (S71–S77). Playwright/browser end-to-end coverage of the UI
remains an open verification gap tracked by the slices, not a design
deviation.
