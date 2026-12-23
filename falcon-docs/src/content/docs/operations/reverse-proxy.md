---
title: "Reverse proxy"
status: draft
---

**Owns:** `deploy/Caddyfile` (the compose edge) + operator guidance for fronting Falcon with a proxy or an ingress
**Related:** [../api/http.md](../api/http.md) (TLS assumption A1, unauthenticated surfaces A2, CORS), [../configuration.md](../configuration.md) (`server.public_origin`, `server.trusted_proxies`, `server.ops_bind`), [../stream/hls.md](../stream/hls.md) (playlist/segment cache semantics), [deployment.md](deployment.md)

## Purpose

Falcon binds plain HTTP and never terminates TLS
([../api/http.md](../api/http.md) A1). There is one blessed edge per
deployment style (adr/0016): **Caddy** for compose, with automatic HTTPS,
and an **Ingress or Gateway API route** on Kubernetes, rendered by the Helm
chart ([deployment.md](deployment.md)). This guide pins what any edge must
do and ships the compose one literally.

## Design

### Invariants any edge must satisfy

1. **`server.public_origin` = the edge's external origin** (e.g.
   `https://falcon.example.com`). Falcon materializes absolute HLS URLs
   from it; a mismatch produces playlists that point at the wrong host.
2. **Long-held responses reach the client as they are written.** The SSE
   event stream (`GET /api/events/stream`) and LL-HLS blocking playlist
   reloads (`playlist.m3u8?_HLS_msn=…`) are held open until Falcon has
   something to say. An edge that buffers them reimposes the latency they
   exist to remove; its read timeout must exceed Falcon's 6 s
   blocking-reload cap and, for SSE, the stream's keepalive interval.
3. **No edge-added caching of live playlists, no edge-added CORS.**
   Falcon sends `Cache-Control: no-store` on live media and owns CORS via
   `server.cors_allow_origins` ([../api/http.md](../api/http.md)); an edge
   that injects `Access-Control-Allow-Origin: *` silently widens it.
   Recorded segments carry a private `max-age`, for the player's own cache:
   a shared cache would answer requests whose token Falcon would refuse.
4. **The ops listener is never proxied.** `/metrics` is served only on
   `server.ops_bind` (default `:9464`), unauthenticated by design
   ([../api/http.md](../api/http.md) A2). Scrape it on the private network;
   the chart's NetworkPolicy admits it from the release's namespace unless
   told otherwise.
5. **`X-Forwarded-For` reaches Falcon from an address
   `server.trusted_proxies` names** ([../api/http.md](../api/http.md) A4),
   or client IPs never appear in Falcon's audit and sign-in-failure logs.
6. **Access logs drop the query of `/streams/*`.** It carries a stream token
   ([../api/auth.md](../api/auth.md)), which opens one camera for up to
   10 minutes. Caddy logs no requests unless told to.
7. **The client-facing listener should speak HTTP/2.** A low-latency
   player keeps a blocking playlist reload parked while fetching parts, so
   it needs more concurrent requests per camera than HTTP/1.1's
   per-origin connection limit gives. Caddy and every current ingress
   controller do this by default.

### Caddy (compose)

`deploy/Caddyfile` is mounted by `deploy/compose.yaml`'s `caddy` service.
**The listing below is the normative copy and the file ships it
byte-identically**; a change to one is a change to both, doc first.

```text
# Falcon's compose edge (adr/0016): Caddy terminates TLS, with automatic
# HTTPS, and proxies plain HTTP to Falcon on the compose network. The
# normative copy of this file is the listing in
# docs/operations/reverse-proxy.md; a change to one is a change to both.
#
# FALCON_DOMAIN names the site. A public DNS name gets a certificate from
# Let's Encrypt (ports 80 and 443 must reach this host); `localhost`, the
# default, gets one from Caddy's own local CA, which browsers do not trust
# until it is installed.
{$FALCON_DOMAIN:localhost} {
	# Falcon serves the ops UI, the REST API, the SSE event stream and HLS
	# on its main listener. /metrics lives only on the ops listener, which
	# is never proxied (api/http.md A2).
	reverse_proxy falcon:3000 {
		# Flush every write at once: the SSE event stream and LL-HLS
		# blocking playlist reloads are long-held responses whose bytes
		# must reach the player the instant Falcon writes them.
		flush_interval -1
	}
	# Caddy sets X-Forwarded-For to the connecting client and ignores one
	# the client sent (no `trusted_proxies` here), so Falcon sees a
	# one-entry chain it can trust from this hop alone.
	# No CORS headers and no response caching: Falcon owns both.
}
```

Caddy has no response timeout by default and proxies with upstream
keepalive, so invariants 2 and 7 need nothing more. Compose trusts the
network Caddy connects from by pinning it (`172.29.0.0/16`) and setting
`FALCON_SERVER__TRUSTED_PROXIES` to match.

### Kubernetes (Ingress or Gateway API)

The chart ([deployment.md](deployment.md)) renders either an `Ingress`
(`ingress.enabled`) or a Gateway API `HTTPRoute` (`httpRoute.enabled`),
for the main port only; TLS is the ingress controller's or the Gateway's.
What the chart cannot set for you, because it is controller-specific:

- **Buffering and timeouts** (invariant 2): turn response buffering off
  and raise the read timeout for the Falcon route through your
  controller's annotations (`ingress.annotations`) or, for a Gateway,
  `httpRoute.timeouts` (`request: 0s` disables the request timeout).
- **Trusted proxies** (invariant 5): set `trustedProxies` to the CIDR the
  controller's pods connect from (often the pod CIDR). Until then every
  request logs the controller's address.

### Request-rate limiting

Neither shipped edge limits request rates (adr/0041). Credential guessing
is bounded inside Falcon by the sign-in throttle (`auth.login_max_failures`
per `auth.login_window`, adr/0039); everything else is authenticated. An
operator who wants flood protection adds it at the edge: a Caddy build
with a rate-limit module, or the ingress controller's own limits. If you
do, keep two buckets (API calls are human-paced, HLS fetches machine-paced
— a 16-tile wall view issues several segment requests per second from one
browser) and never limit the probes.

### Forwarded headers and client IP

Falcon **does** consume `X-Forwarded-For`, gated on a trusted-proxy
allowlist ([../api/http.md](../api/http.md), `client_ip`). The operator's
side of that contract:

1. **The edge must set `X-Forwarded-For`.** Caddy and ingress controllers
   do so by default.
2. **Set `server.trusted_proxies` to the CIDR(s) the edge connects from.**
   It is a list of CIDR strings, default **`[]`**, and empty means
   `X-Forwarded-For` is ignored entirely. Same-host proxy:

   ```toml
   [server]
   trusted_proxies = ["127.0.0.1/32", "::1/128"]
   ```

   Compose pins its network to `172.29.0.0/16` and sets
   `FALCON_SERVER__TRUSTED_PROXIES: '["172.29.0.0/16"]'`
   (`deploy/compose.yaml`; figment parses the bracketed env value as a
   list); the chart takes `trustedProxies`. A CIDR that fails to parse is
   a **startup** error, not a silently dropped rule.
3. **Until step 2 is done, client IPs do not appear anywhere.**
   Sign-in-failure logs ([../api/auth.md](../api/auth.md)) and audit
   entries record the edge's address for every request. This default is
   deliberately fail-closed: believing an unvetted header is worse than
   logging a useless one.

**The spoofing risk, plainly.** `X-Forwarded-For` is client-settable. An
edge that appends to a client-supplied header hands Falcon
`<forged>, <real-ip>`; Falcon's rightmost-untrusted-hop rule
([../api/http.md](../api/http.md)) discards the forged entry **only if
`trusted_proxies` lists exactly the proxies you run**. Listing a broad
range (`0.0.0.0/0`, a cloud provider's netblock) lets every client write
arbitrary addresses into the security log. Caddy without its own
`trusted_proxies` replaces the client's header rather than appending to
it, which removes the question for compose.

Falcon never uses the resolved client IP for an authorization decision
([../api/http.md](../api/http.md) D7), so the worst case of a
misconfigured allowlist is wrong log fields — not wrong access.

## Decisions

- **D1 — One edge per deployment style: Caddy for compose, Ingress or
  Gateway API on Kubernetes** (adr/0016). Every shipped proxy
  configuration is a support surface that must stay tested against the
  invariants, so there is exactly one per style. Caddy wins compose
  because automatic HTTPS removes the certificate step entirely.
  Rejected: shipping nginx and Traefik examples (two configurations to
  keep correct, neither exercised by the deployment itself).
- **D2 — No in-process TLS, permanently.** Terminating TLS in Falcon would
  add certificate management, reload logic, and an ACME client to a
  surveillance server — jobs the edge already does
  (adr/0016; [../api/http.md](../api/http.md) A1).
- **D3 — The HTTP protocol boundary.** Falcon's listener speaks HTTP/1.1
  and cleartext HTTP/2 with prior knowledge (h2c); TLS, ALPN, QUIC and
  HTTP/3 are the edge's business, permanently (adr/0016). Enabling HTTP/3
  for clients needs no change in Falcon. Rejected: a QUIC listener (a
  second protocol stack and a second TLS story, contradicting D2).

## Assumptions

- **A1** — The edge and Falcon share a trusted network segment (same
  host, compose network or cluster network); the plain-HTTP hop is not
  exposed.
- **A2 — Falcon consumes `X-Forwarded-For`, gated on
  `server.trusted_proxies`.** Client IPs reach Falcon's logs only when the
  edge sets the header **and** the allowlist names the edge's address; the
  default `[]` means the header is ignored and the edge's own address is
  logged.

## Current deviations

None.
