# Web frontend

**Owns:** `falcon-server/src/ui.rs`, `falcon-server/ui/**` (the Vite + Svelte + TypeScript source tree: `package.json`, `package-lock.json`, `vite.config.ts`, `svelte.config.js`, `tsconfig.json`, `index.html`, `src/**`), `falcon-server/ui/vendor/hls.min.js`, `falcon-server/ui/dist/**` (build output, **committed** and embedded)
**Related:** [../architecture.md](../architecture.md) (D8 — client-surface scope), [../api/http.md](../api/http.md) (route gating D3, auth flow), [../api/auth.md](../api/auth.md) (resource-server model, browser PKCE), [../api/graphql.md](../api/graphql.md) (`playbackTimeline`, camera/face/PTZ mutations, D8 on zones), [../stream/hls.md](../stream/hls.md) (live and VOD playlists), [wiring.md](wiring.md) (mount), [../configuration.md](../configuration.md) (`server.enable_ui`)

## Purpose

Falcon ships a **first-party web NVR frontend**: the operator surface for
live view, historical playback, camera administration, face management,
motion-zone editing, and PTZ control, served by the same binary that
records the video. It is not a diagnostics page — it is the daily-driver
client for an operator who does not want to stand up Home Assistant or
write a GraphQL client to use their own NVR.

What it is *not* is a second API. The frontend consumes exactly the public
surfaces every third-party client consumes — GraphQL
([../api/graphql.md](../api/graphql.md)) plus the HLS routes
([../stream/hls.md](../stream/hls.md)) — so anything the first-party UI can
do, an external client can do. Home Assistant via MQTT discovery
([mqtt.md](mqtt.md)) and custom GraphQL clients remain first-class, not
fallbacks.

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
the app shell with `200`, so client-side routes (`/ui/cameras/{id}`,
`/ui/playback/{id}`, `/ui/faces`, `/ui/settings`, and critically
`/ui/auth/callback`) resolve on a hard reload. The fallback covers `/ui`
and below only — it never shadows `/graphql`, `/streams/*`, `/health/*`, or
`/metrics`.

The router is merged by the composition root only when `server.enable_ui`
(default `true`); disabled means the routes are not mounted at all — 404,
not 403 ([../api/http.md](../api/http.md) D3).

**Static frontend configuration** rides the shell: `index.html` carries a
`<meta name="falcon-config" content="__FALCON_UI_CONFIG__">` placeholder
that `ui_router()` substitutes once at construction with HTML-escaped JSON —
`authEnabled` (= `auth.enabled`), `issuer`, `audience`, and `clientId`
(= `auth.browser_client_id`). That is everything the browser PKCE flow
needs and none of it is secret. An unsubstituted placeholder (the `vite dev`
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
tests for the PKCE helpers), `npm run build` (production `dist/`).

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
`/streams/{id}/master.m3u8` (relative URLs — same origin through any
reverse proxy, A1). Cameras in a non-`streaming` state render their
`stateDetail` in place of a player rather than an endlessly retrying
element. A readiness strip polls `/health/ready` every 5 s and renders one
chip per check (`database`, `storage`, `disk`, `cv:decode`
([../cv/pipeline.md](../cv/pipeline.md)), failure detail in the tooltip.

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
  player the live grid uses.
- **Range export** downloads the selected window. The UI enforces the
  route's `VOD_MAX_SPAN` (**6 hours**) client-side by refusing to select a
  longer range, so the operator never discovers the limit as a server
  error mid-export; a longer export is walked as consecutive in-bound
  ranges.

Zoom levels are client-side view state; every zoom re-queries
`playbackTimeline` for the visible window rather than fetching all of
retention up front.

### Camera administration

Add, edit, and remove cameras through the existing `addCamera` /
`updateCamera` / `removeCamera` mutations — no new API surface. The form
mirrors the GraphQL input types (name, URL, transport, per-camera
detection/face/motion/retention settings) and surfaces mutation errors by
`code` (`NOT_FOUND`, `BAD_REQUEST`) rather than a generic failure toast.
These mutations are **admin**-gated; a `user`-scoped token gets the views
without the forms, driven off the claims in its own token — the UI hides
what the server would refuse, and the server still refuses it.

A camera created here takes effect **live**, without a restart; the
supervisor/assembler/CV lifecycle that makes this true is designed in
[wiring.md](wiring.md).

### Face management

Enrollment (`enrollFace`), identity deletion (`deleteFaceIdentity`), and
match review over the `faceIdentities` / face-match surfaces
([../cv/face.md](../cv/face.md)). Enrollment uploads a crop; review lists
recent matches per identity with their similarity scores so an operator can
spot a mis-enrolled reference image. Both mutations are admin-gated and
audited server-side.

### Motion zone editing

A polygon editor overlaid on a still frame from the camera: the operator
draws the regions the motion gate ([../stream/recording.md](../stream/recording.md),
`LumaDeltaGate`) evaluates, per camera.

**This is the last capability to arrive.** The API half is live (S77
backend): `Camera.zones` / `Camera.zonesSource` for reading, and
`setCameraZones` / `clearCameraZones` for writing, validated with the
config loader's own zone rules and applied to the running camera without
a restart ([../api/graphql.md](../api/graphql.md) zone administration).
The editor draws the effective zones, warns via `zonesSource` before
overwriting config-managed zones, and offers "return to config" through
`clearCameraZones`.

### PTZ controls

For cameras that support it: pan/tilt/zoom via `ptzContinuousMove` (held
button, `ptzStop` on release), `ptzAbsoluteMove` / `ptzRelativeMove` for
click-to-center, and a preset list from `ptzPresets` recalled with
`ptzGotoPreset` ([../api/graphql.md](../api/graphql.md) D9). Controls are
rendered only for cameras whose PTZ capability the API reports
(`Camera.ptzSupported`), and are admin-gated like the mutations behind
them. **PTZ requires ONVIF Profile S**
([../architecture.md](../architecture.md) D7); the mutations and the
capability field are live (S75 backend) — the remaining work here is the
control surface itself (V7).

### Auth: browser PKCE

Falcon stays a **pure resource server** ([../api/auth.md](../api/auth.md)
D1/D5): it issues nothing, stores nothing, proxies nothing. The frontend is
the public OAuth client and runs **Authorization Code + PKCE** entirely in
the browser against the configured OIDC issuer, exactly as pinned in
[../api/auth.md](../api/auth.md) — S256 challenge, `state`/`nonce`,
in-memory-only access token, silent renewal via `prompt=none` or a rotated
refresh token, logout through the issuer's `end_session_endpoint`.

The boundary that matters here: **the redirect route is served by the SPA
fallback and no Rust handler ever sees the authorization code.**
`redirect_uri = {public_origin}/ui/auth/callback` resolves through the
static-asset fallback above; the app shell loads and JavaScript consumes
the `code` query parameter. There is no `callback` route in the axum router
table ([../api/http.md](../api/http.md)), no code-for-token exchange in the
server, and no cookie session. Introducing one would make Falcon an
authorization-flow participant and break D1 — this is precisely the line
the SPA fallback exists to hold.

The frontend needs three pieces of static configuration to start the flow —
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
configured audience.

Under `dev-noauth` (`auth.enabled = false`) the login flow is skipped
entirely and every request goes out unauthenticated. `/health/ready` and
`/streams/*` need no token by design ([../api/http.md](../api/http.md) A2).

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
- **D5 — Browser PKCE, with the callback served by the SPA fallback.** The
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
  an operator owns. Everything else is a GraphQL client — Home Assistant
  ([mqtt.md](mqtt.md)), custom dashboards, scripts — and the first-party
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
- **A2** — Live playback latency is plain-HLS latency
  ([../stream/hls.md](../stream/hls.md) D1) until LL-HLS lands; the
  frontend needs no change for it (hls.js negotiates LL-HLS from the
  playlist).
- **A3** — Target browsers are current evergreen desktop and mobile
  browsers with MSE (or native HLS on Safari/iOS). No IE, no polyfill
  budget; the build targets baseline-modern ES.
- **A4** — A node toolchain (Node 22 + npm) is needed only to *regenerate*
  `dist/` after frontend changes; every `cargo build` — developer, CI, and
  Dockerfile alike — consumes the committed `dist/` and needs no node at
  all.

## Current deviations

- **V3 — No playback timeline.** The page has no historical view, no scrub
  bar, no seek, and no range export. Blocked on `playbackTimeline`
  ([../api/graphql.md](../api/graphql.md)) and the `vod.m3u8` route
  ([../stream/hls.md](../stream/hls.md) V5), neither of which exists.
- **V4 — No camera administration.** `addCamera`/`updateCamera`/
  `removeCamera` exist in the schema but have no UI; cameras are managed by
  editing the config file.
- **V5 — No face management.** No enrollment form, no identity list, no
  match review; `enrollFace`/`deleteFaceIdentity` are GraphQL-only.
- **V6 — No motion zone editor (UI only).** The API half landed with the
  S77 backend: zone read/write mutations with config-grade validation and
  live effect on the running camera
  ([../api/graphql.md](../api/graphql.md) zone administration). What
  remains is the polygon editor canvas this section describes — drawing
  over a still frame and submitting through `setCameraZones`.
- **V7 — No PTZ controls (UI only).** The API half landed with the S75
  backend: `ptzPresets`, the five PTZ mutations, and `Camera.ptzSupported`
  are live over the ONVIF client
  ([../api/graphql.md](../api/graphql.md) PTZ,
  [../stream/onvif.md](../stream/onvif.md)). What remains is exactly the
  frontend control surface this section describes — held buttons,
  click-to-center, the preset list — rendered only for cameras whose
  `ptzSupported` is true.
- **V9 — No audio event feed.** The detection feed is object-detection
  only; `audioEvents` has no query, subscription, or UI presence
  ([../cv/audio.md](../cv/audio.md)).
- **V10 — The readiness strip shows three chips.** `cv:decode`
  ([../cv/pipeline.md](../cv/pipeline.md)) is not among the readiness
  components rendered, because the component does not exist yet.
