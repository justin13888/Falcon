---
title: "ONVIF Profile S client"
status: draft
---

**Owns:** `falcon-stream/src/onvif.rs`, `falcon-stream/src/onvif/*.rs`
**Related:** [../architecture.md](../architecture.md) (D7: the camera-integration boundary), [../philosophy.md](../philosophy.md) (T2: hand-rolled minimal SOAP), [../configuration.md](../configuration.md) (the `username`/`password_env` credential scheme), [../api/graphql.md](../api/graphql.md) (PTZ mutation consumer), [../server/runtime.md](../server/runtime.md) (`falcon camera-test` consumer), [../operations/camera-compatibility.md](../operations/camera-compatibility.md), [ingest.md](ingest.md)

## Purpose

The ONVIF Profile S client is how Falcon talks to cameras about anything
other than media frames: discovering them, resolving stream URIs, reading
device identity, driving PTZ, and subscribing to the events it publishes.
Every surface but Events is a typed library with no wiring into the
recording pipeline — `falcon camera-test` consumes it through the
compatibility probe ([probe.md](probe.md),
[../server/runtime.md](../server/runtime.md)); the PTZ mutations
([../api/graphql.md](../api/graphql.md)) consume it in their own slice.

## Design

### Module layout

| File | Contents |
|---|---|
| `onvif.rs` | module root: re-exports (`OnvifClient`, `OnvifError`, types) |
| `onvif/client.rs` | `OnvifClient`: endpoints, credentials, the HTTP/SOAP request cycle |
| `onvif/soap.rs` | envelope templates, WS-UsernameToken digest, quick-xml response tree, fault extraction |
| `onvif/discovery.rs` | WS-Discovery probe (SOAP-over-UDP), `DiscoveredDevice` |
| `onvif/device.rs` | Device service: `GetDeviceInformation`, `GetCapabilities`, `GetScopes` |
| `onvif/media.rs` | Media service: `GetProfiles`, `GetStreamUri` |
| `onvif/ptz.rs` | PTZ service: moves, stop, presets; `PtzVector`/`PanTilt`/`PtzPreset` |
| `onvif/events.rs` | Events service: pull-point subscribe/pull/renew/unsubscribe, motion notification parsing; `PullPointSubscription`/`MotionNotification` |
| `onvif/error.rs` | `OnvifError` |

### The client

`OnvifClient::new(device_service_url)` is I/O-free construction
(conventional URL: `http://<host>/onvif/device_service`). Builder setters:
`with_credentials(username, password_env)`, `with_media_url`,
`with_ptz_url`, `with_events_url`, `with_timeout` (default **10 s** per
request). Media, PTZ and Events requests default to the device-service URL;
`resolve_service_endpoints()` fetches `GetCapabilities` and retargets all
three at the advertised XAddrs (each screened first — D9), returning the
capabilities so a caller can see `ptz_xaddr: None` (no PTZ service) without
a second round trip. The client follows no HTTP redirects (D9).

Credentials are the camera-config scheme ([../configuration.md](../configuration.md)
D5): a username plus the *name* of the env var holding the password. The
password is read from the environment per request and never stored in the
client; a half-configured pair or a missing env var is
`OnvifError::Credentials`. Anonymous (no credentials) sends no security
header.

Operations, all SOAP 1.2 POSTs with
`Content-Type: application/soap+xml; charset=utf-8`:

| Method | ONVIF operation (namespace) |
|---|---|
| `get_device_information` | `tds:GetDeviceInformation` (`…/ver10/device/wsdl`) |
| `get_capabilities` | `tds:GetCapabilities` category `All` |
| `get_scopes` | `tds:GetScopes` — the device's scope URIs; the `Profile/…` scopes feed the compatibility report's `onvif.profiles` ([probe.md](probe.md)) |
| `get_profiles` | `trt:GetProfiles` (`…/ver10/media/wsdl`); each `MediaProfile` carries its token, name, PTZ-configuration token, and `AudioEncoderConfiguration/Encoding` when the profile has audio |
| `get_stream_uri` | `trt:GetStreamUri`, pinned `RTP-Unicast`/`RTSP` — Profile S delivers media over RTSP (ingest.md D7); TCP-vs-UDP RTP is then the RTSP session's business (`cameras.*.transport`) |
| `continuous_move` | `tptz:ContinuousMove` (`…/ver20/ptz/wsdl`), optional `xs:duration` deadman timeout |
| `stop` | `tptz:Stop` with pan/tilt and zoom booleans |
| `absolute_move` / `relative_move` | `tptz:AbsoluteMove` / `tptz:RelativeMove`, optional `tptz:Speed` |
| `goto_preset` / `get_presets` | `tptz:GotoPreset` / `tptz:GetPresets` |

`PtzVector` mirrors ONVIF's `PTZVector`/`PTZSpeed` exactly — an optional
`PanTilt {x, y}` and an optional zoom, where an omitted element means
"leave that axis alone" — so the GraphQL layer stays a translation, not a
reinterpretation ([../api/graphql.md](../api/graphql.md) D9). Preset tokens
are opaque device handles; Falcon stores no preset state. Move/stop calls
require the device's `<XxxResponse>` element in the reply — a fault-free
but shapeless answer is a parse error, not silent success.

### SOAP mechanics and hostile-input bounds

Requests are string templates with XML-escaped interpolations; responses
are parsed with quick-xml into a small element tree matched by **local
name only** (D2). Malformed responses of any kind — invalid UTF-8,
mismatched or truncated tags, missing mandatory elements, non-URL XAddrs —
are typed `OnvifError`s, never panics; hostile responses are bounded by a
**2 MiB** body cap, **64**-deep nesting cap, and **100 000**-element cap.
SOAP faults (1.2 `Code/Value` + `Subcode/Value` + `Reason/Text`, or 1.1
`faultcode`/`faultstring` — some cameras answer 1.1 regardless) map to
`OnvifError::Fault { code, reason }`, with 1.2 code and subcode joined as
`code/subcode`.

Error taxonomy (`OnvifError`): `Transport` (connect/read failure), `Http {
status }` (non-success status, no parseable fault), `Unauthorized`
(401/403), `Fault`, `Parse`, `Credentials`, `Timeout { phase, after }`,
`Io` (discovery sockets). See D4 for why this is not `StreamError`.

### WS-UsernameToken digest auth

Pinned by the ONVIF core spec:

```
PasswordDigest = Base64( SHA-1( nonce-bytes || created || password ) )
```

with a fresh 16-byte random nonce per request (sent base64 in
`wsse:Nonce`), `created` an RFC 3339 UTC timestamp with millisecond
precision in `wsu:Created`, and the digest in a `wsse:Password` of type
`…#PasswordDigest`. SHA-1 here is protocol-mandated legacy interop, not a
security choice Falcon gets to make; the tree's security-relevant hashing
remains SHA-256+ ([../storage/encryption.md](../storage/encryption.md)).

### WS-Discovery

`discovery::discover(timeout)` sends one `Probe` for
`dn:NetworkVideoTransmitter` to the WS-Discovery IPv4 multicast group
**239.255.255.250:3702** (multicast TTL 1 — link-local by design) and
collects `ProbeMatches` replies until the timeout window closes; an empty
network yields an empty list, not an error. `discovery::probe(target,
timeout)` is the same cycle against one address, for directed unicast
probes and hermetic tests. Replies are validated against the probe's
`MessageID` (a mismatched `RelatesTo` is someone else's probe), malformed
datagrams are skipped at `debug` — one broken device must not blank the
scan — and duplicates fold on the endpoint reference.
`DiscoveredDevice` carries the endpoint reference, `XAddrs` (parsed URLs —
feed one to `OnvifClient::new`), scopes, types, and the source address.
The probe speaks the WS-Discovery revision the ONVIF core spec normatively
references (April 2005, WS-Addressing 200408); the parser is
namespace-agnostic and accepts the OASIS 2009 dialect equally (D5).

### Pull-point events

`CreatePullPointSubscription` opens a device-side queue; `PullMessages`
long-polls it; `Renew` extends it; `Unsubscribe` closes it. The device
answers the first call with a **subscription address that is not the events
service URL** — commonly the same host with the subscription identity in the
path or query — and every later call is POSTed there, carrying WS-Addressing
`To` and `Action` headers plus the device's own `ReferenceParameters`
verbatim (D8).

Pinned constants (`falcon-stream/src/motion/onvif.rs`):

| Constant | Value | Why |
|---|---|---|
| `SUBSCRIPTION_TERMINATION` | 60 s | short enough that a Falcon crash frees the device's queue promptly, long enough that renewal is not chatty |
| `RENEW_MARGIN` | 20 s | renew once less than this remains |
| `PULL_TIMEOUT` | 20 s | how long the device may hold a poll open; long-polling is the point |
| `MESSAGE_LIMIT` | 32 | most notifications one response may carry |
| `MIN_EMPTY_POLL_INTERVAL` | 200 ms | floor between two *empty* polls, so a device that answers an empty queue instantly cannot turn the long poll into a spin loop. A queue with events in it is drained at full speed |
| `RETRY_INITIAL` / `RETRY_MAX` | 1 s / 60 s | re-subscription backoff, doubling |
| `FEED_LOST_FAILURES` | 3 | consecutive failures before the feed is declared lost |

The HTTP deadline for a `PullMessages` call is `PULL_TIMEOUT + the client
timeout`, not the client timeout: a device that answers a long poll exactly
on time must not lose a race with the transport deadline. A poll that does
expire is logged at debug and re-issued — an empty long poll is the steady
state of a still scene, not a failure.

The driver never fails a camera. A subscription that cannot be established,
or dies mid-flight, backs off and retries forever; after `FEED_LOST_FAILURES`
consecutive failures it tells its sink the feed is lost, which fails the gate
open. Recording too much is a cost; recording nothing is a lost incident.

### Testing

Hermetic by construction ([../operations/testing.md](../operations/testing.md)):
recorded SOAP fixtures drive the parsers, envelope construction has golden
tests, the digest has known-answer vectors computed with an independent
implementation, the full request cycle runs against a wiremock HTTP server,
and discovery runs SOAP-over-UDP against a local socket fixture. No test
touches the network beyond loopback, and credential tests inject the env
lookup rather than mutating process environment.

### Consumers

The client is a typed library; every consumer lives outside this module.

| Surface | Uses |
|---|---|
| `falcon camera-test` ([../operations/camera-compatibility.md](../operations/camera-compatibility.md)) | `GetDeviceInformation`, `GetProfiles` |
| PTZ mutations ([../api/graphql.md](../api/graphql.md)) | the PTZ service |
| **`falcon discover`** ([../server/runtime.md](../server/runtime.md)) | `discovery::discover`/`probe`, then `GetDeviceInformation`, `GetProfiles`, `GetStreamUri` |
| **`discoverCameras` query** ([../api/graphql.md](../api/graphql.md)) | `discovery::discover` only |

`discovery` was written in S74 and had **no consumer at all** until
`falcon discover` landed — it was never re-exported from
`falcon-stream/src/lib.rs`, so nothing in the workspace could reach it and
the whole module compiled to dead code, warnings included. The re-export
architecture.md's public-surface list had already promised now exists.

The two discovery consumers deliberately differ in how far they go. The CLI
resolves each device's identity and RTSP stream URI, because it runs on the
operator's machine where an ONVIF password lives in an environment variable.
The GraphQL query stops at what devices broadcast: camera credentials are
per-camera and env-indirect ([../configuration.md](../configuration.md) D5),
an *undiscovered* camera has none by definition, and accepting them as query
arguments would route camera passwords through a logged request path. Full
resolution therefore stays in the CLI rather than the API growing a place to
keep secrets.

## Decisions

- **D1 — Hand-rolled minimal SOAP: string-template envelopes, quick-xml
  response parsing, no WSDL codegen.** This is philosophy.md T2's pinned
  case law made concrete. Falcon speaks ~10 ONVIF operations; a codegen
  stack (the `onvif` crate ecosystem, yaserde data binding) imports
  thousands of generated types to express them. XML *parsing* is the
  genuinely hard part (entities, CDATA, encodings) and that is what the
  dependency covers — quick-xml, sha1, and reqwest were all already in the
  dependency graph transitively, so the client adds zero new code to the
  tree. Rejected: WSDL codegen (surface dwarfs the problem), hand-rolled
  HTTP over `TcpStream` (chunked encoding and TLS are not "bounded plain
  code", and reqwest is already here).
- **D2 — Responses match elements by local name, ignoring namespace
  prefixes.** Cameras disagree wildly about prefixes (`s:`/`SOAP-ENV:`,
  `tds:`/`ns1:`); the fields Falcon reads have no colliding local names in
  ONVIF's response vocabulary, so prefix-strict matching buys correctness
  against no real ambiguity and breaks against real cameras. Requests stay
  fully namespace-qualified — the leniency is one-directional, toward what
  devices send. Rejected: namespace-resolved matching (quick-xml supports
  it; it would have made every fixture and every quirky camera a special
  case for zero read-field disambiguation).
- **D3 — Auth is WS-UsernameToken digest per request; credentials are
  `username`/`password_env`.** Digest is what ONVIF mandates and what
  cameras overwhelmingly require; a fresh nonce and timestamp per request
  means no session state and no replay of a captured header beyond the
  device's timestamp window. The credential scheme is the RTSP one
  (configuration.md D5) so a camera's ONVIF and RTSP credentials are
  configured identically. HTTP-level auth (Basic/Digest) is deliberately
  not implemented: devices that insist on it surface as
  `Unauthorized { 401 }`, typed and diagnosable. Rejected: HTTP auth
  fallback chains (adds a matrix of retry behaviors for a minority of
  devices; can be added behind the same typed error if the compatibility
  program shows it matters).
- **D4 — `OnvifError` is its own enum, not `StreamError` variants.**
  ingest.md D5's "one error enum for the crate" is scoped to the media
  pipeline, whose only error consumer (the supervisor) distinguishes
  `Shutdown` from everything else — coarseness is a feature there. The
  ONVIF client's consumers need the opposite: the PTZ mutations map
  no-PTZ-service to `NOT_FOUND` and device rejection to a 500-class error
  ([../api/graphql.md](../api/graphql.md)), and `camera-test` maps
  ONVIF-unreachable to its own exit code
  ([../server/runtime.md](../server/runtime.md)). ingest.md D5 carries the
  matching scope note. Rejected: growing `StreamError` with control-plane
  variants no pipeline consumer handles.
- **D5 — The discovery probe speaks WS-Discovery April 2005, and the
  parser accepts both dialects.** The slice brief said "WS-Discovery 1.1"
  (OASIS 2009), but the ONVIF core specification normatively references
  the April 2005 revision and that is what shipping Profile S devices
  answer. Resolved in favor of interoperating with actual devices: the
  probe uses the 2005 namespaces (`schemas.xmlsoap.org/ws/2005/04/discovery`,
  WS-Addressing 200408), and because response matching is
  namespace-agnostic (D2), a 2009-dialect reply parses identically. This
  deliberate divergence is recorded here rather than silently made.
  Rejected: probing with 2009 namespaces (many cameras ignore it), dual
  probes (twice the multicast chatter for a dialect the parser already
  absorbs).
- **D6 — Pull-point events ship, and consume exactly one topic pair.**
  *(Superseded by S80; the original entry deferred them as future scope
  until a Falcon surface consumed them. Recording is now that surface, so
  the condition D6 set for building them is met and the deferral is
  retired rather than reversed.)*

  `CreatePullPointSubscription` / `PullMessages` / `Renew` / `Unsubscribe`
  are implemented in `onvif/events.rs`, and the parser lifts exactly one
  thing out of the queue: whether the device currently sees motion, from
  `tns1:RuleEngine/CellMotionDetector/Motion` (data item `IsMotion`) or
  `tns1:VideoSource/MotionAlarm` (data item `State`). Both are accepted
  because vendors split roughly evenly between them. A device publishes its
  whole topic set to one pull point, so everything else — tampering,
  storage, relay outputs, audio triggers — is **parsed past, not modelled**:
  an unconsumed event type is the speculation D6 originally refused, and
  erroring on one would take motion down with it. Rejected: a general
  event-to-`EventBus` bridge (every topic Falcon does not consume becomes a
  schema and a subscriber contract to maintain), and modelling tampering now
  (no surface consumes it — the same test D6 applied to motion).

- **D8 — Reference parameters are replayed from the raw response bytes.**
  WS-Addressing requires a subscription's `ReferenceParameters` be echoed in
  the header of every later call *as the device wrote them*, and D2's
  local-name-only parse tree has already discarded the namespace prefixes
  those parameters are matched on. So `parse_subscription` takes the
  untouched response body alongside the tree and slices the element out
  byte for byte. Rejected: re-serializing from the parsed tree (silently
  drops the namespace binding, and the failure mode is a device that ignores
  every pull — invisible in fixtures, fatal on hardware), and ignoring
  reference parameters entirely (works for devices that encode identity in
  the subscription URL, which is most of them, and fails for the rest with
  no diagnostic).
- **D9 — A device may redirect Falcon off its own host, but not onto the
  host's own network.** The Capabilities XAddrs and a pull point's
  `SubscriptionReference/Address` are URLs the *camera* chooses, and
  WS-BaseNotification legitimately permits the subscription address to name a
  different host, so pinning them to `onvif_url` would break conforming
  devices. What is refused is the shape that only ever means trouble: a
  non-`http(s)` scheme, or a loopback, link-local, or unspecified target that
  the configured `onvif_url` does not itself already name — including the
  spellings that hide one: `localhost` by name, and the IPv4-mapped IPv6 forms
  (`::ffff:127.0.0.1`) that reach the embedded address on a dual-stack host
  while `Ipv6Addr::is_loopback` reads false. The configured endpoint is
  trusted by host *and port*, so a camera behind a loopback tunnel keeps
  working without being handed every other port on the Falcon host — an
  operator proxying a device's services on *several* loopback ports must
  therefore name the one the pull point uses.

  A hostname is worth exactly what it resolves to, so every name other than
  `localhost` is resolved and *each* address it reaches is judged — one
  benign and one loopback address is otherwise a bypass. Leaving names to the
  resolver was the original decision and it was wrong: it needed no DNS
  rebinding window to defeat, only a name whose `A` record is `127.0.0.1`,
  which is a record the attacker publishes once. A name that does not
  resolve, or does not resolve inside `RESOLVE_TIMEOUT`, is **refused**: it
  reaches nothing anyway, and reading "no answer" as "no blocked address"
  would let a camera pass by answering the screen's query with `SERVFAIL`
  and the connect's with loopback.

  HTTP redirects are not followed at all. The screen runs against the URL
  about to be requested, and a 3xx moves the target after it has passed; 307
  and 308 preserve the body, which for ONVIF carries the WS-UsernameToken
  digest and its nonce, so following one replayed credential material to a
  host the screen never saw. Nothing conforming needs it — ONVIF redirects
  Falcon through the XAddrs and the `SubscriptionReference`, both screened.

  Before S80 the client ran solely on operator action; it now loops
  unattended for the process lifetime, which is what turns an unscreened
  redirect into a durable POST primitive aimed at whatever Falcon can reach
  and the camera cannot. Rejected: pinning to the configured host (breaks
  spec-legal devices, and no real hardware has exercised this — A5).

  Still not covered, and both recorded rather than screened:

  - **The screen and the connection resolve separately.** `reqwest` performs
    its own lookup when it connects, so a name whose authoritative server
    answers the two queries differently is screened on one address and
    reached on another. Closing it means pinning the connection to the
    address the screen judged, which the client does not currently do.
  - **The IPv4-compatible (`::7f00:1`) and IPv4-translated
    (`64:ff9b::7f00:1`) IPv6 forms**, which pass because `to_ipv4_mapped`
    covers only `::ffff:0:0/96` and `is_loopback` is false for both. Neither
    is reachable on Linux without a NAT64 gateway on-path or a deprecated
    address family the kernel does not translate on `connect`.

- **D7 — The client has no configuration surface of its own; consumers own
  their parameter sources.** `camera-test` takes `--onvif*` CLI flags
  ([../server/runtime.md](../server/runtime.md)), with RTSP-host derivation
  as its convenience default. The PTZ wiring (S75) pinned its endpoint
  source as the **explicit, per-camera `cameras.<label>.onvif_url` config
  key** ([../configuration.md](../configuration.md)), consumed by
  `OnvifPtzBackend` (`falcon-server/src/ptz.rs`) — *not* silent derivation
  from the RTSP host, because a derived endpoint on a non-ONVIF camera
  would turn "no PTZ" into a 10-second SOAP timeout, and the PTZ contract
  requires a typed refusal ([../api/graphql.md](../api/graphql.md) PTZ).
  Capability/profile resolution in `OnvifPtzBackend` is **lazy and cached
  per camera**: each configured endpoint owns a `tokio::sync::OnceCell`,
  so concurrent first commands on one camera share a single discovery
  while distinct cameras resolve independently — one slow or unreachable
  device never serializes another camera's commands. A **definitive**
  `NotSupported` outcome (the device answered and reported no PTZ service,
  or no PTZ-capable media profile) is cached for the process lifetime
  exactly like a successful resolution — subsequent commands refuse typed
  with no further network I/O — while **transient transport failures are
  not cached**: the cell stays empty and the next command retries
  discovery (the device may simply be rebooting).
  Credentials stay the camera's own `username`/`password_env` pair (D3).
  Rejected: a config key with no consumer (forbidden by configuration.md's
  "every key consumed or deleted" rule — the key landed together with its
  consumer), and RTSP-host derivation as a PTZ default (capability must be
  declared, not guessed).

## Assumptions

- **A1** — Devices accept SOAP 1.2 over HTTP POST at the XAddrs they
  advertise. HTTPS device services work through the same client (rustls);
  plain HTTP on a LAN is the overwhelming norm.
- **A2** — Device and caller clocks agree within the device's
  WS-UsernameToken freshness window (commonly ±5 min). Falcon does not
  implement `GetSystemDateAndTime`-based skew correction; a device that
  rejects fresh tokens for skew surfaces as a `Fault`/`Unauthorized` and
  the fix is NTP, which a surveillance host needs anyway
  ([../operations/host-setup.md](../operations/host-setup.md)).
- **A3** — **Real-hardware verification is outstanding.** S74 was built
  and tested entirely against recorded fixtures, mock HTTP, and local UDP
  sockets (no ONVIF hardware in the development environment). The designed
  evidence loop now exists end to end — `camera-test` (S76) and the
  compatibility program ([../operations/camera-compatibility.md](../operations/camera-compatibility.md))
  are live and accepting submissions — but until reports from real devices
  arrive, camera quirk tolerance (D2, D5's dialect bet, fault-shape
  coverage) rests on spec conformance and fixture realism.

- **A4** — A device that advertises no Events XAddr may still serve the
  event service at its device-service URL, so a failed `GetCapabilities`
  does not abort the subscription attempt: the attempt itself is the better
  test, and its failure is typed either way.
- **A5** — Pull-point verification is fixture-bound for the same reason as
  A3: no ONVIF hardware exists in the development environment. Topic
  vocabulary, the two data-item spellings, renewal timing, and reference
  parameter replay rest on the ONVIF core specification and on responses
  shaped after real devices, not on a device that answered.

## Current deviations

- **V1 — The pull-point client is fixture-verified only.** No ONVIF hardware
  is available, so the event service, its renewal schedule and the URL screen
  are exercised against recorded responses and a mock server rather than a
  device (A5). Blocked on hardware, not on code.

Otherwise the module matches this document: S74 built it, S80 added the event
service.
